#!/usr/bin/env python3
"""Build a deterministic Debian package from Linux release binaries."""
from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import platform
import re
import runpy
import stat
import subprocess
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

ROOT = Path(__file__).resolve().parents[2]
SAFE = re.compile(r"[A-Za-z0-9][A-Za-z0-9.+:~_-]{0,95}\Z")
PACKAGE_SAFE = re.compile(r"[a-z0-9][a-z0-9+.-]{0,95}\Z")
ARCHES = {
    "x86_64": "amd64",
    "amd64": "amd64",
    "aarch64": "arm64",
    "arm64": "arm64",
    "armv7": "armhf",
    "arm": "armhf",
}
ELF_MACHINES = {"amd64": 62, "arm64": 183, "armhf": 40}
ELF_CLASSES = {"amd64": 2, "arm64": 2, "armhf": 1}


@dataclass(frozen=True)
class Entry:
    data: Optional[bytes]
    mode: int
    linkname: Optional[str] = None


def safe_identifier(value: str, label: str) -> str:
    if not value or not SAFE.fullmatch(value) or value in {".", ".."}:
        raise ValueError(f"invalid {label}")
    return value

def safe_package_name(value: str) -> str:
    if not value or not PACKAGE_SAFE.fullmatch(value):
        raise ValueError("invalid package name")
    return value


def regular(path: Path) -> bytes:
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"expected regular file: {path}")
    return path.read_bytes()


def directory(path: Path) -> None:
    if not path.is_dir() or path.is_symlink():
        raise ValueError(f"expected directory: {path}")


def beneath(root: Path, relative: str) -> Path:
    path = Path(relative)
    if path.is_absolute() or not path.parts or any(part in {".", ".."} for part in path.parts):
        raise ValueError("unsafe relative path")
    current = root
    for part in path.parts[:-1]:
        current = current / part
        directory(current)
    return current / path.name


def add_file(entries: dict[str, Entry], name: str, path: Path, executable: Optional[bool] = None) -> None:
    if name in entries or name.startswith("/") or any(part in {".", ".."} for part in Path(name).parts):
        raise ValueError(f"invalid or duplicate package path: {name}")
    mode = path.lstat().st_mode
    if executable is None:
        executable = bool(mode & 0o111)
    entries[name] = Entry(regular(path), 0o755 if executable else 0o644)


def add_tree(entries: dict[str, Entry], root: Path, prefix: str) -> None:
    directory(root)
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(root)
        info = path.lstat()
        if stat.S_ISLNK(info.st_mode) or (not stat.S_ISDIR(info.st_mode) and not stat.S_ISREG(info.st_mode)):
            raise ValueError(f"symlink or special file in input: {path}")
        if stat.S_ISREG(info.st_mode):
            add_file(entries, f"{prefix}/{relative.as_posix()}", path)


def add_symlink(entries: dict[str, Entry], name: str, target: str) -> None:
    if name in entries or name.startswith("/") or any(part in {".", ".."} for part in Path(name).parts):
        raise ValueError(f"invalid or duplicate package path: {name}")
    if not target or target.startswith("/") or any(part == ".." for part in Path(target).parts):
        raise ValueError("unsafe symlink target")
    entries[name] = Entry(None, 0o777, target)


def archive_bytes(entries: dict[str, Entry]) -> bytes:
    output = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=output, mtime=0) as compressed:
        # dpkg supports GNU long names but rejects PAX extended headers.
        with tarfile.open(fileobj=compressed, mode="w", format=tarfile.GNU_FORMAT) as archive:
            # dpkg needs the directories before their children on a fresh install.
            directories = {str(parent) for path in entries for parent in Path(path).parents if parent != Path(".")}
            for name in sorted(directories):
                member = tarfile.TarInfo(name)
                member.type = tarfile.DIRTYPE
                member.mode = 0o750 if name == "etc/ohmykvm" else 0o755
                archive.addfile(member)
            for name, entry in sorted(entries.items()):
                member = tarfile.TarInfo(name)
                member.uid = member.gid = member.mtime = 0
                member.mode = entry.mode
                if entry.linkname is not None:
                    member.type = tarfile.SYMTYPE
                    member.linkname = entry.linkname
                    member.size = 0
                    archive.addfile(member)
                else:
                    assert entry.data is not None
                    member.size = len(entry.data)
                    archive.addfile(member, io.BytesIO(entry.data))
    return output.getvalue()


def ar_member(name: str, data: bytes) -> bytes:
    if len(name) > 15 or any(char in name for char in "\n\r"):
        raise ValueError("invalid ar member name")
    header = (
        name.ljust(16)
        + "0".ljust(12)
        + "0".ljust(6)
        + "0".ljust(6)
        + "100644".ljust(8)
        + str(len(data)).ljust(10)
        + "`\n"
    ).encode("ascii")
    return header + data + (b"\n" if len(data) % 2 else b"")


def binary_is_elf_for_architecture(path: Path, architecture: str) -> bool:
    data = regular(path)
    if len(data) < 20 or data[:4] != b"\x7fELF" or data[5] != 1 or data[4] != ELF_CLASSES[architecture]:
        return False
    machine = int.from_bytes(data[18:20], "little")
    return machine == ELF_MACHINES[architecture]


def control_text(package: str, version: str, architecture: str, maintainer: str, depends: str, suggests: str, installed_size: int) -> bytes:
    return (
        f"Package: {package}\n"
        f"Version: {version}\n"
        "Section: admin\n"
        "Priority: optional\n"
        f"Architecture: {architecture}\n"
        f"Maintainer: {maintainer}\n"
        f"Depends: {depends}\n"
        f"Suggests: {suggests}\n"
        f"Installed-Size: {installed_size}\n"
        "Description: OhMyKVM remote KVM control plane\n"
        " Remote KVM control plane with simulator and Linux hardware adapters.\n"
    ).encode("utf-8")


def maintainer_scripts() -> dict[str, Entry]:
    postinst = b"""#!/bin/sh
set -eu
if [ "$1" = configure ]; then
    systemd-sysusers /usr/lib/sysusers.d/ohmykvm.conf
    systemd-tmpfiles --create /usr/lib/tmpfiles.d/ohmykvm.conf
fi
if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload || true
fi
exit 0
"""
    postrm = b"""#!/bin/sh
set -eu
if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload || true
fi
exit 0
"""
    return {"postinst": Entry(postinst, 0o755), "postrm": Entry(postrm, 0o755)}


def build(
    repository: Path,
    release: Path,
    web: Path,
    notices: Path,
    output: Path,
    version: str,
    architecture: str = "",
    package: str = "ohmykvm",
    maintainer: str = "OhMyKVM maintainers <maintainers@example.invalid>",
    depends: str = "systemd, python3 (>= 3.9)",
    suggests: str = "v4l-utils",
    validate_elf: bool = True,
) -> dict:
    repository, release, web, notices = map(Path, (repository, release, web, notices))
    version = safe_identifier(version, "version")
    package = safe_package_name(package)
    architecture = safe_identifier(architecture or ARCHES.get(platform.machine(), "all"), "architecture")
    if any("\n" in value or "\r" in value for value in (maintainer, depends, suggests)):
        raise ValueError("Debian metadata cannot contain newlines")
    if architecture not in ELF_MACHINES:
        raise ValueError("architecture must be amd64, arm64, or armhf")
    for path in (repository, release, web, notices):
        directory(path)

    entries: dict[str, Entry] = {}
    release_root = f"usr/lib/ohmykvm/releases/{version}"
    for binary in ("kvm-server", "hid-agent", "capture-agent"):
        path = beneath(release, binary)
        if not path.is_file() or not (path.stat().st_mode & 0o111):
            raise ValueError(f"missing executable: {binary}")
        if validate_elf and not binary_is_elf_for_architecture(path, architecture):
            raise ValueError(f"{binary} is not an ELF {architecture} executable")
        add_file(entries, f"{release_root}/{binary}", path, True)
    if not (web / "index.html").is_file() or not (notices / "inventory.json").is_file() or not (notices / "README.txt").is_file():
        raise ValueError("web build and third-party notices are required")
    inventory = json.loads(regular(notices / "inventory.json"))
    if inventory.get("schema_version") != 1 or inventory.get("unresolved") != [] or not inventory.get("packages"):
        raise ValueError("dependency inventory is incomplete")
    for name in ("Cargo.lock", "web/package-lock.json"):
        expected = inventory.get("inputs", {}).get(name)
        if expected != hashlib.sha256(regular(beneath(repository, name))).hexdigest():
            raise ValueError("dependency inventory does not match locked inputs")
    for dependency in inventory["packages"]:
        for record in dependency.get("license_files", []):
            data = regular(beneath(notices, record["path"]))
            if len(data) != record.get("bytes") or hashlib.sha256(data).hexdigest() != record.get("sha256"):
                raise ValueError("dependency legal file integrity mismatch")

    add_tree(entries, web, f"{release_root}/web")
    add_tree(entries, notices, f"{release_root}/third-party-notices")
    for name in ("LICENSE", "NOTICE", "README.md"):
        add_file(entries, f"{release_root}/{name}", repository / name)
    add_file(entries, f"{release_root}/backup-state.py", repository / "packaging/scripts/backup-state.py", True)
    for name in ("upgrade.sh", "rollback.sh", "uninstall.sh", "install.sh", "verify-release.py"):
        add_file(entries, f"{release_root}/packaging/scripts/{name}", repository / "packaging/scripts" / name, True)
    add_file(entries, "usr/lib/ohmykvm/configfs-hidg", repository / "packaging/hidg/configfs-hidg.sh", True)
    add_file(entries, f"{release_root}/packaging/configfs/hid.conf.example", repository / "packaging/configfs/hid.conf.example")
    add_file(entries, f"{release_root}/packaging/ohmykvm.env.example", repository / "packaging/ohmykvm.env.example")
    for name in ("DEPLOYMENT.md", "HARDWARE_BRINGUP.md", "THIRD_PARTY.md"):
        add_file(entries, f"{release_root}/docs/{name}", repository / "docs" / name)
    for name in ("ohmykvm.service", "ohmykvm-hid.service", "ohmykvm-hid-agent.service", "ohmykvm-capture-agent.service"):
        add_file(entries, f"usr/lib/systemd/system/{name}", repository / "packaging/systemd" / name)
    add_file(entries, "usr/lib/sysusers.d/ohmykvm.conf", repository / "packaging/systemd/ohmykvm.sysusers")
    add_file(entries, "usr/lib/tmpfiles.d/ohmykvm.conf", repository / "packaging/systemd/ohmykvm.tmpfiles")
    add_file(entries, "etc/ohmykvm/ohmykvm.env.example", repository / "packaging/ohmykvm.env.example")
    add_symlink(entries, "usr/lib/ohmykvm/current", f"releases/{version}")

    source_commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repository, text=True).strip()
    source_dirty = bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=repository, text=True))
    regular_entries = {
        name: {"sha256": hashlib.sha256(entry.data).hexdigest(), "bytes": len(entry.data), "mode": entry.mode}
        for name, entry in sorted(entries.items())
        if entry.data is not None
    }
    manifest = {
        "format_version": 1,
        "package": package,
        "version": version,
        "architecture": architecture,
        "source_commit": source_commit,
        "source_dirty": source_dirty,
        "files": regular_entries,
        "symlinks": {name: entry.linkname for name, entry in sorted(entries.items()) if entry.linkname is not None},
    }
    entries[f"{release_root}/MANIFEST.json"] = Entry((json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode(), 0o644)

    data_tar = archive_bytes(entries)
    control_entries = maintainer_scripts()
    installed_size = (sum(len(entry.data or b"") for entry in entries.values()) + 1023) // 1024
    control_entries["control"] = Entry(control_text(package, version, architecture, maintainer, depends, suggests, installed_size), 0o644)
    control_tar = archive_bytes(control_entries)
    content = b"!<arch>\n" + ar_member("debian-binary", b"2.0\n") + ar_member("control.tar.gz", control_tar) + ar_member("data.tar.gz", data_tar)
    output = Path(output)
    if output.exists() or output.is_symlink():
        raise FileExistsError("output already exists")
    output.parent.mkdir(parents=True, exist_ok=True)
    temporary: Optional[Path] = None
    try:
        with tempfile.NamedTemporaryFile(dir=output.parent, prefix=".ohmykvm-deb-", delete=False) as handle:
            temporary = Path(handle.name)
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(temporary, 0o644)
        os.link(temporary, output)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    return manifest


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", type=Path, default=ROOT)
    parser.add_argument("--release", type=Path, default=Path("target/release"))
    parser.add_argument("--web-dist", type=Path, default=Path("web/dist"))
    parser.add_argument("--notices-dir", type=Path, default=Path("target/third-party-notices"))
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--architecture", default="")
    parser.add_argument("--package", default="ohmykvm")
    parser.add_argument("--maintainer", default="OhMyKVM maintainers <maintainers@example.invalid>")
    parser.add_argument("--depends", default="systemd, python3 (>= 3.9)")
    parser.add_argument("--suggests", default="v4l-utils")
    parser.add_argument("--allow-non-elf", action="store_true", help="allow fixture binaries, never use for a release")
    args = parser.parse_args()
    try:
        build(args.repository, args.release, args.web_dist, args.notices_dir, args.output, args.version, args.architecture, args.package, args.maintainer, args.depends, args.suggests, not args.allow_non_elf)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"deb package failed ({type(error).__name__}): {error}\n")
    print(f"Debian package written to {args.output}")


if __name__ == "__main__":
    main()
