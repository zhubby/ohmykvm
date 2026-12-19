#!/usr/bin/env python3
"""Verify a release archive without extracting or executing its contents."""
import argparse
import hashlib
import json
from pathlib import PurePosixPath
import re
import tarfile

MAX_FILE_BYTES = 128 * 1024 * 1024
MAX_TOTAL_BYTES = 512 * 1024 * 1024
MAX_FILES = 10000
SAFE_PREFIX = re.compile(r"ohmykvm-[A-Za-z0-9][A-Za-z0-9._-]*\Z")


def verify(path):
    with tarfile.open(path, mode="r:gz") as archive:
        entries = {}
        prefix = None
        total = 0
        for member in archive:
            parts = PurePosixPath(member.name).parts
            if (not member.isfile() or len(parts) < 2 or member.name.startswith("/")
                    or member.name != "/".join(parts) or any(part in {".", ".."} for part in parts)
                    or "\\" in member.name or any(ord(char) < 32 for char in member.name)):
                raise ValueError("archive contains an unsafe entry")
            if prefix is None:
                prefix = parts[0]
                if not SAFE_PREFIX.fullmatch(prefix):
                    raise ValueError("invalid archive prefix")
            if parts[0] != prefix or member.name in entries:
                raise ValueError("duplicate or inconsistent archive path")
            total += member.size
            if not 0 <= member.size <= MAX_FILE_BYTES or total > MAX_TOTAL_BYTES or len(entries) >= MAX_FILES:
                raise ValueError("archive exceeds verification limits")
            entries[member.name] = member
        if not prefix or len(entries) < 2:
            raise ValueError("archive is empty or incomplete")
        manifest_name = prefix + "/MANIFEST.json"
        if manifest_name not in entries or entries[manifest_name].size > 8 * 1024 * 1024:
            raise ValueError("release manifest is missing or too large")
        metadata = entries[manifest_name]
        if (metadata.mode, metadata.uid, metadata.gid, metadata.mtime) != (0o644, 0, 0, 0):
            raise ValueError("invalid manifest file metadata")
        manifest = json.load(archive.extractfile(entries[manifest_name]))
        if (not isinstance(manifest, dict) or manifest.get("format_version") != 1
                or not isinstance(manifest.get("files"), dict)
                or manifest.get("protocol_version") != 1
                or manifest.get("configuration_schema_version") != 1
                or manifest.get("sqlite_schema_version") != 2
                or not re.fullmatch(r"[0-9a-f]{40,64}", str(manifest.get("source_commit", "")))
                or type(manifest.get("source_dirty")) is not bool
                or manifest.get("hardware_verified") is not False):
            raise ValueError("invalid release manifest")
        if prefix != "ohmykvm-" + str(manifest.get("version")) + "-" + str(manifest.get("target")):
            raise ValueError("manifest identity does not match archive")
        records = manifest["files"]
        required = {"bin/kvm-server", "bin/hid-agent", "bin/capture-agent", "web/index.html",
                    "LICENSE", "NOTICE", "Cargo.lock", "web-package-lock.json",
                    "third-party-notices/README.txt", "third-party-notices/inventory.json"}
        if not required <= records.keys():
            raise ValueError("release is missing required software or legal files")
        if set(entries) != {prefix + "/" + name for name in records} | {manifest_name}:
            raise ValueError("manifest file list does not match archive")
        for name, record in records.items():
            member = entries[prefix + "/" + name]
            if (not isinstance(record, dict) or record.get("mode") not in (0o644, 0o755)
                    or member.mode != record["mode"] or member.size != record.get("bytes")
                    or member.uid != 0 or member.gid != 0 or member.mtime != 0):
                raise ValueError("archive metadata does not match manifest")
            digest = hashlib.sha256()
            with archive.extractfile(member) as handle:
                while block := handle.read(1024 * 1024):
                    digest.update(block)
            if digest.hexdigest() != record.get("sha256"):
                raise ValueError("archive file digest does not match manifest")
        return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive")
    args = parser.parse_args()
    try:
        manifest = verify(args.archive)
    except (OSError, ValueError, KeyError, TypeError, tarfile.TarError) as error:
        parser.exit(1, "release verification failed (" + type(error).__name__ + ")\n")
    print("Verified " + str(len(manifest["files"])) + " release files at commit " + manifest["source_commit"])
    if manifest["source_dirty"]:
        print("WARNING source workspace contained uncommitted changes")
    print("Hardware validation remains pending")


if __name__ == "__main__":
    main()
