"""Unit-test Windows smoke branches even on Unix; real console events run in CI."""
import signal
import subprocess
import unittest
from unittest import mock

import smoke


class WorkspaceLayoutTests(unittest.TestCase):
    def test_examples_directory_is_in_core_crate(self):
        self.assertEqual(smoke.EXAMPLES, smoke.ROOT / "src" / "core" / "examples")

    def test_javascript_smoke_fixture_exists(self):
        self.assertTrue((smoke.EXAMPLES / "custom_protocol.js").is_file())


class PlatformTests(unittest.TestCase):
    def test_windows_binary_paths_have_exe_suffix(self):
        with mock.patch.object(smoke, "WINDOWS", True), mock.patch.dict(smoke.os.environ, {"CARGO_TARGET_DIR": "target"}):
            self.assertEqual(smoke.binary("restai"), str(smoke.ROOT / "target/debug/restai.exe"))
            self.assertEqual(smoke.binary("mock_upstream", example=True),
                             str(smoke.ROOT / "target/debug/examples/mock_upstream.exe"))

    def test_unix_binary_paths_have_no_suffix(self):
        with mock.patch.object(smoke, "WINDOWS", False), mock.patch.dict(smoke.os.environ, {"CARGO_TARGET_DIR": "target"}):
            self.assertEqual(smoke.binary("restai"), str(smoke.ROOT / "target/debug/restai"))

    def test_windows_uses_a_process_group(self):
        with mock.patch.object(smoke, "WINDOWS", True), mock.patch.object(
                subprocess, "CREATE_NEW_PROCESS_GROUP", 512, create=True):
            self.assertEqual(smoke.process_options(), {"creationflags": 512})

    def test_unix_does_not_set_windows_creationflags(self):
        with mock.patch.object(smoke, "WINDOWS", False):
            self.assertEqual(smoke.process_options(), {})

    def test_windows_graceful_stop_sends_break_not_terminate(self):
        process = mock.Mock()
        with mock.patch.object(smoke, "WINDOWS", True), mock.patch.object(
                signal, "CTRL_BREAK_EVENT", 1, create=True):
            smoke.request_shutdown(process)
        process.send_signal.assert_called_once_with(1)
        process.terminate.assert_not_called()
        process.kill.assert_not_called()

    def test_unix_graceful_stop_uses_sigterm(self):
        process = mock.Mock()
        with mock.patch.object(smoke, "WINDOWS", False):
            smoke.request_shutdown(process)
        process.terminate.assert_called_once_with()
        process.send_signal.assert_not_called()

    def test_headless_windows_allocates_and_frees_its_console(self):
        kernel32 = mock.Mock()
        kernel32.GetConsoleCP.return_value = 0
        kernel32.AllocConsole.return_value = 1
        with mock.patch.object(smoke, "WINDOWS", True), mock.patch.object(smoke, "_console_api", return_value=kernel32):
            with smoke.console_session():
                kernel32.AllocConsole.assert_called_once_with()
                kernel32.FreeConsole.assert_not_called()
        kernel32.FreeConsole.assert_called_once_with()

    def test_existing_windows_console_is_not_detached(self):
        kernel32 = mock.Mock()
        kernel32.GetConsoleCP.return_value = 65001
        with mock.patch.object(smoke, "WINDOWS", True), mock.patch.object(smoke, "_console_api", return_value=kernel32):
            with smoke.console_session():
                pass
        kernel32.AllocConsole.assert_not_called()
        kernel32.FreeConsole.assert_not_called()

    def test_allocated_console_is_freed_on_failure(self):
        kernel32 = mock.Mock()
        kernel32.GetConsoleCP.return_value = 0
        kernel32.AllocConsole.return_value = 1
        with mock.patch.object(smoke, "WINDOWS", True), mock.patch.object(smoke, "_console_api", return_value=kernel32):
            with self.assertRaisesRegex(RuntimeError, "probe failed"):
                with smoke.console_session():
                    raise RuntimeError("probe failed")
        kernel32.FreeConsole.assert_called_once_with()

    def test_console_allocation_failure_is_reported(self):
        kernel32 = mock.Mock()
        kernel32.GetConsoleCP.return_value = 0
        kernel32.AllocConsole.return_value = 0
        with mock.patch.object(smoke, "WINDOWS", True), mock.patch.object(smoke, "_console_api", return_value=kernel32):
            with self.assertRaisesRegex(RuntimeError, "AllocConsole failed"):
                with smoke.console_session():
                    self.fail("must not start children without a console")
        kernel32.FreeConsole.assert_not_called()

    def test_nonzero_exit_is_not_a_successful_drain(self):
        child = mock.Mock()
        child.process.returncode = 1
        child.output.return_value = "failed"
        with self.assertRaisesRegex(RuntimeError, "exit=1: failed"):
            smoke.wait_stopped(child)


if __name__ == "__main__":
    unittest.main()
