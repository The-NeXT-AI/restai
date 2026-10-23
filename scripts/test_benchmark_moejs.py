"""Unit tests for the benchmark's result parsing and execution ordering."""
import unittest
from benchmark_moejs import engine_order, parse_go_result, verify_plugin_blob


class BenchmarkMoejsTests(unittest.TestCase):
    def test_git_blob_validation(self):
        verify_plugin_blob(b"hello\n", "ce013625030ba8dba906f756967f9e9ca394464a", "test")
        with self.assertRaises(ValueError):
            verify_plugin_blob(b"changed\n", "ce013625030ba8dba906f756967f9e9ca394464a", "test")

    def test_serial_metrics(self):
        row = parse_go_result("BenchmarkHookSuite/moejs-8 18264 6434 ns/op 4389 B/op 29 allocs/op\nPASS\n", "suite", 1, 2)
        self.assertEqual(row["ops"], 18264)
        self.assertEqual(row["round"], 2)
        self.assertAlmostEqual(row["hooks_per_second"], 1e9 / 6434)
        self.assertIsNone(row["p99_ns"])
        self.assertEqual(row["go_metrics"]["allocs/op"], 29)

    def test_parallel_metrics(self):
        row = parse_go_result("BenchmarkHookSuiteParallel/moejs/gogc=default-8 100000 2000 ns/op 500000 hooks/s 4000 p50-ns 9000 p99-ns\nPASS\n", "parallel", 8, 1)
        self.assertEqual(row["hooks_per_second"], 500000)
        self.assertEqual(row["p50_ns"], 4000)
        self.assertEqual(row["p99_ns"], 9000)

    def test_reject_missing_or_failed_or_multiple(self):
        for text in ("PASS", "BenchmarkX 1 100 ns/op\nFAIL", "BenchmarkX 1 100 ns/op\nBenchmarkY 1 100 ns/op\nPASS"):
            with self.assertRaises(ValueError):
                parse_go_result(text, "suite", 1, 1)

    def test_order_rotates_and_reverses_without_dropping_engines(self):
        orders = [engine_order(i) for i in range(6)]
        self.assertEqual(len({tuple(o) for o in orders}), 6)
        for order in orders:
            self.assertEqual(set(order), {"moejs", "restai-isolated", "restai-inline"})


if __name__ == "__main__":
    unittest.main()
