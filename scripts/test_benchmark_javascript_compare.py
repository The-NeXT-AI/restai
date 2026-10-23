import json
import unittest
from benchmark_javascript_compare import order_for_round, run_restai, summarize


class JavascriptCompareTests(unittest.TestCase):
    def test_order_has_each_build_once_and_rotates(self):
        for index in range(10):
            self.assertEqual(set(order_for_round(index)), {"before-isolated", "after-isolated", "before-inline", "after-inline", "moejs"})
        self.assertGreater(len({tuple(order_for_round(i)) for i in range(10)}), 5)

    def test_validation_cannot_be_silently_skipped(self):
        with self.assertRaises(ValueError):
            run_restai('{"ops":269}', "after-inline", "suite", 1, 1)
        text = json.dumps(dict(validation_cases=269, expected_throws=46))+"\n"+json.dumps(dict(ops=269, kind="suite", workers=1))
        row = run_restai(text, "after-inline", "suite", 1, 3)
        self.assertEqual(row["engine"], "after-inline")
        self.assertEqual(row["round"], 3)

    def test_summary_keeps_median_range_and_operation_count(self):
        rows = [dict(kind="suite", workers=1, engine="after-inline", hooks_per_second=rate, ns_per_op=1000, p50_ns=None, p99_ns=None, ops=269) for rate in [5, 1, 3]]
        row = summarize(rows)[0]
        self.assertEqual((row["hooks_per_second"], row["min_hooks_per_second"], row["max_hooks_per_second"]), (3, 1, 5))
        self.assertEqual(row["calls"], 807)
        self.assertIsNone(row["p99_us"])


if __name__ == "__main__":
    unittest.main()
