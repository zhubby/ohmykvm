#!/usr/bin/env python3
"""Offline tests for deterministic Debian package generation."""
import hashlib
import importlib.util
import io
import json
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("package_deb", Path(__file__).with_name("package-deb.py"))
PACKAGE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = PACKAGE
SPEC.loader.exec_module(PACKAGE)


class DebianPackageTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.repo, self.release, self.web, self.notices = [self.root / n for n in ("repo", "release", "web", "notices")]
        for path in (self.repo, self.release, self.web, self.notices): path.mkdir()
        for name in ("LICENSE", "NOTICE", "README.md", "Cargo.lock", "web/package-lock.json"):
            path = self.repo / name; path.parent.mkdir(parents=True, exist_ok=True); path.write_text(name)
        (self.repo / "packaging").mkdir()
        for name in ("scripts", "configfs", "hidg", "systemd"):
            (self.repo / "packaging" / name).mkdir()
        for name in ("backup-state.py", "upgrade.sh", "rollback.sh", "uninstall.sh", "install.sh", "verify-release.py"):
            path = self.repo / "packaging/scripts" / name; path.write_text(name); path.chmod(0o755)
        (self.repo / "packaging/hidg/configfs-hidg.sh").write_text("helper"); (self.repo / "packaging/hidg/configfs-hidg.sh").chmod(0o755)
        (self.repo / "packaging/configfs/hid.conf.example").write_text("config")
        (self.repo / "packaging/ohmykvm.env.example").write_text("env")
        (self.repo / "docs").mkdir()
        for name in ("DEPLOYMENT.md", "HARDWARE_BRINGUP.md", "THIRD_PARTY.md"): (self.repo / "docs" / name).write_text(name)
        for name in ("ohmykvm.service", "ohmykvm-hid.service", "ohmykvm-hid-agent.service", "ohmykvm-capture-agent.service"): (self.repo / "packaging/systemd" / name).write_text(name)
        (self.repo / "packaging/systemd/ohmykvm.sysusers").write_text("u ohmykvm")
        (self.repo / "packaging/systemd/ohmykvm.tmpfiles").write_text("d /run/ohmykvm")
        for name in ("kvm-server", "hid-agent", "capture-agent"):
            path = self.release / name; path.write_bytes(b"fixture-" + name.encode()); path.chmod(0o755)
        (self.web / "index.html").write_text("web")
        (self.web / "assets").mkdir(); (self.web / "assets/app.js").write_text("app")
        (self.web / "assets" / ("a" * 100 + ".js")).write_text("long path")
        legal = self.notices / "LICENSE"; legal.write_text("third-party legal")
        digest = hashlib.sha256(legal.read_bytes()).hexdigest()
        inventory = {"schema_version": 1, "unresolved": [], "inputs": {n: hashlib.sha256((self.repo / n).read_bytes()).hexdigest() for n in ("Cargo.lock", "web/package-lock.json")}, "packages": [{"license_files": [{"path": "LICENSE", "bytes": legal.stat().st_size, "sha256": digest}]}]}
        (self.notices / "inventory.json").write_text(json.dumps(inventory)); (self.notices / "README.txt").write_text("scope")
        self.git = patch.object(PACKAGE.subprocess, "check_output", return_value="a" * 40 + "\n"); self.git.start(); self.addCleanup(self.git.stop)

    def build(self, name="ohmykvm.deb", version="1.2.3"):
        output = self.root / name
        manifest = PACKAGE.build(self.repo, self.release, self.web, self.notices, output, version, "arm64", validate_elf=False)
        return output, manifest

    @staticmethod
    def members(package):
        data = package.read_bytes(); assert data.startswith(b"!<arch>\n")
        offset = 8; result = {}
        while offset < len(data):
            header = data[offset:offset + 60]; offset += 60
            name = header[:16].decode().strip().rstrip("/")
            size = int(header[48:58].decode().strip())
            result[name] = data[offset:offset + size]; offset += size + size % 2
        return result

    def test_deterministic_deb_and_content(self):
        first, manifest = self.build(); second, _ = self.build("second.deb")
        self.assertEqual(first.read_bytes(), second.read_bytes())
        members = self.members(first)
        self.assertEqual(members["debian-binary"], b"2.0\n")
        with tarfile.open(fileobj=io.BytesIO(members["control.tar.gz"])) as archive:
            control = archive.extractfile("control").read().decode()
            self.assertIn("Package: ohmykvm", control.splitlines())
            self.assertIn("Description: OhMyKVM remote KVM control plane", control.splitlines())
            self.assertIn("Maintainer: OhMyKVM maintainers", control)
            self.assertIn("Architecture: arm64", control)
            self.assertIn("Depends: systemd, python3 (>= 3.9)", control)
            self.assertIn("Suggests: v4l-utils", control)
            postinst = archive.extractfile("postinst").read().decode().splitlines()
            self.assertIn("    systemd-sysusers /usr/lib/sysusers.d/ohmykvm.conf", postinst)
            self.assertIn("    systemd-tmpfiles --create /usr/lib/tmpfiles.d/ohmykvm.conf", postinst)
        with tarfile.open(fileobj=io.BytesIO(members["data.tar.gz"])) as archive:
            names = archive.getnames()
            self.assertEqual(archive.getmember("etc/ohmykvm").mode, 0o750)
            self.assertEqual(archive.getmember("usr/lib/systemd/system").mode, 0o755)
            seen = set()
            for member in archive:
                self.assertFalse(member.pax_headers, member.name)
                parent = Path(member.name).parent
                if parent != Path("."):
                    self.assertIn(str(parent), seen)
                if member.isdir():
                    seen.add(member.name)
            self.assertIn("usr/lib/ohmykvm/current", names)
            self.assertEqual(archive.getmember("usr/lib/ohmykvm/current").linkname, "releases/1.2.3")
            self.assertIn("usr/lib/systemd/system/ohmykvm.service", names)
            self.assertIn("usr/lib/ohmykvm/releases/1.2.3/MANIFEST.json", names)
        self.assertEqual(manifest["architecture"], "arm64")

    def test_rejects_non_elf_by_default_and_bad_inputs(self):
        with self.assertRaises(ValueError): PACKAGE.build(self.repo, self.release, self.web, self.notices, self.root / "bad.deb", "1.0", "arm64")
        with self.assertRaises(ValueError): PACKAGE.build(self.repo, self.release, self.web, self.notices, self.root / "bad.deb", "../escape", "arm64", validate_elf=False)
        with self.assertRaises(ValueError): PACKAGE.build(self.repo, self.release, self.web, self.notices, self.root / "bad-name.deb", "1.0", "arm64", package="OhMyKVM", validate_elf=False)
        output, _ = self.build()
        with self.assertRaises(FileExistsError): self.build()
        self.assertTrue(output.exists())

    def test_rejects_symlinks_and_special_files(self):
        (self.web / "bad").symlink_to(self.repo / "LICENSE")
        with self.assertRaises(ValueError): self.build("bad.deb")


if __name__ == "__main__": unittest.main(verbosity=2)
