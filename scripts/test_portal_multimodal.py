#!/usr/bin/env python3
"""Real CLI + local Portal/HTTP/WS mocks. No DB, paid calls or third-party client."""
import argparse
import base64
import hashlib
import http.client
import io
import wave
import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

SERVICE = 's' * 40
KEY = 'rk_7.' + 'k' * 40
ID = 'e6d57c2a-7b05-4f02-9150-001122334455'
PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jZ7kAAAAASUVORK5CYII='


class Frames:
    def __init__(self, sock, reader=None, pending=b''):
        self.sock, self.reader, self.pending = sock, reader, pending

    def exact(self, size):
        while len(self.pending) < size:
            value = self.reader.read(size - len(self.pending)) if self.reader else self.sock.recv(size - len(self.pending))
            if not value:
                raise EOFError('WS EOF')
            self.pending += value
        result, self.pending = self.pending[:size], self.pending[size:]
        return result

    def receive(self):
        first, second = self.exact(2)
        size = second & 127
        if size == 126:
            size = struct.unpack('!H', self.exact(2))[0]
        elif size == 127:
            size = struct.unpack('!Q', self.exact(8))[0]
        assert size <= 1024 * 1024
        mask = self.exact(4) if second & 128 else None
        body = self.exact(size)
        if mask:
            body = bytes(value ^ mask[index % 4] for index, value in enumerate(body))
        return first & 15, body

    def send(self, body, opcode=1, masked=False):
        if isinstance(body, dict):
            body = json.dumps(body).encode()
        if isinstance(body, str):
            body = body.encode()
        flag = 128 if masked else 0
        head = bytes([128 | opcode, flag | len(body)]) if len(body) < 126 else bytes([128 | opcode, flag | 126]) + struct.pack('!H', len(body))
        if masked:
            mask = b'abcd'
            head += mask
            body = bytes(value ^ mask[index % 4] for index, value in enumerate(body))
        self.sock.sendall(head + body)

    def json(self):
        opcode, body = self.receive()
        assert opcode == 1, (opcode, body)
        return json.loads(body)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--gateway', type=Path, required=True)
    binary = parser.parse_args().gateway.resolve()
    lock = threading.Lock()
    state = {'records': [], 'hits': [], 'errors': [], 'funding': 0}
    protocols = {
        'image': ('openai-images', '/images', 'image', 'per_image', '0.25'),
        'tts': ('openai-speech', '/speech', 'tts', 'per_character', '0.1'),
        'audio': ('openai-speech', '/speech-audio', 'audio', 'per_second', '0.15'),
        'asr': ('openai-transcriptions', '/asr', 'asr', 'per_minute', '0.2'),
        'video': ('openai-videos', '/videos', None, None, None),
        'paid-video': ('openai-videos', '/paid-videos', 'video', 'per_second', '0.3'),
        'responses': ('openai-responses-ws', '/responses', 'text', 'token_per_million', None),
        'realtime': ('openai-realtime', '/realtime', 'text', 'token_per_million', None),
        'live': ('gemini-live', '/live', 'text', 'token_per_million', None),
        'native-asr': ('dashscope-asr-ws', '/native-asr', 'asr', 'per_minute', '0.2'),
        'native-tts': ('dashscope-tts-ws', '/native-tts', 'tts', 'per_character', '0.1'),
        'bridge-tts': ('dashscope-tts-ws', '/bridge-tts', 'tts', 'per_character', '0.1'),
        'bridge-gemini': ('dashscope-tts-ws', '/bridge-gemini', 'tts', 'per_character', '0.1'),
        'bridge-asr': ('dashscope-asr-ws', '/bridge-asr', 'asr', 'per_minute', '0.2'),
        'abrupt': ('openai-responses-ws', '/abrupt', 'text', 'token_per_million', None),
    }
    bridge_clients = {'bridge-tts': 'openai-speech', 'bridge-gemini': 'gemini-speech',
                      'bridge-asr': 'openai-transcriptions'}
    models = []
    for code, (_, _, kind, unit, per_unit) in protocols.items():
        model = {'model': code + '/actual', 'byok': code == 'video'}
        if kind:
            model.update(price_version='1', kind=kind, unit=unit,
                         max_input_tokens=100 if not per_unit else None,
                         max_output_tokens=100 if not per_unit else None,
                         pricing={'currency': 'USD', 'input_per_million': None if per_unit else '1',
                                  'output_per_million': None if per_unit else '2',
                                  'cached_input_per_million': None if per_unit else '0.5'})
            if per_unit:
                model.update(media_tiers=[{'key': 'default', 'per_unit': per_unit}], max_units=100, minimum_units=1)
        models.append(model)

    class Handler(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, *_):
            pass

        def respond(self, value, status=200, content_type='application/json'):
            body = value if isinstance(value, bytes) else json.dumps(value).encode()
            self.send_response(status)
            self.send_header('Content-Type', content_type)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            self.wfile.flush()

        def do_GET(self):
            try:
                if self.headers.get('Upgrade', '').lower() == 'websocket':
                    return self.websocket()
                assert self.headers.get('Authorization') == 'Bearer ' + SERVICE
                if self.path.split('?')[0].endswith('/catalog'):
                    return self.respond(state['catalog'])
                self.respond({'cursor': '1', 'events': []})
            except Exception as error:
                with lock:
                    state['errors'].append(repr(error))
                self.close_connection = True

        def do_POST(self):
            try:
                body = self.rfile.read(int(self.headers['Content-Length']))
                if self.path.startswith('/api/billing/gateway/'):
                    assert self.headers.get('Authorization') == 'Bearer ' + SERVICE
                    value = json.loads(body)
                    if self.path.endswith('/resolve'):
                        if value['key'] != KEY:
                            return self.respond({'error': 'invalid key'}, 401)
                        return self.respond({'key_id': '7', 'tenant_id': '1', 'account_id': 'account',
                                             'currency': 'USD', 'version': 1, 'routes': [],
                                             'models': models, 'valid_for_ms': 5000})
                    if self.path.endswith('/grants'):
                        with lock:
                            state['funding'] += 1
                        return self.respond({'grant_id': '00000000-0000-4000-8000-000000000001',
                                             'account_id': 'account', 'key_id': '7',
                                             'money_peta': '100000000000000000', 'tokens': '1000000',
                                             'expires_at_ms': int(time.time() * 1000) + 60000,
                                             'models': [m for m in models if not m['byok']]})
                    if self.path.endswith('/settle'):
                        for record in value['records']:
                            if record.get('units') is not None:
                                assert int(record['units']) <= int(record['reserved_tokens'])
                                assert record['input_tokens'] is None and record['output_tokens'] is None
                        with lock:
                            state['records'].extend(value['records'])
                        return self.respond({'accepted': len(value['records']), 'duplicates': 0})
                    return self.respond({'accepted': True})
                expected = 'caller-key' if self.path == '/videos' else 'vendor-key'
                assert self.headers.get('Authorization') == 'Bearer ' + expected
                assert self.headers.get('Cookie') is None
                with lock:
                    state['hits'].append(self.path)
                if self.path == '/asr':
                    assert b'\r\nactual\r\n' in body and b'asr/actual' not in body
                    return self.respond({'text': 'recognized', 'duration': 61})
                value = json.loads(body)
                assert value['model'] == 'actual', value
                if self.path == '/images':
                    return self.respond({'data': [{'b64_json': PNG}, {'b64_json': PNG}]})
                if self.path in ('/speech','/speech-audio'):
                    assert value['input'] == 'hello'
                    return self.respond(b'\x00\x00' * 240, content_type='audio/pcm')
                if self.path in ('/videos','/paid-videos'):
                    return self.respond({'id': 'video_1', 'status': 'queued', 'model': 'actual'})
                raise AssertionError(self.path)
            except Exception as error:
                with lock:
                    state['errors'].append(repr(error))
                self.close_connection = True

        def websocket(self):
            code = urlsplit(self.path).path.strip('/')
            if code == 'live':
                assert self.headers.get('x-goog-api-key') == 'vendor-key'
            else:
                assert self.headers.get('Authorization') == 'Bearer vendor-key'
            assert self.headers.get('Cookie') is None
            if code == 'realtime':
                assert parse_qs(urlsplit(self.path).query) == {'model': ['actual']}
            with lock:
                state['hits'].append('/' + code)
            accept = base64.b64encode(hashlib.sha1((self.headers['Sec-WebSocket-Key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest()).decode()
            self.send_response(101)
            self.send_header('Upgrade', 'websocket')
            self.send_header('Connection', 'Upgrade')
            self.send_header('Sec-WebSocket-Accept', accept)
            self.end_headers()
            self.wfile.flush()
            frames = Frames(self.connection, self.rfile)
            if code.startswith(('native-', 'bridge-')):
                start = frames.json()
                assert start['payload']['model'] == 'actual'
                task_id = start['header']['task_id']
                asr = code.endswith('asr')
                frames.send({'header': {'event': 'task-started', 'task_id': task_id}, 'payload': {}})
                while True:
                    opcode, data = frames.receive()
                    if opcode == 2:
                        continue
                    value = json.loads(data)
                    if value['header']['action'] == 'continue-task':
                        assert value['payload']['input']['text'] == 'hello'
                    if value['header']['action'] == 'finish-task':
                        break
                if not asr:
                    frames.send(b'\x00\x00' * 240, opcode=2)
                elif code == 'bridge-asr':
                    frames.send({'header': {'event': 'result-generated', 'task_id': task_id},
                                 'payload': {'output': {'sentence': {'begin_time': 0,
                                     'text': '', 'sentence_end': False}},
                                     'usage': {'duration': 0}}})
                    frames.send({'header': {'event': 'result-generated', 'task_id': task_id},
                                 'payload': {'output': {'sentence': {'heartbeat': True}},
                                     'usage': {'duration': 1}}})
                    frames.send({'header': {'event': 'result-generated', 'task_id': task_id},
                                 'payload': {'output': {'sentence': {'begin_time': 0,
                                     'text': 'recognized', 'sentence_end': True}},
                                     'usage': {'duration': 2}}})
                frames.send({'header': {'event': 'task-finished', 'task_id': task_id},
                             'payload': {'usage': {'duration': 2 if code == 'bridge-asr' else 1}
                                         if asr else {'characters': 5}}})
            elif code == 'live':
                setup = frames.json()
                assert setup['setup']['model'] == 'models/actual'
                frames.send({'setupComplete': {}})
                frames.json()
                frames.send({'serverContent': {'turnComplete': True}, 'usageMetadata': {
                    'promptTokenCount': 3, 'responseTokenCount': 2, 'totalTokenCount': 5,
                    'promptTokensDetails': [{'modality': 'AUDIO', 'tokenCount': 3}],
                    'responseTokensDetails': [{'modality': 'AUDIO', 'tokenCount': 2}]}})
            else:
                if code == 'realtime':
                    initial = frames.json()
                    assert initial['type'] == 'session.update'
                    frames.send({'type': 'session.updated', 'session': initial['session']})
                value = frames.json()
                assert value['type'] == 'response.create'
                if code == 'abrupt':
                    self.close_connection = True
                    return
                if code == 'responses':
                    assert value['model'] == 'actual'
                    usage = {'input_tokens': 3, 'output_tokens': 2, 'total_tokens': 5,
                             'input_tokens_details': {'cached_tokens': 1}}
                    event = 'response.completed'
                else:
                    usage = {'input_tokens': 3, 'output_tokens': 2, 'total_tokens': 5,
                             'input_token_details': {'text_tokens': 1, 'audio_tokens': 2, 'cached_tokens': 0,
                                                     'cached_tokens_details': {'text_tokens': 0, 'audio_tokens': 0}},
                             'output_token_details': {'text_tokens': 1, 'audio_tokens': 1}}
                    event = 'response.done'
                frames.send({'type': event, 'response': {'id': 'response_1', 'status': 'completed', 'usage': usage}})
            frames.send(struct.pack('!H', 1000), opcode=8)
            self.close_connection = True

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    provider_origin = f'127.0.0.1:{server.server_port}'
    state['catalog'] = {'version': 'multimodal-0001', 'providers': [], 'models': []}
    for code, (protocol, path, _, _, _) in protocols.items():
        ws = protocol in ('openai-responses-ws', 'openai-realtime', 'gemini-live', 'dashscope-asr-ws', 'dashscope-tts-ws')
        state['catalog']['providers'].append({'code': code, 'protocol': protocol,
            'base_url': f'{"ws" if ws else "http"}://{provider_origin}{path}',
            'api_key': None if code == 'video' else 'vendor-key', 'byok': code == 'video'})
        state['catalog']['models'].append({'id': code + '/actual', 'provider': code, 'upstream_model': 'actual', 'client_protocols': [bridge_clients.get(code, protocol)]})
    with socket.socket() as reserve:
        reserve.bind(('127.0.0.1', 0))
        port = reserve.getsockname()[1]
    with tempfile.TemporaryDirectory(prefix='restai-portal-media-') as directory:
        directory = Path(directory)
        config = f'''listen = "127.0.0.1:{port}"
workers = 1
[observability]
enabled = true
usage = true
[portal]
url = "http://{provider_origin}"
service_token_env = "PORTAL_TEST_TOKEN"
node_id = "multimodal-test"
journal = "{directory / 'portal.jsonl'}"
durable_request = true
catalog_poll_secs = 1
[byok]
header = "x-restai-upstream-key"
'''
        for code, (protocol, _, _, _, _) in protocols.items():
            protocol = bridge_clients.get(code, protocol)
            config += f'\n[[routes]]\npath = "/{code}"\nclient_protocol = "{protocol}"\nportal_models = true\n'
        (directory / 'config.toml').write_text(config)
        log = (directory / 'gateway.log').open('w+')
        gateway = subprocess.Popen([str(binary), '--config', str(directory / 'config.toml')], env={**os.environ, 'PORTAL_TEST_TOKEN': SERVICE}, stdout=log, stderr=log)

        def request(path, body, content_type='application/json', key=KEY, byok=False):
            connection = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
            headers = {'Authorization': 'Bearer ' + key, 'Content-Type': content_type}
            if byok:
                headers['X-Restai-Upstream-Key'] = 'caller-key'
            if isinstance(body, dict):
                body = json.dumps(body).encode()
            connection.request('POST', path, body=body, headers=headers)
            response = connection.getresponse()
            output = response.read()
            status = response.status
            connection.close()
            return status, output

        def websocket(code):
            sock = socket.create_connection(('127.0.0.1', port), timeout=5)
            sock.settimeout(5)
            key = base64.b64encode(b'0123456789abcdef').decode()
            sock.sendall(f'GET /{code}?model={code}%2Factual HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {KEY}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n'.encode())
            buffer = b''
            while b'\r\n\r\n' not in buffer:
                chunk = sock.recv(4096)
                assert chunk, buffer
                buffer += chunk
            head, pending = buffer.split(b'\r\n\r\n', 1)
            assert b' 101 ' in head, head
            return Frames(sock, pending=pending)

        def records(count):
            until = time.monotonic() + 5
            while time.monotonic() < until:
                with lock:
                    if len(state['records']) >= count:
                        return {record['model']: record for record in state['records']}
                time.sleep(.02)
            raise AssertionError(state)

        try:
            until = time.monotonic() + 8
            while time.monotonic() < until:
                if gateway.poll() is not None:
                    raise AssertionError('gateway exited')
                try:
                    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=.2)
                    connection.request('GET', '/readyz')
                    response = connection.getresponse()
                    response.read()
                    connection.close()
                    if response.status == 200:
                        break
                except OSError:
                    time.sleep(.05)
            else:
                raise AssertionError('startup timed out')
            assert request('/image', {'model': 'image/actual', 'prompt': 'test', 'n': 2})[0] == 200
            assert request('/audio',{'model':'audio/actual','input':'hello','voice':'voice','response_format':'pcm'})[0]==200
            assert request('/tts', {'model': 'tts/actual', 'input': 'hello', 'voice': 'voice', 'response_format': 'pcm'})[0] == 200
            status, output = request('/bridge-tts', {'model': 'bridge-tts/actual',
                'input': 'hello', 'voice': 'voice', 'response_format': 'wav'})
            assert status == 200 and output[:4] == b'RIFF', (status, output)
            status, output = request('/bridge-gemini', {'model': 'bridge-gemini/actual',
                'contents': [{'role': 'user', 'parts': [{'text': 'hello'}]}],
                'generationConfig': {'responseModalities': ['AUDIO'], 'speechConfig': {
                    'voiceConfig': {'prebuiltVoiceConfig': {'voiceName': 'voice'}}}}})
            assert status == 200, (status, output)
            audio = json.loads(output)['candidates'][0]['content']['parts'][0]['inlineData']
            assert audio['mimeType'] == 'audio/pcm;rate=24000'
            assert base64.b64decode(audio['data']) == b'\x00\x00' * 240
            wav=io.BytesIO()
            with wave.open(wav,'wb') as audio:
                audio.setnchannels(1);audio.setsampwidth(2);audio.setframerate(16000);audio.writeframes(b'\x00'*(16000*2*61))
            multipart = b'--test\r\nContent-Disposition: form-data; name="model"\r\n\r\nasr/actual\r\n--test\r\nContent-Disposition: form-data; name="file"; filename="audio.wav"\r\nContent-Type: audio/wav\r\n\r\n' + wav.getvalue() + b'\r\n--test--\r\n'
            assert request('/asr', multipart, 'multipart/form-data; boundary=test')[0] == 200
            short_wav = io.BytesIO()
            with wave.open(short_wav, 'wb') as audio:
                audio.setnchannels(1); audio.setsampwidth(2); audio.setframerate(16000)
                audio.writeframes(b'\x00' * 80000)  # 2.5s input, integer supplier duration=2
            upload = b'--test\r\nContent-Disposition: form-data; name="model"\r\n\r\nbridge-asr/actual\r\n--test\r\nContent-Disposition: form-data; name="file"; filename="audio.wav"\r\n\r\n' + short_wav.getvalue() + b'\r\n--test--\r\n'
            status, output = request('/bridge-asr', upload, 'multipart/form-data; boundary=test')
            assert status == 200 and json.loads(output) == {'text': 'recognized'}, (status, output)
            assert request('/video', {'model': 'video/actual', 'prompt': 'test', 'seconds': '4'}, byok=True)[0] == 200
            assert request('/paid-video', {'model':'paid-video/actual','prompt':'test','seconds':'4','size':'720x1280'})[0]==200
            for code in ['responses', 'realtime', 'live', 'abrupt', 'native-asr', 'native-tts']:
                wire = websocket(code)
                if code == 'live':
                    wire.send({'setup': {'model': code + '/actual'}}, masked=True)
                    assert 'setupComplete' in wire.json()
                    wire.send({'clientContent': {'turns': [{'role': 'user', 'parts': [{'text': 'hello'}]}], 'turnComplete': True}}, masked=True)
                elif code.startswith('native-'):
                    asr = code == 'native-asr'
                    wire.send({'header': {'action': 'run-task', 'task_id': ID, 'streaming': 'duplex'}, 'payload': {
                        'task_group': 'audio', 'task': 'asr' if asr else 'tts', 'function': 'recognition' if asr else 'SpeechSynthesizer',
                        'parameters': {'format': 'pcm', 'sample_rate': 16000 if asr else 24000, 'voice': 'voice'}, 'input': {}}}, masked=True)
                    assert wire.json()['header']['event'] == 'task-started'
                    if asr:
                        wire.send(b'\x00' * 320, opcode=2, masked=True)
                    else:
                        wire.send({'header': {'action': 'continue-task', 'task_id': ID, 'streaming': 'duplex'}, 'payload': {'input': {'text': 'hello'}}}, masked=True)
                    wire.send({'header': {'action': 'finish-task', 'task_id': ID, 'streaming': 'duplex'}, 'payload': {'input': {}}}, masked=True)
                else:
                    wire.send({'type': 'response.create', 'model': code + '/actual', 'input': 'hello'} if code != 'realtime' else {'type': 'response.create', 'response': {}}, masked=True)
                try:
                    while True:
                        opcode, body = wire.receive()
                        if opcode == 8:
                            wire.send(body, opcode=8, masked=True)
                            break
                except (EOFError, ConnectionResetError, BrokenPipeError):
                    pass
                finally:
                    wire.sock.close()
            result = records(14)
            expected = {'audio/actual':'150000000000000','image/actual': '500000000000000', 'tts/actual': '500000000000000',
                        'asr/actual': '400000000000000', 'responses/actual': '6500000000',
                        'realtime/actual': '7000000000', 'live/actual': '7000000000',
                        'native-asr/actual': '200000000000000', 'native-tts/actual': '500000000000000',
                        'bridge-tts/actual': '500000000000000', 'bridge-gemini/actual': '500000000000000',
                        'bridge-asr/actual': '200000000000000'}
            for model, cost in expected.items():
                assert result[model]['outcome'] == 'FINAL', (model, result[model])
                assert result[model]['charge_peta'] == cost, (model, result[model])
            assert result['abrupt/actual']['outcome'] == 'UNKNOWN'
            assert result['abrupt/actual']['charge_peta'] is None
            assert result['abrupt/actual']['input_tokens'] is None
            assert result['paid-video/actual']['outcome']=='UNKNOWN'
            assert result['paid-video/actual']['charge_peta'] is None
            assert int(result['paid-video/actual']['reserved_peta'])>0
            assert 'video/actual' not in result, 'BYOK must never spend platform funds'
            before = len(state['hits'])
            assert request('/image', {'model': 'image/actual', 'prompt': 'test'}, key='invalid')[0] == 401
            assert request('/image', {'model': 'not-authorized', 'prompt': 'test'})[0] in (403, 404)
            assert len(state['hits']) == before
            assert not state['errors'], state['errors']
            print(json.dumps({'checks': 17, 'final_records': len(expected), 'unknown_records': 2,
                              'byok_platform_records': 0, 'supplier_requests': len(state['hits'])}))
        except Exception:
            log.flush()
            log.seek(0)
            print(log.read()[-18000:])
            print(json.dumps(state, default=str)[-12000:])
            raise
        finally:
            gateway.send_signal(signal.SIGTERM)
            try:
                gateway.wait(timeout=8)
            except subprocess.TimeoutExpired:
                gateway.kill()
                gateway.wait()
            server.shutdown()
            log.close()


if __name__ == '__main__':
    main()
