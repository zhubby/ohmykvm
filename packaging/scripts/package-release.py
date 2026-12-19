#!/usr/bin/env python3
"""Create a deterministic archive from already-built software and legal files."""
import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import re
import stat
import subprocess
import tarfile
import tempfile
import runpy

REQUIRED_FILES = runpy.run_path(str(Path(__file__).with_name("release_requirements.py")))["REQUIRED_FILES"]

SAFE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,95}\Z")


def component(value):
    if not SAFE.fullmatch(value) or value in {".", ".."}:
        raise ValueError("invalid archive version or target")
    return value


def regular_bytes(path):
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError("archive inputs must be regular files")
    with path.open("rb") as handle:
        return handle.read()


def directory(path):
    if not stat.S_ISDIR(path.lstat().st_mode):
        raise ValueError("archive input directories cannot be symlinks or special files")


def input_path(root, relative):
    """Check every component below an explicit, administrator-controlled root."""
    relative = Path(relative)
    if relative.is_absolute() or not relative.parts or any(part in {".", ".."} for part in relative.parts):
        raise ValueError("invalid archive input path")
    directory(root)
    current = root
    for part in relative.parts[:-1]:
        current = current / part
        directory(current)
    return current / relative.name


def build(repository, release, web, notices, output, version, target):
    component(version)
    component(target)
    files = {}
    # Inputs must remain unchanged while packaging. Ancestors of these explicit
    # roots may include operating-system aliases such as macOS /var.
    for root in (repository, release, web, notices):
        directory(root)

    def add(name, path, executable=False):
        if name in files or any(part in {".", ".."} for part in Path(name).parts):
            raise ValueError("invalid or duplicate archive path")
        files[name] = (regular_bytes(path), 0o755 if executable else 0o644)

    def tree(prefix, root):
        directory(root)
        for path in sorted(root.rglob("*")):
            if prefix == "packaging/scripts" and ("__pycache__" in path.relative_to(root).parts or path.suffix in (".pyc", ".pyo")):
                continue
            kind = path.lstat().st_mode
            if stat.S_ISLNK(kind) or not (stat.S_ISDIR(kind) or stat.S_ISREG(kind)):
                raise ValueError("symlinks and special files cannot enter release archives")
            if stat.S_ISREG(kind):
                relative = path.relative_to(root).as_posix()
                add(prefix + "/" + relative, input_path(root, relative), bool(kind & 0o111))

    for name in ("kvm-server", "hid-agent", "capture-agent"):
        path = input_path(release, name)
        if not path.lstat().st_mode & 0o111:
            raise ValueError("release binaries must be executable")
        add("bin/" + name, path, True)
    if not (web / "index.html").is_file() or not (notices / "inventory.json").is_file():
        raise ValueError("web build and dependency inventory are required")
    if not (notices / "README.txt").is_file():
        raise ValueError("third-party scope summary is required")
    regular_bytes(input_path(notices, "README.txt"))
    inventory = json.loads(regular_bytes(notices / "inventory.json"))
    if (not isinstance(inventory, dict) or inventory.get("schema_version") != 1
            or inventory.get("unresolved") != [] or not inventory.get("packages")):
        raise ValueError("dependency inventory is incomplete")
    for name in ("Cargo.lock", "web/package-lock.json"):
        if inventory.get("inputs", {}).get(name) != hashlib.sha256(regular_bytes(input_path(repository, name))).hexdigest():
            raise ValueError("dependency inventory does not match locked inputs")
    for package in inventory["packages"]:
        if not package.get("license_files"):
            raise ValueError("dependency has no legal files")
        for record in package["license_files"]:
            relative = Path(record["path"])
            if relative.is_absolute() or ".." in relative.parts:
                raise ValueError("invalid dependency legal file path")
            data = regular_bytes(input_path(notices, relative))
            if len(data) != record.get("bytes") or hashlib.sha256(data).hexdigest() != record.get("sha256"):
                raise ValueError("dependency legal file integrity mismatch")
    tree("web", web)
    tree("third-party-notices", notices)
    for name in ("LICENSE", "NOTICE", "README.md", "Cargo.lock"):
        add(name, input_path(repository, name))
    add("web-package-lock.json", input_path(repository, "web/package-lock.json"))
    for name in ("scripts", "systemd", "configfs", "hidg", "licenses"):
        tree("packaging/" + name, input_path(repository, "packaging/" + name))
    add("packaging/ohmykvm.env.example", input_path(repository, "packaging/ohmykvm.env.example"))
    for name in ("DEPLOYMENT.md", "HARDWARE_BRINGUP.md", "PROJECT_PLAN.md", "PROTOCOL.md", "RELEASE_CANDIDATE.md", "THIRD_PARTY.md"):
        add("docs/" + name, input_path(repository, "docs/" + name))
    if not REQUIRED_FILES <= files.keys():
        raise ValueError("release is missing installation or recovery files")
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repository, text=True).strip()
    dirty = bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=repository))
    manifest = {
        "format_version": 1, "version": version, "target": target,
        "source_commit": commit, "source_dirty": dirty,
        "protocol_version": 1, "configuration_schema_version": 1, "sqlite_schema_version": 2,
        "files": {name: {"sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data), "mode": mode}
                  for name, (data, mode) in sorted(files.items())},
        "hardware_verified": False,
    }
    files["MANIFEST.json"] = ((json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode(), 0o644)
    output = output.absolute()
    if output.exists() or output.is_symlink():
        raise FileExistsError("output already exists")
    prefix = "ohmykvm-" + version + "-" + target
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=output.parent, prefix=".ohmykvm-release-", delete=False) as handle:
            temporary = Path(handle.name)
            with gzip.GzipFile(filename="", mode="wb", fileobj=handle, mtime=0) as compressed:
                with tarfile.open(fileobj=compressed, mode="w", format=tarfile.PAX_FORMAT) as archive:
                    for name, (data, mode) in sorted(files.items()):
                        member = tarfile.TarInfo(prefix + "/" + name)
                        member.size = len(data)
                        member.mode = mode
                        member.mtime = 0
                        member.uid = member.gid = 0
                        archive.addfile(member, io.BytesIO(data))
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(temporary, 0o644)
        # An exclusive hard link atomically publishes only a complete archive.
        os.link(temporary, output)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--release", type=Path, default=Path("target/release"))
    parser.add_argument("--web-dist", type=Path, default=Path("web/dist"))
    parser.add_argument("--notices-dir", type=Path, default=Path("target/third-party-notices"))
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--target", default=platform.machine() + "-" + platform.system().lower())
    args = parser.parse_args()
    try:
        manifest = build(args.repository, args.release, args.web_dist, args.notices_dir, args.output, args.version, args.target)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, "release archive failed (" + type(error).__name__ + ")\n")
    print("Release archive written with " + str(len(manifest["files"])) + " verified file digests")


if __name__ == "__main__":
    main()
