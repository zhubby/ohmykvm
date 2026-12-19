#!/usr/bin/env python3
"""Private temporary-directory regressions for state backup and restoration."""
from contextlib import closing
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("backup-state.py")
SPEC = importlib.util.spec_from_file_location("backup_state", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class BackupTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="ohmykvm-backup-")
        self.addCleanup(self.temporary.cleanup)
        # macOS /var is a normal host symlink. The tool receives canonical
        # temporary paths so fixture symlink rejection can remain strict.
        self.root = Path(self.temporary.name).resolve()
        self.database = self.root / "live.sqlite3"
        with closing(sqlite3.connect(self.database)) as connection:
            connection.executescript("PRAGMA user_version=2; CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO users VALUES(1, 'admin');")
            connection.commit()
        self.config = self.root / "config"
        self.config.mkdir()
        (self.config / "certificates").mkdir()
        (self.config / "empty").mkdir()
        (self.config / "environment").write_text("OHMYKVM_SESSION_KEY=private-fixture-value\n")
        (self.config / "certificates" / "private.key").write_bytes(b"fixture-private-key\n")
        self.backup = self.root / "backup"
        self.restored = self.root / "restored.sqlite3"
        self.restored_config = self.root / "restored-config"

    def save(self):
        return MODULE.backup(self.database, self.config, self.backup)

    def load(self):
        return MODULE.restore(self.backup, self.restored, self.restored_config)

    def test_snapshot_restore_permissions_manifest_and_empty_directories(self):
        manifest = self.save()
        self.assertEqual(manifest["format_version"], 1)
        self.assertEqual(manifest["database"]["schema_version"], 2)
        self.load()
        with closing(sqlite3.connect(self.restored)) as database:
            self.assertEqual(database.execute("SELECT name FROM users").fetchall(), [("admin",)])
        self.assertEqual((self.restored_config / "environment").read_bytes(), (self.config / "environment").read_bytes())
        self.assertTrue((self.restored_config / "empty").is_dir())
        for root in (self.backup, self.restored_config):
            self.assertEqual(stat.S_IMODE(root.stat().st_mode), 0o700)
            for path in root.rglob("*"):
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700 if path.is_dir() else 0o600)
        self.assertEqual(stat.S_IMODE(self.restored.stat().st_mode), 0o600)
        manifest_text = (self.backup / "manifest.json").read_text()
        self.assertNotIn("private-fixture-value", manifest_text)
        self.assertNotIn(str(self.config), manifest_text)

    def test_wal_backup_includes_committed_and_excludes_uncommitted_updates(self):
        with closing(sqlite3.connect(self.database)) as live:
            self.assertEqual(live.execute("PRAGMA journal_mode=WAL").fetchone()[0], "wal")
            live.execute("INSERT INTO users VALUES(2, 'committed-wal')")
            live.commit()
            live.execute("INSERT INTO users VALUES(3, 'uncommitted')")
            self.save()
            live.rollback()
        self.load()
        with closing(sqlite3.connect(self.restored)) as restored:
            self.assertEqual(restored.execute("SELECT name FROM users ORDER BY id").fetchall(), [("admin",), ("committed-wal",)])

    def test_busy_source_obeys_timeout_and_removes_owned_output(self):
        with closing(sqlite3.connect(self.database)) as locker:
            locker.execute("BEGIN EXCLUSIVE")
            began = time.monotonic()
            with self.assertRaises((MODULE.BackupError, sqlite3.Error)):
                MODULE.backup(self.database, self.config, self.backup, timeout=0.1)
            self.assertLess(time.monotonic() - began, 2)
            locker.rollback()
        self.assertFalse(self.backup.exists())

    def test_existing_outputs_are_never_overwritten_or_removed(self):
        self.backup.mkdir()
        sentinel = self.backup / "keep"
        sentinel.write_text("retained")
        with self.assertRaises(MODULE.BackupError):
            self.save()
        self.assertEqual(sentinel.read_text(), "retained")
        sentinel.unlink()
        self.backup.rmdir()
        self.save()
        self.restored.write_text("retained database")
        with self.assertRaises(MODULE.BackupError):
            self.load()
        self.assertEqual(self.restored.read_text(), "retained database")
        self.assertFalse(self.restored_config.exists())
        self.restored.unlink()
        self.restored_config.mkdir()
        (self.restored_config / "keep").write_text("retained config")
        with self.assertRaises(MODULE.BackupError):
            self.load()
        self.assertFalse(self.restored.exists())
        self.assertEqual((self.restored_config / "keep").read_text(), "retained config")

    def test_symlinks_and_special_files_are_rejected(self):
        alias = self.root / "alias"
        alias.symlink_to(self.database)
        with self.assertRaises(MODULE.BackupError):
            MODULE.backup(alias, self.config, self.backup)
        (self.config / "link").symlink_to(self.database)
        with self.assertRaises(MODULE.BackupError):
            self.save()
        self.assertFalse(self.backup.exists())
        (self.config / "link").unlink()
        fifo = self.config / "fifo"
        os.mkfifo(fifo)
        with self.assertRaises(MODULE.BackupError):
            self.save()
        fifo.unlink()
        self.save()
        (self.backup / "configuration" / "link").symlink_to(self.database)
        with self.assertRaises(MODULE.BackupError):
            self.load()
        self.assertFalse(self.restored.exists())
        self.assertFalse(self.restored_config.exists())

    def test_sidecar_symlink_and_escaped_output_parent_are_rejected(self):
        self.database.with_name(self.database.name + "-wal").symlink_to(self.config / "environment")
        with self.assertRaises(MODULE.BackupError):
            self.save()
        self.database.with_name(self.database.name + "-wal").unlink()
        alias = self.root / "directory-alias"
        alias.symlink_to(self.root, target_is_directory=True)
        with self.assertRaises(MODULE.BackupError):
            MODULE.backup(self.database, self.config, alias / "backup")
        self.assertFalse(self.backup.exists())

    def test_tampered_content_and_manifest_are_rejected_before_creation(self):
        self.save()
        private = self.backup / "configuration" / "environment"
        original = private.read_bytes()
        private.write_text("tampered")
        with self.assertRaises(MODULE.BackupError):
            self.load()
        self.assertFalse(self.restored_config.exists())
        private.write_bytes(original)
        manifest_path = self.backup / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        manifest["configuration"]["files"][0]["path"] = "../../escape"
        manifest_path.write_text(json.dumps(manifest))
        with self.assertRaises(MODULE.BackupError):
            self.load()
        self.assertFalse(self.restored.exists())
        self.assertFalse(self.restored_config.exists())

    def test_corrupt_sqlite_rejected_even_with_updated_file_digest(self):
        self.save()
        database = self.backup / "database.sqlite3"
        database.write_bytes(b"not a database")
        manifest_path = self.backup / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        manifest["database"].update(bytes=database.stat().st_size, sha256=hashlib.sha256(database.read_bytes()).hexdigest())
        manifest_path.write_text(json.dumps(manifest))
        with self.assertRaises((MODULE.BackupError, sqlite3.Error)):
            self.load()
        self.assertFalse(self.restored_config.exists())
        self.assertFalse(self.restored.exists())

    def test_failure_cleanup_removes_only_own_partial_destinations(self):
        self.save()
        original = MODULE.copy_private
        def fail_restore(source, destination):
            if destination.name == "environment":
                raise OSError("injected copy failure")
            return original(source, destination)
        with patch.object(MODULE, "copy_private", fail_restore):
            with self.assertRaises(OSError):
                self.load()
        self.assertFalse(self.restored_config.exists())
        self.assertFalse(self.restored.exists())
        self.assertTrue(self.backup.is_dir())
        self.assertTrue(self.database.is_file())
        self.assertEqual((self.config / "environment").read_text(), "OHMYKVM_SESSION_KEY=private-fixture-value\n")

    def test_database_failure_cleanup_and_future_versions(self):
        original = MODULE.sqlite_integrity
        calls = 0
        def fail_restored(path, timeout):
            nonlocal calls
            calls += 1
            if path == self.restored:
                raise MODULE.BackupError("injected integrity failure")
            return original(path, timeout)
        self.save()
        with patch.object(MODULE, "sqlite_integrity", fail_restored):
            with self.assertRaises(MODULE.BackupError):
                self.load()
        self.assertFalse(self.restored.exists())
        self.assertFalse(self.restored_config.exists())
        manifest_path = self.backup / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        manifest["format_version"] = 2
        manifest_path.write_text(json.dumps(manifest))
        with self.assertRaises(MODULE.BackupError):
            self.load()
        self.assertGreater(calls, 0)

    def test_recursive_output_and_nested_restore_destinations_are_rejected(self):
        with self.assertRaises(MODULE.BackupError):
            MODULE.backup(self.database, self.config, self.config / "backup")
        self.save()
        with self.assertRaises(MODULE.BackupError):
            MODULE.restore(self.backup, self.backup / "restored.sqlite3", self.restored_config)
        self.assertFalse(self.restored_config.exists())

    def test_cli_backups_and_restores_without_exposing_secret_content(self):
        save = subprocess.run([sys.executable, str(SCRIPT), "backup", "--database", str(self.database), "--config-dir", str(self.config), "--output", str(self.backup)], capture_output=True, text=True)
        self.assertEqual(save.returncode, 0, save.stderr)
        restored = subprocess.run([sys.executable, str(SCRIPT), "restore", "--backup", str(self.backup), "--database", str(self.restored), "--config-dir", str(self.restored_config)], capture_output=True, text=True)
        self.assertEqual(restored.returncode, 0, restored.stderr)
        self.assertNotIn("private-fixture-value", save.stdout + save.stderr + restored.stdout + restored.stderr)
        rejected = subprocess.run([sys.executable, str(SCRIPT), "backup", "--database", str(self.database), "--config-dir", str(self.config), "--output", str(self.backup)], capture_output=True, text=True)
        self.assertEqual(rejected.returncode, 1)
        self.assertTrue(self.restored.exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
