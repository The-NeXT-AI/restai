"""Tool-cache regressions without downloads, compilation, or GitHub access."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import setup_wasm_bindgen as setup

VERSION = "0.2.129"


class ToolCacheTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="restai-wasm-tool-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve() / "tool cache with spaces"

    def result(self, version=VERSION):
        return subprocess.CompletedProcess([], 0, stdout=f"wasm-bindgen {version}\n", stderr="")

    def test_exact_cached_version_does_not_compile(self):
        with patch.object(setup.subprocess, "run", return_value=self.result()) as run:
            binary = setup.ensure_tool(self.root, VERSION)
        self.assertEqual(binary.parent, self.root / "bin")
        self.assertEqual(run.call_count, 1)
        self.assertEqual(run.call_args.args[0], [str(binary), "--version"])
        self.assertTrue(run.call_args.kwargs["check"])

    def test_cold_missing_executable_installs_locked_version_into_isolated_root(self):
        with patch.object(setup.subprocess, "run", side_effect=[FileNotFoundError(), self.result(), self.result()]) as run:
            binary = setup.ensure_tool(self.root, VERSION)
        self.assertEqual(run.call_args_list[1].args[0], [
            "cargo", "install", "wasm-bindgen-cli", "--version", VERSION,
            "--locked", "--root", str(self.root), "--force"])
        self.assertTrue(run.call_args_list[1].kwargs["check"])
        self.assertEqual(run.call_args_list[2].args[0], [str(binary), "--version"])

    def test_stale_version_is_replaced_even_when_cargo_metadata_exists(self):
        with patch.object(setup.subprocess, "run", side_effect=[self.result("0.2.128"), self.result(), self.result()]) as run:
            setup.ensure_tool(self.root, VERSION)
        self.assertIn("--force", run.call_args_list[1].args[0])

    def test_unusable_cached_binary_is_rebuilt(self):
        for error in (OSError("exec format error"), subprocess.CalledProcessError(1, ["probe"]),
                      subprocess.TimeoutExpired(["probe"], 10)):
            with self.subTest(error=error), patch.object(setup.subprocess, "run", side_effect=[error, self.result(), self.result()]) as run:
                setup.ensure_tool(self.root, VERSION)
                self.assertEqual(run.call_args_list[1].args[0][0:3], ["cargo", "install", "wasm-bindgen-cli"])

    def test_install_failure_is_not_treated_as_a_cache_hit(self):
        with patch.object(setup.subprocess, "run", side_effect=[FileNotFoundError(), subprocess.CalledProcessError(1, ["cargo"])]) as run:
            with self.assertRaises(subprocess.CalledProcessError):
                setup.ensure_tool(self.root, VERSION)
        self.assertEqual(run.call_count, 2)

    def test_wrong_version_after_install_fails_closed(self):
        with patch.object(setup.subprocess, "run", side_effect=[FileNotFoundError(), self.result(), self.result("0.2.128")]):
            with self.assertRaisesRegex(RuntimeError, "does not match required version"):
                setup.ensure_tool(self.root, VERSION)

    def test_version_must_be_pinned_not_a_range_or_command(self):
        for version in ("latest", "^0.2.129", "0.2.129\n", "--git evil", "0.2"):
            with self.subTest(version=version), patch.object(setup.subprocess, "run") as run:
                with self.assertRaises(ValueError):
                    setup.ensure_tool(self.root, version)
                run.assert_not_called()

    def test_newline_in_cache_path_cannot_inject_another_path_entry(self):
        with patch.object(setup.subprocess, "run") as run:
            with self.assertRaises(ValueError):
                setup.ensure_tool(self.root / "bad\npath", VERSION)
            run.assert_not_called()

    def test_only_verified_tool_directory_is_appended_to_github_path(self):
        path_file = self.root.parent / "github-path"
        path_file.write_text("existing-entry\n", encoding="utf-8")
        binary = self.root / "bin" / "wasm-bindgen"
        with patch.object(setup, "ensure_tool", return_value=binary), patch.dict(os.environ, {"GITHUB_PATH": str(path_file)}), patch("builtins.print"):
            setup.main(["--root", str(self.root), "--version", VERSION])
        self.assertEqual(path_file.read_text(encoding="utf-8"), f"existing-entry\n{binary.parent}\n")

    def test_failed_verification_never_exports_path(self):
        path_file = self.root.parent / "github-path"
        with patch.object(setup, "ensure_tool", side_effect=RuntimeError("unverified")), patch.dict(os.environ, {"GITHUB_PATH": str(path_file)}):
            with self.assertRaisesRegex(RuntimeError, "unverified"):
                setup.main(["--root", str(self.root), "--version", VERSION])
        self.assertFalse(path_file.exists())


if __name__ == "__main__":
    unittest.main()
