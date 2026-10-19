"""A/B controls and scenario identity must survive the optimization."""
import unittest
from pathlib import Path
import tomllib
import benchmark_adaptive_https as b


class AdaptiveABTests(unittest.TestCase):
    def test_baseline_and_default_after_have_identical_config(self):
        before, _, after, adaptive, agent = b.contenders(Path('/before'),Path('/after'),Path('/agent'))
        for scenario in b.cross.https.SCENARIOS:
            args=(scenario,'https://127.0.0.1:1234',4321,Path('/ca.pem'))
            self.assertEqual(b.cross.configuration(before,*args),b.cross.configuration(after,*args))
            cfg=tomllib.loads(b.cross.configuration(adaptive,*args))
            self.assertEqual(cfg.pop('upstream_pool_max_shards'),16)
            self.assertEqual(cfg.pop('upstream_pool_target_requests'),100)
            self.assertEqual(cfg,tomllib.loads(b.cross.configuration(before,*args)))
        self.assertEqual(agent.product,'agentgateway')

    def test_all_original_scenarios_remain_shared(self):
        import benchmark_https
        self.assertIs(b.cross.https.SCENARIOS,benchmark_https.SCENARIOS)
        self.assertEqual(len(benchmark_https.SCENARIOS),14)


if __name__=='__main__':
    unittest.main()
