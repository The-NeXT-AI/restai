import unittest
from benchmark_javascript_lazy import augment, order_for_round


class LazyBenchmarkTests(unittest.TestCase):
    def test_augmentation_preserves_hooks_expected_results_and_original_inputs(self):
        cases = [dict(plugin="p", name="c", input=dict(hook="f", path=[], args=[{"x": 1}]), expected={"y": 2}, expected_error="")]
        out = augment(cases)
        self.assertNotIn("__lazy_unread", cases[0]["input"])
        self.assertEqual({k: v for k, v in out[0]["input"].items() if k != "__lazy_unread"}, cases[0]["input"])
        for key in ["plugin", "name", "expected", "expected_error"]:
            self.assertEqual(out[0][key], cases[0][key])
        self.assertEqual(len(out[0]["input"]["__lazy_unread"]["rows"]), 512)

    def test_refuses_to_overwrite_existing_packet_field(self):
        with self.assertRaises(ValueError):
            augment([dict(input={"__lazy_unread": 1})])

    def test_order_alternates_without_dropping_binaries_or_modes(self):
        a, b = order_for_round(0), order_for_round(1)
        self.assertEqual(a, list(reversed(b)))
        self.assertEqual(set(a), {"before-inline", "after-inline", "before-isolated", "after-isolated"})


if __name__ == "__main__":
    unittest.main()
