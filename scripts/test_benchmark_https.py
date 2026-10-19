"""Deterministic HTTPS methodology tests, not timing thresholds."""
import unittest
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


if __name__ == '__main__':
    unittest.main()
