"""Fixture byte integrity and Windows-style Git checkout regressions; offline."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import check_protocol_fixtures as integrity


class ProtocolFixtures(unittest.TestCase):
    def test_reviewed_fixtures_pass_byte_integrity_check(self):
        fixtures, sources = integrity.check()
        self.assertEqual(fixtures, 5)
        self.assertGreater(sources, 0)

    def test_windows_style_git_checkout_preserves_reviewed_fixture_bytes(self):
        manifest = json.loads(integrity.MANIFEST.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory(prefix="restai-fixture-checkout-") as directory:
            root = Path(directory).resolve()
            def git(*args):
                return subprocess.run(["git", "-C", str(root), *args], check=True,
                                      capture_output=True)
            git("init", "--quiet")
            git("config", "core.autocrlf", "true")
            git("config", "core.eol", "crlf")
            git("config", "core.safecrlf", "false")
            shutil.copyfile(integrity.ROOT / ".gitattributes", root / ".gitattributes")
            paths = []
            for fixture in manifest["fixtures"]:
                path = root / fixture["path"]
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(integrity.ROOT / fixture["path"], path)
                paths.append(path)
            control = root / "unprotected.txt"
            control.write_bytes(b"first\nsecond\n")
            git("add", "--", ".gitattributes", "src", "unprotected.txt")
            for path in [*paths, control]:
                path.unlink()
            git("checkout-index", "--all", "--force")
            # Prove Windows-style conversion is active, rather than merely
            # running the integrity check against our original LF files.
            self.assertEqual(control.read_bytes(), b"first\r\nsecond\r\n")
            for fixture in manifest["fixtures"]:
                data = (root / fixture["path"]).read_bytes()
                self.assertEqual(hashlib.sha256(data).hexdigest(), fixture["sha256"],
                                 fixture["path"])
                self.assertEqual(data, (integrity.ROOT / fixture["path"]).read_bytes())

    def test_line_ending_or_content_changes_still_fail_raw_byte_review(self):
        manifest = json.loads(integrity.MANIFEST.read_text(encoding="utf-8"))
        with tempfile.TemporaryDirectory(prefix="restai-fixture-integrity-") as directory:
            root = Path(directory).resolve()
            for fixture in manifest["fixtures"]:
                path = root / fixture["path"]
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(integrity.ROOT / fixture["path"], path)
            manifest_path = root / "manifest.json"
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            path = root / manifest["fixtures"][0]["path"]
            original = path.read_bytes()
            for changed in (original.replace(b"\n", b"\r\n"), original + b" "):
                path.write_bytes(changed)
                with patch.object(integrity, "ROOT", root), patch.object(integrity, "MANIFEST", manifest_path):
                    with self.assertRaisesRegex(AssertionError, "unreviewed fixture change"):
                        integrity.check()


if __name__ == "__main__":
    unittest.main()
