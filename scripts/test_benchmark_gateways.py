"""Deterministic regressions for benchmark methodology, not wall-clock thresholds."""
import json
import tomllib
import unittest

import benchmark_gateways as bench


def sse(*values):
    return ''.join('data: '+(value if isinstance(value, str) else json.dumps(value))+'\n\n'
                   for value in values).encode()


def completion(text='hello ', count=1):
    return sse({'choices': [{'delta': {'content': text}, 'finish_reason': None}]},
               {'choices': [{'delta': {}, 'finish_reason': 'stop'}]},
               {'choices': [], 'usage': {'prompt_tokens': 5, 'completion_tokens': count}}, '[DONE]')


class SemanticsTests(unittest.TestCase):
    def test_json_content_and_usage_are_checked(self):
        body = {'choices': [{'message': {'content': 'hello world'}}],
                'usage': {'prompt_tokens': 5, 'completion_tokens': 2}}
        self.assertEqual(bench.validate_payload(json.dumps(body), False, 32)['text_bytes'], 11)
        body['usage']['prompt_tokens'] = 0
        with self.assertRaises(AssertionError):
            bench.validate_payload(json.dumps(body), False, 32)

    def test_complete_sse(self):
        self.assertEqual(bench.validate_payload(completion(), True, 1)['text_bytes'], 6)

    def test_missing_done_is_not_fast_success(self):
        with self.assertRaises(AssertionError):
            bench.validate_payload(completion().replace(b'data: [DONE]\n\n', b''), True, 1)

    def test_incomplete_or_reordered_text_is_rejected(self):
        with self.assertRaises(AssertionError):
            bench.validate_payload(completion(), True, 2)
        with self.assertRaises(AssertionError):
            bench.validate_payload(completion('hello 00001. hello 00000. ', 2), True, 2, True)

    def test_wrong_usage_is_rejected(self):
        with self.assertRaises(AssertionError):
            bench.validate_payload(completion().replace(b'"prompt_tokens": 5', b'"prompt_tokens": 0'), True, 1)

    def test_crlf_and_burst(self):
        payload = completion('hello 00000. hello 00001. ', 2).replace(b'\n', b'\r\n')
        self.assertEqual(bench.validate_payload(payload, True, 2, True)['usage']['completion_tokens'], 2)

    def test_sse_errors_are_rejected(self):
        with self.assertRaises(AssertionError):
            bench.validate_payload(sse({'error': 'upstream failed'}), True, 1)


class MethodologyTests(unittest.TestCase):
    def test_configs_are_loopback_and_no_caching(self):
        case = bench.CASES[0]
        for kind in ('restai', 'restai_before', 'agentgateway', 'helicone', 'tensorzero', 'respan'):
            text = bench.gateway_config(kind, case, 'http://127.0.0.1:12345', 12346, 2)
            config = tomllib.loads(text) if kind in ('restai', 'restai_before', 'tensorzero', 'respan') else json.loads(text)
            self.assertIn('127.0.0.1', text)
            self.assertNotIn('https://', text)
            self.assertTrue(config)
        agent = json.loads(bench.gateway_config('agentgateway', case, 'http://127.0.0.1:12345', 12346, 2))
        self.assertEqual(agent['gateways']['default']['bindAddress'], '127.0.0.1')
        self.assertEqual(agent['config']['adminAddr'], 'off')

    def test_conversion_upstream_is_anthropic(self):
        case = bench.CASES[1]
        for kind in ('restai', 'restai_before', 'agentgateway', 'helicone', 'tensorzero', 'respan'):
            text = bench.gateway_config(kind, case, 'http://127.0.0.1:12345', 12346, 2)
            self.assertIn('anthropic', text)

    def test_stats_detect_cache_and_stream_mode_changes(self):
        before = {'json/openai': {'json': 4, 'sse': 3}}
        after = {'json/openai': {'json': 7, 'sse': 3}}
        self.assertEqual(bench.stats_delta(before, after), {'json/openai': {'json': 3, 'sse': 0}})
        self.assertEqual(bench.stats_delta(after, after), {})

    def test_three_round_statistics_are_medians_not_best_samples(self):
        records = [dict(kind='restai', case='json_small_raw', concurrency=32, requests=100,
                        errors=0, rps=rps, latency_p99_ms=p99)
                   for rps, p99 in [(10, 30), (50, 10), (30, 20)]]
        summary = bench.summarize(records)[0]
        self.assertEqual(summary['rps'], 30)
        self.assertEqual(summary['latency_p99_ms'], 20)
        self.assertEqual(summary['requests'], 300)
        self.assertEqual(summary['rounds'], 3)

    def test_upstream_checks_real_protocol_conversion(self):
        case = bench.CASES[1]
        body = {'model': 'mock-model', 'max_tokens': 32768, 'stream': False,
                'messages': [{'role': 'user', 'content': [{'type': 'text', 'text': 'x'*256}]}]}
        request = {'path': '/json/anthropic/v1/messages', 'body': body}
        self.assertEqual(bench.validate_upstream([request], case)['upstream_protocol'], 'anthropic')
        body['messages'][0]['content'][0]['text'] = 'wrong'
        with self.assertRaises(AssertionError):
            bench.validate_upstream([request], case)

    def test_baseline_uses_identical_restai_config_and_target(self):
        case = bench.CASES[5]
        upstream = 'http://127.0.0.1:12345'
        self.assertEqual(bench.gateway_config('restai_before', case, upstream, 12346, 2),
                         bench.gateway_config('restai', case, upstream, 12346, 2))
        self.assertEqual(bench.target('restai_before', case, upstream, 12346),
                         bench.target('restai', case, upstream, 12346))

    def test_feature_variants_preserve_base_limits_and_route_to_same_upstream(self):
        upstream = 'http://127.0.0.1:12345'
        for case in (bench.CASES[0], bench.CASES[1], bench.CASES[4], bench.CASES[5]):
            base = tomllib.loads(bench.gateway_config('restai', case, upstream, 12346, 2))
            for kind in ('restai_features', 'restai_observed'):
                config = tomllib.loads(bench.gateway_config(kind, case, upstream, 12346, 2))
                self.assertEqual({k: v for k, v in config.items()
                                  if k not in ('routing', 'observability')}, base)
                deployment, = config['routing']['deployments']
                self.assertEqual(deployment['protocol'], case.protocol)
                self.assertEqual(deployment['url'], base['routes'][0]['upstream_url'])
                self.assertEqual(deployment['model'], 'mock-model')
                rule, = config['routing']['models']
                self.assertEqual(rule['path'], '/v1/chat/completions')
                self.assertEqual(rule['model'], 'mock-model')
                self.assertEqual(rule['deployments'], [deployment['id']])
                self.assertEqual(bench.target(kind, case, upstream, 12346),
                                 bench.target('restai', case, upstream, 12346))

    def test_usage_analytics_is_separate_from_routing_metrics_and_tracing(self):
        case = bench.CASES[4]
        upstream = 'http://127.0.0.1:12345'
        configs = [tomllib.loads(bench.gateway_config(kind, case, upstream, 12346, 2))
                   for kind in ('restai_features', 'restai_observed')]
        for config, usage in zip(configs, (False, True)):
            self.assertEqual(config['observability'],
                             {'enabled': True, 'trace_context': True, 'usage': usage})
            self.assertNotIn('accounting', config)
            self.assertNotIn('report_file', config['observability'])
        configs[0]['observability']['usage'] = True
        self.assertEqual(configs[0], configs[1])

    def test_respan_base_urls_and_optional_services(self):
        for case in (bench.CASES[0], bench.CASES[1]):
            config = tomllib.loads(bench.gateway_config('respan', case, 'http://127.0.0.1:12345', 12346, 2))
            provider = config['providers']['mock']
            self.assertEqual(provider['formats'], ['anthropic-messages' if case.convert else 'openai-chat'])
            expected = f'http://127.0.0.1:12345/{case.group}/{case.protocol}' + ('' if case.convert else '/v1')
            self.assertEqual(provider['base_url'], expected)
            self.assertEqual(provider['key'], 'mock-only')
            self.assertFalse(config['ui'])
            self.assertFalse(config['network']['proxy'])
            self.assertFalse(config['plugins']['routing']['listings'])
            self.assertFalse(config['plugins']['responses']['enabled'])
            self.assertEqual(config['log'], 'off')
            self.assertNotIn('respan', config['plugins'])
            self.assertEqual(bench.target('respan', case, '', 12346),
                             ('http://127.0.0.1:12346/v1/chat/completions', 'mock-model'))

    def test_target_model_and_endpoint(self):
        case = bench.CASES[1]
        url, model = bench.target('helicone', case, 'http://127.0.0.1:12345', 12346)
        self.assertEqual(model, 'anthropic/mock-model')
        self.assertTrue(url.endswith('/ai/chat/completions'))


if __name__ == '__main__':
    unittest.main()
