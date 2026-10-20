"""Deterministic tests of cross-gateway HTTPS comparison methodology."""
import json
from pathlib import Path
import tomllib
import unittest
import benchmark_https as h
import benchmark_https_gateways as b


class CrossHTTPSMethodologyTests(unittest.TestCase):
    def test_restai_controls_change_only_pool_shards(self):
        one=b.Contender('restai','restai',Path('/restai'),1)
        four=b.Contender('restai_sharded','restai',Path('/restai'),4)
        a=tomllib.loads(b.configuration(one,h.SCENARIOS[0],'https://127.0.0.1:1234',4321,Path('/ca.pem')))
        c=tomllib.loads(b.configuration(four,h.SCENARIOS[0],'https://127.0.0.1:1234',4321,Path('/ca.pem')))
        self.assertEqual(a.pop('upstream_pool_shards'),1)
        self.assertEqual(c.pop('upstream_pool_shards'),4)
        self.assertEqual(a,c)
        self.assertEqual(a['max_inflight'],4096)
        self.assertEqual(a['workers'],2)

    def test_adaptive_changes_only_explicit_pool_controls(self):
        fixed=b.Contender('before','restai',Path('/before'),1)
        adaptive=b.Contender('adaptive','restai',Path('/after'),1,16,100)
        args=(h.SCENARIOS[0],'https://127.0.0.1:1234',4321,Path('/ca.pem'))
        plain=tomllib.loads(b.configuration(fixed,*args))
        tuned=tomllib.loads(b.configuration(adaptive,*args))
        self.assertEqual(tuned.pop('upstream_pool_max_shards'),16)
        self.assertEqual(tuned.pop('upstream_pool_target_requests'),100)
        self.assertEqual(tuned,plain)

    def test_agent_uses_explicit_root_not_insecure_or_hostname_override(self):
        contender=b.Contender('agentgateway','agentgateway',Path('/agent'))
        cfg=json.loads(b.configuration(contender,h.SCENARIOS[0],'https://127.0.0.1:1234',4321,Path('/ca.pem')))
        self.assertEqual(cfg['llm']['models'][0]['backendTLS'],{'root':str(Path('/ca.pem'))})
        self.assertEqual(cfg['config']['workerThreads'],2)
        negative=json.loads(b.configuration(contender,h.SCENARIOS[0],'https://127.0.0.1:1234',4321,None))
        self.assertNotIn('backendTLS',negative['llm']['models'][0])

    def test_tensorzero_does_not_silently_enable_insecure_e2e_proxy(self):
        c=b.Contender('tensorzero','tensorzero',Path('/tz'))
        cfg=b.configuration(c,h.SCENARIOS[0],'https://127.0.0.1:1234',4321,Path('/ca.pem'))
        self.assertIn('observability.enabled = false',cfg)
        self.assertNotIn('insecure',cfg)
        self.assertNotIn('proxy',cfg)

    def test_uses_exact_prior_scenario_definitions(self):
        self.assertIs(b.https.SCENARIOS,h.SCENARIOS)
        self.assertEqual(len(h.SCENARIOS),14)

    def test_any_failed_or_missing_round_invalidates_comparison(self):
        base=dict(scenario='case',kind='agentgateway',requests=100,errors=0,warmup_requests=5,warmup_errors=0,
                  valid_for_comparison=True,rps=100)
        self.assertFalse(b.summarize([base],3)[0]['valid_for_comparison'])
        rows=[dict(base,rps=r) for r in (10,100,50)]
        self.assertTrue(b.summarize(rows,3)[0]['valid_for_comparison'])
        self.assertEqual(b.summarize(rows,3)[0]['rps'],50)
        rows[1].update(valid_for_comparison=False,errors=2,warmup_errors=3)
        summary=b.summarize(rows,3)[0]
        self.assertFalse(summary['valid_for_comparison'])
        self.assertEqual(summary['errors'],2)
        self.assertEqual(summary['warmup_errors'],3)


if __name__=='__main__':
    unittest.main()
