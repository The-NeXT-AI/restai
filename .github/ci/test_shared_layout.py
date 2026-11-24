"""Deterministic directory ownership regressions; no subprocess or network needed."""
from pathlib import Path
import tempfile
import unittest

import check_shared_boundaries as boundaries


class SourceLayoutTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="restai-layout-")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        for name in boundaries.SOURCE_LAYOUT:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("// fixture\n")

    def test_current_workspace_and_complete_fixture_have_one_owner(self):
        boundaries.check_source_layout()
        boundaries.check_source_layout(self.root)

    def test_missing_role_owner_is_rejected(self):
        (self.root / "src/kernel/src/protocol/adapter.rs").unlink()
        with self.assertRaisesRegex(SystemExit, "Missing implementation owner"):
            boundaries.check_source_layout(self.root)

    def test_old_codec_protocol_copy_is_rejected(self):
        (self.root / "src/kernel/src/codec/protocol").mkdir(parents=True)
        with self.assertRaisesRegex(SystemExit, "Legacy/flat implementation"):
            boundaries.check_source_layout(self.root)

    def test_flat_source_return_is_rejected(self):
        (self.root / "src/gateway_runtime/src/routing.rs").write_text("// copy\n")
        with self.assertRaisesRegex(SystemExit, "Legacy/flat implementation"):
            boundaries.check_source_layout(self.root)

    def test_uncompiled_user_backup_is_not_deleted_or_treated_as_code(self):
        path = self.root / "src/gateway_runtime/src/config.rs.orig"
        path.write_text("user backup\n")
        boundaries.check_source_layout(self.root)
        self.assertEqual(path.read_text(), "user backup\n")


if __name__ == "__main__":
    unittest.main()
