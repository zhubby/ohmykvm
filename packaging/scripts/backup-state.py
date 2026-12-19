#!/usr/bin/env python3
"""Back up SQLite state and private configuration, or restore to new paths."""
import argparse
from contextlib import closing
import hashlib
import json
import math
import os
from pathlib import Path, PurePosixPath
import shutil
import sqlite3
import stat
import sys
import time

FORMAT_VERSION = 1
MAX_DATABASE_SCHEMA = 2
DATABASE_FILE = "database.sqlite3"
CONFIG_DIRECTORY = "configuration"
MANIFEST_FILE = "manifest.json"


class BackupError(Exception):
    pass


def absolute(path):
    return Path(os.path.abspath(os.fspath(path)))


def checked_path(path, kind=None):
    """Reject symlinks along an existing path before reading private data."""
    path = absolute(path)
    for component in [*reversed(path.parents), path]:
        info = component.lstat()
        if stat.S_ISLNK(info.st_mode):
            raise BackupError("symbolic links are unsupported")
    info = path.stat()
    if kind == "directory" and not stat.S_ISDIR(info.st_mode):
        raise BackupError("a directory is required")
    if kind == "file" and not stat.S_ISREG(info.st_mode):
        raise BackupError("a regular file is required")
    return path


def new_destination(path):
    path = absolute(path)
    checked_path(path.parent, "directory")
    if os.path.lexists(path):
        raise BackupError("destination already exists")
    return path


def private_directory(path):
    path.mkdir(mode=0o700)
    os.chmod(path, 0o700)
    return path.stat()


def private_file(path):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0), 0o600)
    os.fchmod(descriptor, 0o600)
    return os.fdopen(descriptor, "wb")


def identity(path):
    info = path.lstat()
    return info.st_dev, info.st_ino


def cleanup_owned(path, original, directory=False):
    if not os.path.lexists(path) or identity(path) != original:
        return
    if directory:
        shutil.rmtree(path)
    else:
        path.unlink()


def file_digest(path):
    checked_path(path, "file")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)
    digest = hashlib.sha256()
    size = 0
    with os.fdopen(os.open(path, flags), "rb") as source:
        if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
            raise BackupError("a regular file is required")
        while True:
            data = source.read(1024 * 1024)
            if not data:
                break
            digest.update(data)
            size += len(data)
    return {"sha256": digest.hexdigest(), "bytes": size}


def copy_private(source, destination):
    checked_path(source, "file")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)
    digest = hashlib.sha256()
    size = 0
    with os.fdopen(os.open(source, flags), "rb") as reader, private_file(destination) as writer:
        if not stat.S_ISREG(os.fstat(reader.fileno()).st_mode):
            raise BackupError("a regular file is required")
        while True:
            data = reader.read(1024 * 1024)
            if not data:
                break
            writer.write(data)
            digest.update(data)
            size += len(data)
        writer.flush()
        os.fsync(writer.fileno())
    return {"sha256": digest.hexdigest(), "bytes": size}


def tree_contents(root):
    directories = []
    files = []
    for current, child_directories, child_files in os.walk(root, followlinks=False):
        child_directories.sort()
        child_files.sort()
        for name in child_directories:
            path = checked_path(Path(current) / name, "directory")
            directories.append(path.relative_to(root).as_posix())
        for name in child_files:
            path = checked_path(Path(current) / name, "file")
            files.append(path.relative_to(root).as_posix())
    return sorted(directories), sorted(files)


def deadline_check(deadline):
    if time.monotonic() >= deadline:
        raise BackupError("SQLite operation exceeded its deadline")


def sqlite_integrity(path, timeout):
    deadline = time.monotonic() + timeout
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True, timeout=min(timeout, 0.1))) as database:
        database.set_progress_handler(lambda: int(time.monotonic() >= deadline), 1000)
        results = database.execute("PRAGMA integrity_check").fetchall()
        deadline_check(deadline)
        if results != [("ok",)]:
            raise BackupError("SQLite integrity check failed")
        version = database.execute("PRAGMA user_version").fetchone()[0]
        if not 0 <= version <= MAX_DATABASE_SCHEMA:
            raise BackupError("database schema is newer than this tool")
    return version


def snapshot_database(source, destination, timeout):
    # Pre-create private permissions before SQLite opens its output.
    with private_file(destination):
        pass
    deadline = time.monotonic() + timeout
    source_database = sqlite3.connect(source.as_uri() + "?mode=ro", uri=True, timeout=min(timeout, 0.1))
    target_database = None
    try:
        target_database = sqlite3.connect(destination, timeout=min(timeout, 0.1))
        def progress(_status, _remaining, _total):
            deadline_check(deadline)
        source_database.backup(target_database, pages=32, progress=progress, sleep=0.05)
        deadline_check(deadline)
        target_database.close()
        target_database = None
    finally:
        source_database.close()
        if target_database is not None:
            target_database.close()
    os.chmod(destination, 0o600)
    return sqlite_integrity(destination, timeout)


def backup(database, config_directory, output, timeout=5.0):
    source = checked_path(database, "file")
    for suffix in ("-wal", "-shm", "-journal"):
        sidecar = source.with_name(source.name + suffix)
        if os.path.lexists(sidecar):
            checked_path(sidecar, "file")
    config = checked_path(config_directory, "directory")
    output = new_destination(output)
    # A backup inside the copied tree would recursively include its own files.
    if output == config or config in output.parents:
        raise BackupError("backup output must be outside the configuration tree")
    directories, files = tree_contents(config)
    private_directory(output)
    owned = identity(output)
    try:
        configuration = output / CONFIG_DIRECTORY
        private_directory(configuration)
        for directory in sorted(directories, key=lambda name: (name.count("/"), name)):
            private_directory(configuration / directory)
        records = []
        for filename in files:
            records.append({"path": filename, **copy_private(config / filename, configuration / filename)})
        snapshot = output / DATABASE_FILE
        schema = snapshot_database(source, snapshot, timeout)
        manifest = {
            "format_version": FORMAT_VERSION,
            "database": {"path": DATABASE_FILE, "schema_version": schema, **file_digest(snapshot)},
            "configuration": {"directories": directories, "files": records},
        }
        with private_file(output / MANIFEST_FILE) as writer:
            writer.write((json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8"))
            writer.flush()
            os.fsync(writer.fileno())
    except BaseException:
        cleanup_owned(output, owned, directory=True)
        raise
    return manifest


def relative_path(value):
    if not isinstance(value, str) or not value or "\\" in value:
        raise BackupError("invalid manifest path")
    path = PurePosixPath(value)
    if path.is_absolute() or any(part in (".", "..") for part in path.parts) or path.as_posix() != value:
        raise BackupError("invalid manifest path")
    return value


def digest_record(value, extra):
    if not isinstance(value, dict) or set(value) != {"path", "bytes", "sha256", *extra}:
        raise BackupError("invalid manifest record")
    relative_path(value["path"])
    if type(value["bytes"]) is not int or value["bytes"] < 0:
        raise BackupError("invalid manifest length")
    checksum = value["sha256"]
    if not isinstance(checksum, str) or len(checksum) != 64 or any(char not in "0123456789abcdef" for char in checksum):
        raise BackupError("invalid manifest digest")


def validate_backup(directory, timeout):
    root = checked_path(directory, "directory")
    manifest_path = checked_path(root / MANIFEST_FILE, "file")
    with manifest_path.open("rb") as source:
        data = source.read(8 * 1024 * 1024 + 1)
    if len(data) > 8 * 1024 * 1024:
        raise BackupError("manifest exceeds 8 MiB")
    manifest = json.loads(data)
    if not isinstance(manifest, dict) or set(manifest) != {"format_version", "database", "configuration"} or type(manifest["format_version"]) is not int or manifest["format_version"] != FORMAT_VERSION:
        raise BackupError("unsupported backup format")
    database = manifest["database"]
    digest_record(database, {"schema_version"})
    if database["path"] != DATABASE_FILE or type(database["schema_version"]) is not int or not 0 <= database["schema_version"] <= MAX_DATABASE_SCHEMA:
        raise BackupError("unsupported database schema")
    configuration = manifest["configuration"]
    if not isinstance(configuration, dict) or set(configuration) != {"directories", "files"} or not isinstance(configuration["directories"], list) or not isinstance(configuration["files"], list):
        raise BackupError("invalid configuration manifest")
    directories = [relative_path(value) for value in configuration["directories"]]
    records = configuration["files"]
    for record in records:
        digest_record(record, set())
    files = [record["path"] for record in records]
    if len(set(directories + files)) != len(directories) + len(files):
        raise BackupError("duplicate manifest path")
    directory_set = {".", *directories}
    if any(PurePosixPath(name).parent.as_posix() not in directory_set for name in directories + files):
        raise BackupError("manifest parent directory is missing")
    actual_directories, actual_files = tree_contents(root)
    expected_directories = [CONFIG_DIRECTORY, *[f"{CONFIG_DIRECTORY}/{name}" for name in directories]]
    expected_files = [MANIFEST_FILE, DATABASE_FILE, *[f"{CONFIG_DIRECTORY}/{name}" for name in files]]
    if actual_directories != sorted(expected_directories) or actual_files != sorted(expected_files):
        raise BackupError("backup contents differ from manifest")
    for record in [database, *records]:
        source = root / record["path"] if record is database else root / CONFIG_DIRECTORY / record["path"]
        digest = file_digest(source)
        if digest != {"sha256": record["sha256"], "bytes": record["bytes"]}:
            raise BackupError("backup checksum mismatch")
    schema = sqlite_integrity(root / DATABASE_FILE, timeout)
    if schema != database["schema_version"]:
        raise BackupError("database schema differs from manifest")
    return root, manifest


def restore(directory, database, config_directory, timeout=5.0):
    output = new_destination(database)
    config = new_destination(config_directory)
    root, manifest = validate_backup(directory, timeout)
    if output == config or config in output.parents or output in config.parents:
        raise BackupError("restore destinations must be independent")
    if root == config or root in config.parents or root == output or root in output.parents:
        raise BackupError("restore destinations must be outside the backup")
    # All validation completes before either restored destination is created.
    owned_config = None
    owned_database = None
    try:
        private_directory(config)
        owned_config = identity(config)
        for subdirectory in sorted(manifest["configuration"]["directories"], key=lambda name: (name.count("/"), name)):
            private_directory(config / subdirectory)
        for record in manifest["configuration"]["files"]:
            digest = copy_private(root / CONFIG_DIRECTORY / record["path"], config / record["path"])
            if digest != {"sha256": record["sha256"], "bytes": record["bytes"]}:
                raise BackupError("backup changed during restore")
        with private_file(output) as writer:
            info = os.fstat(writer.fileno())
            owned_database = info.st_dev, info.st_ino
            source = checked_path(root / DATABASE_FILE, "file")
            flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)
            with os.fdopen(os.open(source, flags), "rb") as reader:
                if not stat.S_ISREG(os.fstat(reader.fileno()).st_mode):
                    raise BackupError("a regular file is required")
                shutil.copyfileobj(reader, writer, 1024 * 1024)
                writer.flush()
                os.fsync(writer.fileno())
        if identity(output) != owned_database:
            raise BackupError("restore destination changed during copy")
        if file_digest(output) != {key: manifest["database"][key] for key in ("sha256", "bytes")}:
            raise BackupError("backup changed during restore")
        sqlite_integrity(output, timeout)
    except BaseException:
        if owned_database is not None:
            cleanup_owned(output, owned_database)
        if owned_config is not None:
            cleanup_owned(config, owned_config, directory=True)
        raise
    return manifest


def positive_timeout(value):
    result = float(value)
    if not math.isfinite(result) or result <= 0:
        raise argparse.ArgumentTypeError("timeout must be a positive finite number")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    save = actions.add_parser("backup", help="make a consistent snapshot in a new private directory")
    save.add_argument("--database", type=Path, required=True)
    save.add_argument("--config-dir", type=Path, required=True)
    save.add_argument("--output", type=Path, required=True)
    save.add_argument("--timeout-seconds", type=positive_timeout, default=5.0)
    load = actions.add_parser("restore", help="validate and restore into new destinations")
    load.add_argument("--backup", type=Path, required=True)
    load.add_argument("--database", type=Path, required=True)
    load.add_argument("--config-dir", type=Path, required=True)
    load.add_argument("--timeout-seconds", type=positive_timeout, default=5.0)
    arguments = parser.parse_args()
    try:
        if arguments.action == "backup":
            backup(arguments.database, arguments.config_dir, arguments.output, arguments.timeout_seconds)
        else:
            restore(arguments.backup, arguments.database, arguments.config_dir, arguments.timeout_seconds)
    except (BackupError, OSError, sqlite3.Error, ValueError, TypeError, KeyError) as error:
        # Avoid printing private configuration content or SQL exception details.
        detail = str(error) if isinstance(error, BackupError) else type(error).__name__
        print(f"{arguments.action} failed ({detail})", file=sys.stderr)
        return 1
    print(f"{arguments.action} completed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
