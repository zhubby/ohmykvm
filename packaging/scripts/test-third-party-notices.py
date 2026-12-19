#!/usr/bin/env python3
"""Tests for dependency inventory generation using local temporary fixtures."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("third-party-notices.py")
SPEC = importlib.util.spec_from_file_location("third_party_notices", SCRIPT)
NOTICES = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(NOTICES)


class NoticeTests(unittest.TestCase):
    def test_recursive_legal_files_and_safe_symlinks(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            root = directory / "package"
            output = directory / "output"
            for name in ["LICENSE-MIT", "vendor/NOTICE", "licenses/vendor.txt", "sub/file.js.LICENSE", "ThirdPartyNotices.txt", "target/LICENSE", "node_modules/vendor/LICENSE", "src/code.c"]:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(name)
            external = directory / "external"
            external.write_text("outside")
            (root / "LICENSE-external").symlink_to(external)
            (root / "linked").symlink_to(directory, target_is_directory=True)
            diagnostics = []
            records = NOTICES.copy_legal(root, output, "fixture", diagnostics)
            self.assertEqual({record["source_path"] for record in records}, {"LICENSE-MIT", "vendor/NOTICE", "licenses/vendor.txt", "sub/file.js.LICENSE", "ThirdPartyNotices.txt"})
            self.assertEqual(len(diagnostics), 1)
            self.assertIn("escapes package root", diagnostics[0])
            for record in records:
                data = (root / record["source_path"]).read_bytes()
                self.assertEqual(record["sha256"], NOTICES.sha256(data))
                self.assertEqual(Path(record["path"]).read_bytes(), data)

    def test_binary_oversized_and_missing_declared_files_are_diagnosed(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "package"
            root.mkdir()
            (root / "LICENSE").write_bytes(b"binary\x00data")
            (root / "NOTICE").write_bytes(b"a" * 20)
            diagnostics = []
            with patch.object(NOTICES, "MAX_LEGAL_BYTES", 10):
                records = NOTICES.copy_legal(root, Path(temporary) / "out", "fixture", diagnostics, "missing.txt")
            self.assertEqual(records, [])
            self.assertEqual(len(diagnostics), 3)

    def test_sqlite_notice_comment_is_preserved_verbatim(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "package"
            source = root / "sqlite3/sqlite3.c"
            source.parent.mkdir(parents=True)
            notice = b"/*\n** The author disclaims copyright to this source code.\n** retained upstream text\n*/"
            source.write_bytes(b"/* amalgamation preamble */\nint a;\n" + notice + b"\nint b;")
            diagnostics = []
            records = NOTICES.embedded_notices({"name": "libsqlite3-sys"}, root, Path(temporary) / "out", diagnostics)
            self.assertEqual(diagnostics, [])
            self.assertEqual(len(records), 1)
            self.assertEqual(Path(records[0]["path"]).read_bytes(), notice + b"\n")

    def test_npm_uses_production_lock_entries_and_checks_installed_versions(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            web = root / "web"
            web.mkdir()
            lock = {"lockfileVersion": 3, "packages": {"": {}, "node_modules/prod": {"version": "1.0", "license": "MIT", "resolved": "https://registry.npmjs.org/prod.tgz", "integrity": "sha512-fixture"}, "node_modules/dev": {"version": "1.0", "dev": True}, "node_modules/dev-optional": {"version": "1.0", "devOptional": True}}}
            (web / "package-lock.json").write_text(json.dumps(lock))
            installed = web / "node_modules/prod"
            installed.mkdir(parents=True)
            (installed / "package.json").write_text(json.dumps({"name": "prod", "version": "2.0", "license": "MIT"}))
            (installed / "LICENSE").write_text("fixture license")
            optional = web / "node_modules/dev-optional"
            optional.mkdir(parents=True)
            (optional / "package.json").write_text(json.dumps({"name": "dev-optional", "version": "1.0", "license": "MIT"}))
            (optional / "LICENSE").write_text("optional production fixture license")
            diagnostics = []
            packages = NOTICES.npm_packages(root, root / "out", diagnostics)
            self.assertEqual(len(packages), 2)
            self.assertEqual({package["name"] for package in packages}, {"prod", "dev-optional"})
            self.assertEqual(len(diagnostics), 1)
            self.assertIn("does not match", diagnostics[0])

    def test_missing_declaration_and_files_are_unresolved(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            package_root = root / "dependency"
            package_root.mkdir()
            package = {"id": "fixture", "name": "fixture", "version": "1.0", "manifest_path": str(package_root / "Cargo.toml"), "source": "registry+https://example.invalid", "license": None, "license_file": None}
            metadata = {"workspace_members": [], "packages": [package]}
            (root / "Cargo.lock").write_text("# fixture lockfile\n")
            diagnostics = []
            with patch.object(NOTICES.subprocess, "check_output", return_value=json.dumps(metadata)) as run:
                packages = NOTICES.cargo_packages(root, root / "out", True, diagnostics)
            self.assertEqual(packages[0]["declared_license"], None)
            self.assertEqual(len(diagnostics), 2)
            self.assertIn("--locked", run.call_args.args[0])
            self.assertIn("--offline", run.call_args.args[0])

    def test_supplemental_notice_requires_pinned_source_and_content(self):
        with tempfile.TemporaryDirectory() as temporary:
            repository = Path(temporary)
            source = repository / "source"
            source.mkdir()
            (source / ".cargo_vcs_info.json").write_text(json.dumps({"git": {"sha1": "abc"}, "path_in_vcs": "crate"}))
            supplement = repository / "packaging/licenses/fixture-1.0"
            supplement.mkdir(parents=True)
            data = b"upstream license\n"
            (supplement / "LICENSE").write_bytes(data)
            provenance = {"name": "fixture", "version": "1.0", "upstream_commit": "abc", "path_in_vcs": "crate", "source_url": "https://example.invalid/abc/LICENSE", "sha256": NOTICES.sha256(data)}
            provenance_path = supplement / "PROVENANCE.json"
            provenance_path.write_text(json.dumps(provenance))
            package = {"name": "fixture", "version": "1.0"}
            diagnostics = []
            records = NOTICES.supplemental_notices(package, source, repository, repository / "out", diagnostics)
            self.assertEqual(len(records), 2)
            self.assertEqual(diagnostics, [])
            provenance["upstream_commit"] = "different"
            provenance_path.write_text(json.dumps(provenance))
            self.assertEqual(NOTICES.supplemental_notices(package, source, repository, repository / "out", diagnostics), [])
            self.assertEqual(len(diagnostics), 1)


if __name__ == "__main__":
    unittest.main()
