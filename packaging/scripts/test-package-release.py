#!/usr/bin/env python3
"""Offline archive and manifest verification using private fixtures."""
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("release_package", Path(__file__).with_name("package-release.py"))
PACKAGE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PACKAGE)
VERIFY_SPEC = importlib.util.spec_from_file_location("release_verify", Path(__file__).with_name("verify-release.py"))
VERIFY = importlib.util.module_from_spec(VERIFY_SPEC)
VERIFY_SPEC.loader.exec_module(VERIFY)


class PackageTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.repo = self.root / "repo"
        self.release = self.root / "release"
        self.web = self.root / "web"
        self.notices = self.root / "notices"
        for directory in (self.repo, self.release, self.web, self.notices):
            directory.mkdir()
        for name in ("LICENSE", "NOTICE", "README.md", "Cargo.lock", "web/package-lock.json", "packaging/ohmykvm.env.example"):
            path = self.repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)
        for name in ("DEPLOYMENT.md", "HARDWARE_BRINGUP.md", "PROJECT_PLAN.md", "PROTOCOL.md", "RELEASE_CANDIDATE.md", "THIRD_PARTY.md"):
            path = self.repo / "docs" / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(name)
        for name in ("scripts", "systemd", "configfs", "hidg", "licenses"):
            path = self.repo / "packaging" / name
            path.mkdir()
            (path / "example").write_text(name)
        for name in PACKAGE.REQUIRED_FILES:
            if name.startswith("packaging/"):
                path = self.repo / name
                path.parent.mkdir(parents=True, exist_ok=True)
                if not path.exists():
                    path.write_text(name)
                if path.suffix in (".sh", ".py"):
                    path.chmod(0o755)
        for name in ("kvm-server", "hid-agent", "capture-agent"):
            path = self.release / name
            path.write_bytes(b"fixture binary " + name.encode())
            path.chmod(0o755)
        (self.web / "index.html").write_text("web")
        (self.notices / "README.txt").write_text("Third-party inventory scope and review limitations")
        (self.notices / "LICENSE").write_text("third-party legal")
        data = (self.notices / "LICENSE").read_bytes()
        inventory = {"schema_version": 1, "unresolved": [], "inputs": {
            name: hashlib.sha256((self.repo / name).read_bytes()).hexdigest()
            for name in ("Cargo.lock", "web/package-lock.json")},
            "packages": [{"license_files": [{"path": "LICENSE", "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}]}]}
        (self.notices / "inventory.json").write_text(json.dumps(inventory))
        self.git = patch.object(PACKAGE.subprocess, "check_output", side_effect=lambda args, **kw: "a" * 40 + "\n" if args[1] == "rev-parse" else b"")
        self.git.start()
        self.addCleanup(self.git.stop)

    def build(self, name="output.tar.gz", version="test", target="aarch64-linux"):
        output = self.root / name
        manifest = PACKAGE.build(self.repo, self.release, self.web, self.notices, output, version, target)
        return output, manifest

    def test_deterministic_archive_manifest_hashes_and_permissions(self):
        first, manifest = self.build()
        second, _ = self.build("second.tar.gz")
        self.assertEqual(first.read_bytes(), second.read_bytes())
        with tarfile.open(first) as archive:
            prefix = "ohmykvm-test-aarch64-linux/"
            self.assertEqual(archive.getnames(), sorted(archive.getnames()))
            for member in archive.getmembers():
                self.assertTrue(member.isfile())
                self.assertEqual((member.uid, member.gid, member.mtime), (0, 0, 0))
                name = member.name[len(prefix):]
                data = archive.extractfile(member).read()
                if name == "MANIFEST.json":
                    self.assertEqual(json.loads(data), manifest)
                    continue
                record = manifest["files"][name]
                self.assertEqual(record["bytes"], len(data))
                self.assertEqual(record["sha256"], hashlib.sha256(data).hexdigest())
                self.assertEqual(member.mode, record["mode"])
        self.assertFalse(manifest["hardware_verified"])
        self.assertFalse(manifest["source_dirty"])
        self.assertIn("third-party-notices/README.txt", manifest["files"])
        self.assertEqual(VERIFY.verify(first), manifest)

    def rewrite_archive(self, source, modify):
        output = self.root / "modified.tar.gz"
        with tarfile.open(source) as original, tarfile.open(output, "w:gz") as changed:
            for member in original.getmembers():
                data = original.extractfile(member).read()
                member, data = modify(member, data)
                if member is not None:
                    member.size = len(data)
                    changed.addfile(member, io.BytesIO(data))
        return output

    def test_verifier_rejects_tampered_or_missing_members(self):
        source, _ = self.build()
        for action in ("content", "missing", "path", "mode", "symlink"):
            def modify(member, data):
                if member.name.endswith("/bin/kvm-server"):
                    if action == "content":
                        data = b"corrupt" + data[7:]
                    elif action == "missing":
                        return None, data
                    elif action == "path":
                        member.name = "../escape"
                    elif action == "mode":
                        member.mode = 0o777
                    elif action == "symlink":
                        member.type = tarfile.SYMTYPE
                        member.linkname = "/outside"
                return member, data
            with self.subTest(action=action):
                changed = self.rewrite_archive(source, modify)
                with self.assertRaises(ValueError):
                    VERIFY.verify(changed)

    def test_verifier_rejects_duplicates_extra_files_and_invalid_manifest(self):
        source, _ = self.build()
        for action in ("duplicate", "extra", "manifest"):
            output = self.root / "invalid.tar.gz"
            with tarfile.open(source) as original, tarfile.open(output, "w:gz") as changed:
                for member in original.getmembers():
                    data = original.extractfile(member).read()
                    if action == "manifest" and member.name.endswith("/MANIFEST.json"):
                        value = json.loads(data)
                        value["hardware_verified"] = True
                        data = json.dumps(value).encode()
                        member.size = len(data)
                    changed.addfile(member, io.BytesIO(data))
                if action in ("duplicate", "extra"):
                    member = original.getmembers()[-1]
                    data = original.extractfile(member).read()
                    if action == "extra":
                        member.name = "ohmykvm-test-aarch64-linux/unlisted"
                    changed.addfile(member, io.BytesIO(data))
            with self.subTest(action=action), self.assertRaises(ValueError):
                VERIFY.verify(output)

    def test_missing_scope_summary_is_rejected(self):
        (self.notices / "README.txt").unlink()
        with self.assertRaises(ValueError):
            self.build()
        self.assertFalse((self.root / "output.tar.gz").exists())

    def test_python_caches_are_excluded_from_archive(self):
        cache = self.repo / "packaging/scripts/__pycache__"
        cache.mkdir()
        (cache / "generated.cpython-313.pyc").write_bytes(b"local interpreter cache")
        (self.repo / "packaging/scripts/legacy.pyc").write_bytes(b"legacy cache")
        _, manifest = self.build()
        self.assertFalse(any("__pycache__" in name or name.endswith(".pyc") for name in manifest["files"]))

    def test_writer_rejects_missing_installation_and_recovery_files(self):
        for name in sorted(PACKAGE.REQUIRED_FILES):
            if not name.startswith("packaging/"):
                continue
            with self.subTest(name=name):
                path = self.repo / name
                data = path.read_bytes()
                path.unlink()
                try:
                    with self.assertRaises((ValueError, OSError)):
                        self.build()
                    self.assertFalse((self.root / "output.tar.gz").exists())
                finally:
                    path.write_bytes(data)

    def test_verifier_rejects_missing_required_file_even_with_updated_manifest(self):
        source, _ = self.build()
        for missing in ("packaging/scripts/install.sh", "packaging/scripts/backup-state.py", "packaging/systemd/ohmykvm.service"):
            def modify(member, data):
                if member.name == "ohmykvm-test-aarch64-linux/" + missing:
                    return None, data
                if member.name.endswith("/MANIFEST.json"):
                    manifest = json.loads(data)
                    del manifest["files"][missing]
                    data = json.dumps(manifest).encode()
                return member, data
            with self.subTest(missing=missing):
                with self.assertRaises(ValueError):
                    VERIFY.verify(self.rewrite_archive(source, modify))

    def test_explicit_input_root_symlinks_are_rejected(self):
        for root in (self.repo, self.release, self.web, self.notices):
            with self.subTest(root=root.name):
                outside = root.with_name("outside-" + root.name)
                root.rename(outside)
                root.symlink_to(outside, target_is_directory=True)
                try:
                    with self.assertRaises(ValueError):
                        self.build()
                    self.assertFalse((self.root / "output.tar.gz").exists())
                finally:
                    root.unlink()
                    outside.rename(root)

    def test_nested_input_directory_symlinks_are_rejected(self):
        for relative in ("docs", "web", "packaging", "packaging/scripts"):
            with self.subTest(relative=relative):
                original = self.repo / relative
                outside = self.root / ("outside-" + relative.replace("/", "-"))
                original.rename(outside)
                original.symlink_to(outside, target_is_directory=True)
                try:
                    with self.assertRaises(ValueError):
                        self.build()
                    self.assertFalse((self.root / "output.tar.gz").exists())
                finally:
                    original.unlink()
                    outside.rename(original)

    def test_no_overwrite_and_no_partial_output(self):
        output, _ = self.build()
        before = output.read_bytes()
        with self.assertRaises(FileExistsError):
            self.build()
        self.assertEqual(output.read_bytes(), before)
        with patch.object(PACKAGE.os, "link", side_effect=OSError("injected")):
            with self.assertRaises(OSError):
                self.build("failed.tar.gz")
        self.assertFalse((self.root / "failed.tar.gz").exists())
        self.assertEqual(list(self.root.glob(".ohmykvm-release-*")), [])

    def test_missing_inputs_and_stale_notices_are_rejected(self):
        (self.web / "index.html").unlink()
        with self.assertRaises(ValueError):
            self.build()
        (self.web / "index.html").write_text("web")
        (self.repo / "Cargo.lock").write_text("changed")
        with self.assertRaises(ValueError):
            self.build()
        self.assertFalse((self.root / "output.tar.gz").exists())

    def test_symlinks_special_files_and_unsafe_names_are_rejected(self):
        for version in ("../escape", "bad/version", ".", "", "x" * 100):
            with self.assertRaises(ValueError):
                self.build(version=version)
        with self.assertRaises(ValueError):
            self.build(target="/linux")
        (self.web / "link").symlink_to(self.repo / "LICENSE")
        with self.assertRaises(ValueError):
            self.build()
        (self.web / "link").unlink()
        PACKAGE.os.mkfifo(self.web / "fifo")
        with self.assertRaises(ValueError):
            self.build()

    def test_tampered_legal_content_is_rejected(self):
        (self.notices / "LICENSE").write_text("tampered")
        with self.assertRaises(ValueError):
            self.build()


if __name__ == "__main__":
    unittest.main(verbosity=2)
