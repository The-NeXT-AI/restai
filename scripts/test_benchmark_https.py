"""Deterministic HTTPS methodology tests, not timing thresholds."""
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch
from pathlib import Path
import tomllib
import benchmark_https as bench


class HTTPSMethodologyTests(unittest.TestCase):
    def test_comparison_changes_only_explicit_pool_shards(self):
        for scenario in bench.SCENARIOS:
            before = tomllib.loads(bench.gateway_config(scenario, 'https://127.0.0.1:12345', 12346, Path('/test/ca.pem')))
            after = tomllib.loads(bench.gateway_config(scenario, 'https://127.0.0.1:12345', 12346, Path('/test/ca.pem'), 4))
            self.assertEqual(after.pop('upstream_pool_shards'), 4)
            self.assertEqual(before, after)
            self.assertEqual(before['workers'], 2)
            self.assertEqual(before['max_inflight'], 4096)
            self.assertNotIn('danger_accept_invalid_certs', before)

    def test_explicit_trust_can_be_absent_for_negative_test(self):
        text = bench.gateway_config(bench.SCENARIOS[0], 'https://127.0.0.1:12345', 12346, None)
        self.assertNotIn('upstream_ca_file', text)

    def test_protocol_and_content_matrix_has_controls(self):
        self.assertTrue(any(s.protocol == 'h1' and s.cold for s in bench.SCENARIOS))
        self.assertTrue(any(s.protocol == 'h2' and s.max_streams == 32 for s in bench.SCENARIOS))
        self.assertTrue(any(s.concurrency == 1024 for s in bench.SCENARIOS))
        self.assertTrue(any(s.wave and s.pace_ms * s.case.tokens >= 30000 for s in bench.SCENARIOS))
        self.assertTrue(any(s.protocol == 'h1' and s.stream for s in bench.SCENARIOS))

    def test_summary_uses_round_median_and_preserves_error_counts(self):
        records = [dict(scenario='case', kind='after', requests=100, errors=e, rps=rps, warmup_requests=20, warmup_errors=e,
                        latency_p99_ms=lat, upstream_live_connections=conns)
                   for rps, lat, conns, e in [(100, 3, 8, 0), (10, 9, 7, 1), (50, 6, 9, 0)]]
        summary = bench.summarize(records)[0]
        self.assertEqual(summary['rps'], 50)
        self.assertEqual(summary['latency_p99_ms'], 6)
        self.assertEqual(summary['upstream_live_connections'], 8)
        self.assertEqual(summary['errors'], 1)
        self.assertFalse(summary['valid_for_comparison'])
        self.assertEqual(summary['warmup_errors'], 1)
        self.assertEqual(summary['warmup_requests'], 60)
        self.assertEqual(summary['rps_min'], 10)
        self.assertEqual(summary['rps_max'], 100)


class PlatformCompatibilityTests(unittest.TestCase):
    def test_pure_https_helpers_import_without_unix_resource_module(self):
        # Exercise actual imports in a fresh interpreter rather than reusing
        # cached modules from a Unix host running this test suite.
        code = ("import sys; sys.modules['resource'] = None; "
                "sys.path.insert(0, 'scripts'); "
                "import benchmark_https as h; "
                "import benchmark_https_gateways; import benchmark_adaptive_https; "
                "assert h.resource is None; assert len(h.SCENARIOS) == 14")
        completed = subprocess.run([sys.executable, "-B", "-c", code], cwd=bench.ROOT,
                                   capture_output=True, text=True, timeout=30)
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)

    def test_fd_limit_requires_resource_instead_of_silently_ignoring_it(self):
        with patch.object(bench, "resource", None):
            with self.assertRaisesRegex(RuntimeError, "requires Unix resource limits"):
                bench.raise_child_fd_limit()

    def test_unix_child_fd_limit_remains_bounded_by_hard_limit(self):
        for hard, expected in ((4096, 4096), (16384, 8192), (-1, 8192)):
            resource = Mock(RLIMIT_NOFILE=7, RLIM_INFINITY=-1)
            resource.getrlimit.return_value = (1024, hard)
            with self.subTest(hard=hard), patch.object(bench, "resource", resource):
                bench.raise_child_fd_limit()
            resource.setrlimit.assert_called_once_with(7, (expected, hard))


if __name__ == '__main__':
    unittest.main()
