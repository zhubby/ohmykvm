#!/usr/bin/env python3
"""Copy locked dependency license/notice files and emit a deterministic inventory.

This is an inventory generator. It does not interpret license compatibility or
select an alternative from a package's declared SPDX expression.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys


LEGAL_NAME = re.compile(r"(^|[._ -])(licen[sc]es?|notices?|copying|copyrights?|unlicense)([._ -]|$)|third[._ -]?party[._ -]?(licen[sc]es?|notices?)", re.I)
LEGAL_DIRECTORY = re.compile(r"^(licen[sc]es?|notices?|copying|copyrights?)$", re.I)
EXCLUDED = {".git", ".hg", ".svn", "target", "node_modules", "__pycache__"}
MAX_LEGAL_BYTES = 8 * 1024 * 1024


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def is_within(path, root):
    try:
        path.relative_to(root)
        return True
    except ValueError:
        return False


def legal_paths(root):
    """Walk legal filenames and files in legal directories without symlink traversal."""
    def fail(error):
        raise error

    for current, directories, filenames in os.walk(root, followlinks=False, onerror=fail):
        directories[:] = sorted(
            name for name in directories
            if name not in EXCLUDED and not (Path(current) / name).is_symlink()
        )
        relative = Path(current).relative_to(root)
        in_legal_directory = any(LEGAL_DIRECTORY.fullmatch(part) for part in relative.parts)
        for name in sorted(filenames):
            path = Path(current) / name
            if LEGAL_NAME.search(name) or in_legal_directory:
                yield path
            elif name.upper().split(".")[0] == "AUTHORS" and not path.is_symlink():
                # r-efi puts its license grants and copyright notice in AUTHORS.
                with path.open("rb") as handle:
                    prefix = handle.read(16_384).lower()
                if b"license" in prefix or b"copyright" in prefix:
                    yield path


def copy_legal(root, destination, package_label, diagnostics, explicit=None):
    copied = []
    paths = set(legal_paths(root))
    if explicit:
        path = root / explicit
        if not is_within(path.resolve(), root.resolve()):
            diagnostics.append(f"{package_label} declared license_file escapes package root ({explicit})")
        elif path.is_file():
            paths.add(path)
        else:
            diagnostics.append(f"{package_label} declared license_file is missing ({explicit})")
    for path in sorted(paths, key=lambda item: item.relative_to(root).as_posix()):
        relative = path.relative_to(root)
        resolved = path.resolve()
        if not is_within(resolved, root.resolve()):
            diagnostics.append(f"{package_label} legal file escapes package root ({relative})")
            continue
        if not path.is_file() or path.stat().st_size > MAX_LEGAL_BYTES:
            diagnostics.append(f"{package_label} legal file is unavailable or exceeds 8 MiB ({relative})")
            continue
        data = path.read_bytes()
        if b"\x00" in data:
            diagnostics.append(f"{package_label} legal file contains binary data ({relative})")
            continue
        target = destination / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
        copied.append({"source_path": relative.as_posix(), "path": target.as_posix(), "sha256": sha256(data), "bytes": len(data)})
    return copied


def safe_component(value):
    return re.sub(r"[^a-zA-Z0-9._-]", "_", value)


def project_notices(repository, destination):
    files = []
    for name in ["LICENSE", "NOTICE"]:
        data = (repository / name).read_bytes()
        target = destination / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
        files.append({"source_path": name, "path": target.as_posix(), "sha256": sha256(data), "bytes": len(data)})
    return files


def supplemental_notices(package, root, repository, destination, diagnostics):
    directory = repository / "packaging" / "licenses" / f"{package['name']}-{package['version']}"
    provenance_path = directory / "PROVENANCE.json"
    if not provenance_path.is_file():
        return []
    provenance = read_json(provenance_path)
    vcs_path = root / ".cargo_vcs_info.json"
    vcs = read_json(vcs_path) if vcs_path.is_file() else {}
    source = directory / "LICENSE"
    data = source.read_bytes()
    if (provenance.get("name") != package["name"]
            or provenance.get("version") != package["version"]
            or provenance.get("upstream_commit") != vcs.get("git", {}).get("sha1")
            or provenance.get("path_in_vcs") != vcs.get("path_in_vcs")
            or provenance.get("sha256") != sha256(data)):
        diagnostics.append(f"cargo {package['name']}@{package['version']} supplemental notice provenance did not match its locked source")
        return []
    destination.mkdir(parents=True, exist_ok=True)
    target = destination / "UPSTREAM-LICENSE"
    target.write_bytes(data)
    copied_provenance = destination / "UPSTREAM-PROVENANCE.json"
    copied_provenance.write_bytes(provenance_path.read_bytes())
    return [
        {"source_path": "LICENSE", "source_url": provenance["source_url"], "upstream_commit": provenance["upstream_commit"], "supplemental": True, "path": target.as_posix(), "sha256": sha256(data), "bytes": len(data)},
        {"source_path": provenance_path.relative_to(repository).as_posix(), "path": copied_provenance.as_posix(), "sha256": sha256(copied_provenance.read_bytes()), "bytes": copied_provenance.stat().st_size},
    ]


def embedded_notices(package, root, destination, diagnostics):
    """Preserve bundled SQLite's public-domain notice from its source header."""
    files = []
    if package["name"] != "libsqlite3-sys":
        return files
    sources = sorted(root.glob("**/sqlite3.c"))
    for source in sources:
        if any(part in EXCLUDED for part in source.relative_to(root).parts):
            continue
        # Read a bounded prefix and preserve its complete public-domain comment.
        with source.open("rb") as handle:
            prefix = handle.read(16_384)
        comments = re.findall(rb"/\*.*?\*/", prefix, re.S)
        notice = next((comment for comment in comments if b"disclaims copyright" in comment.lower()), None)
        if notice is None:
            diagnostics.append(f"libsqlite3-sys bundled SQLite notice was not recognized ({source.relative_to(root)})")
            continue
        data = notice + b"\n"
        relative = source.relative_to(root)
        target = destination / relative.parent / "SQLITE-PUBLIC-DOMAIN-NOTICE.txt"
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
        files.append({"source_path": relative.as_posix(), "source_excerpt": "complete public-domain comment in the first 16 KiB", "path": target.as_posix(), "sha256": sha256(data), "bytes": len(data)})
    if not sources:
        diagnostics.append("libsqlite3-sys bundled SQLite source was not found for notice extraction")
    return files


def cargo_packages(repository, output, offline, diagnostics):
    command = ["cargo", "metadata", "--locked", "--format-version", "1"]
    if offline:
        command.append("--offline")
    metadata = json.loads(subprocess.check_output(command, cwd=repository, text=True))
    members = set(metadata["workspace_members"])
    # Cargo.lock is TOML. These generated scalar records need no full TOML
    # parser, keeping the tool usable with the macOS system Python 3.9.
    checksums = {}
    for block in (repository / "Cargo.lock").read_text(encoding="utf-8").split("[[package]]"):
        fields = dict(re.findall(r'^([a-z_]+) = "([^"\n]*)"$', block, re.M))
        if all(field in fields for field in ["name", "version", "source", "checksum"]):
            checksums[(fields["name"], fields["version"], fields["source"])] = fields["checksum"]
    packages = []
    for package in sorted(metadata["packages"], key=lambda item: (item["name"], item["version"], item["id"])):
        root = Path(package["manifest_path"]).parent
        project = package["id"] in members
        label = f"cargo {package['name']}@{package['version']}"
        identifier = f"{safe_component(package['name'])}-{safe_component(package['version'])}"
        if not package["source"] and not project:
            diagnostics.append(f"{label} is a local non-workspace dependency requiring an explicit source record")
        destination = output / "licenses" / "cargo" / identifier
        declared = package["license"] or ("Apache-2.0" if project else None)
        if not declared and not package.get("license_file"):
            diagnostics.append(f"{label} has no declared license or license_file")
        files = project_notices(repository, destination) if project else copy_legal(root, destination, label, diagnostics, package.get("license_file"))
        files.extend(supplemental_notices(package, root, repository, destination, diagnostics))
        files.extend(embedded_notices(package, root, destination, diagnostics))
        if not files:
            diagnostics.append(f"{label} has no license/notice files in its downloaded source")
        packages.append({
            "ecosystem": "cargo", "name": package["name"], "version": package["version"],
            "project": project, "declared_license": declared,
            "declared_license_file": package.get("license_file"),
            "source": package["source"] or "workspace",
            "source_checksum": checksums.get((package["name"], package["version"], package["source"])),
            "repository": package.get("repository"), "homepage": package.get("homepage"),
            "license_files": files,
        })
    return packages


def npm_packages(repository, output, diagnostics):
    web = repository / "web"
    lock = read_json(web / "package-lock.json")
    if lock.get("lockfileVersion") != 3:
        raise ValueError("web/package-lock.json must use lockfileVersion 3")
    packages = []
    for location, package in sorted(lock["packages"].items()):
        if not location or package.get("dev"):
            continue
        root = web / location
        if not is_within(root.resolve(), (web / "node_modules").resolve()):
            diagnostics.append(f"npm {location} is outside the installed dependency tree")
            continue
        manifest_path = root / "package.json"
        if not manifest_path.is_file():
            diagnostics.append(f"npm production dependency is not installed ({location})")
            continue
        manifest = read_json(manifest_path)
        name = manifest["name"]
        version = manifest["version"]
        label = f"npm {name}@{version}"
        if version != package.get("version"):
            diagnostics.append(f"{label} does not match package-lock.json at {location}")
        installed_license = manifest.get("license")
        if isinstance(installed_license, dict):
            installed_license = installed_license.get("type")
        declared = package.get("license") or installed_license
        if not declared:
            diagnostics.append(f"{label} has no declared license")
        # Include the installation path to distinguish nested copies/versions.
        identifier = safe_component(location.removeprefix("node_modules/")) + "-" + safe_component(version)
        destination = output / "licenses" / "npm" / identifier
        files = copy_legal(root, destination, label, diagnostics)
        if not files:
            diagnostics.append(f"{label} has no license/notice files in node_modules")
        packages.append({
            "ecosystem": "npm", "name": name, "version": version, "project": False,
            "declared_license": declared, "installed_declared_license": installed_license,
            "source": package.get("resolved"), "integrity": package.get("integrity"),
            "optional": bool(package.get("optional")), "dev_optional": bool(package.get("devOptional")),
            "lock_path": location, "repository": manifest.get("repository"),
            "homepage": manifest.get("homepage"), "license_files": files,
        })
    return packages


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="new or empty output directory")
    parser.add_argument("--offline", action="store_true", help="require all Cargo sources to already be cached")
    arguments = parser.parse_args()
    repository = Path(__file__).resolve().parents[2]
    output = arguments.output.absolute()
    if output.is_symlink() or (output.exists() and (not output.is_dir() or any(output.iterdir()))):
        parser.error("--output must be a new or empty directory without a symlink")
    output.mkdir(parents=True, exist_ok=True)
    diagnostics = []
    try:
        packages = cargo_packages(repository, output, arguments.offline, diagnostics)
        packages.extend(npm_packages(repository, output, diagnostics))
        for package in packages:
            for record in package["license_files"]:
                record["path"] = Path(record["path"]).relative_to(output).as_posix()
        inventory = {
            "schema_version": 1,
            "scope": {
                "cargo": "complete cargo metadata --locked graph, conservatively including build/dev and target-specific packages",
                "npm": "production package-lock.json entries verified against installed node_modules, with dev entries excluded and optional production entries retained",
                "legal_review": "declared licenses and source notices are recorded without compatibility conclusions or SPDX alternative selection",
            },
            "inputs": {name: sha256((repository / name).read_bytes()) for name in ["Cargo.lock", "web/package-lock.json"]},
            "packages": packages,
            "unresolved": sorted(diagnostics),
        }
        (output / "inventory.json").write_text(json.dumps(inventory, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        (output / "README.txt").write_text(
            "Third-party dependency inventory and copied upstream legal files.\n"
            "See inventory.json for declared licenses, sources, hashes and unresolved items.\n"
            "Rust scope includes the complete locked metadata graph, including development and target-specific packages.\n"
            "Web scope includes installed production dependencies only.\n"
            "This inventory makes no legal compatibility conclusion and selects no SPDX alternative.\n",
            encoding="utf-8",
        )
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"third-party inventory generation failed — {error}", file=sys.stderr)
        return 1
    files = sum(len(package["license_files"]) for package in packages)
    print(f"Wrote {len(packages)} packages and {files} legal files to {output}")
    for diagnostic in sorted(diagnostics):
        print(f"UNRESOLVED {diagnostic}", file=sys.stderr)
    return 1 if diagnostics else 0


if __name__ == "__main__":
    sys.exit(main())
