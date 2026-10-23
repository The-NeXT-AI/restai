import json
import unittest
from benchmark_javascript_shared import CASES, parse, summarize


class SharedBenchmarkTest(unittest.TestCase):
    def rows(self):
        return [dict(case=c, workload="synthetic_shared_public_filter", execution="inline",
                     ops=100, mean_us=20.0, elapsed_seconds=0.2) for c in sorted(CASES)]

    def test_complete_positive_rows_only(self):
        rows = parse("\n".join(map(json.dumps, self.rows())), "after-inline", 1)
        self.assertEqual(len(rows), 6)
        self.assertTrue(all(r["engine"] == "after-inline" for r in rows))
        for bad in [self.rows()[:-1], self.rows()+[self.rows()[0]],
                    [{**r, "ops": 0} for r in self.rows()],
                    [{**r, "execution": "isolated"} for r in self.rows()]]:
            with self.assertRaises(ValueError):
                parse("\n".join(map(json.dumps, bad)), "after-inline", 1)

    def test_summary_preserves_all_rounds(self):
        rows = []
        for i, value in enumerate([10.0, 100.0, 20.0]):
            batch = [{**r, "mean_us": value} for r in self.rows()]
            rows += parse("\n".join(map(json.dumps, batch)), "after-inline", i+1)
        for row in summarize(rows):
            self.assertEqual((row["rounds"], row["calls"], row["mean_us"]), (3, 300, 20))
            self.assertEqual((row["min_mean_us"], row["max_mean_us"]), (10, 100))
