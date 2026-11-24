#!/usr/bin/env python3
'''CLI routing/metrics/readiness/report smoke. Loopback only; no model credentials.'''
import argparse
import json
import os
from pathlib import Path
import tempfile
import threading
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
import urllib.request
import urllib.error
import smoke

def run(binary):
    calls=[]
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*args): pass
        def do_POST(self):
            v=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            assert v['model']=='provider-model'
            assert 'traceparent' in self.headers
            calls.append(v)
            body=json.dumps({'id':'mock','model':'provider-model','choices':[{'index':0,'message':{'role':'assistant','content':'hello'},'finish_reason':'stop'}],'usage':{'prompt_tokens':3,'completion_tokens':2}}).encode()
            self.send_response(200);self.send_header('Content-Type','application/json');self.send_header('Content-Length',str(len(body)));self.end_headers();self.wfile.write(body)
    upstream=ThreadingHTTPServer(('127.0.0.1',0),Handler)
    worker=threading.Thread(target=upstream.serve_forever,daemon=True);worker.start()
    try:
        with tempfile.TemporaryDirectory(prefix='restai-gateway-features-') as tmp,smoke.console_session():
            root=Path(tmp);port=smoke.port((upstream.server_address[1],));url=f'http://127.0.0.1:{port}'
            config=root/'gateway.toml';report=root/'reports.jsonl'
            config.write_text(f'''listen="127.0.0.1:{port}"
workers=2
gateway_api_key_env="RESTAI_SMOKE_KEY"
[[routes]]
path="/v1/chat/completions"
client_protocol="openai"
upstream_protocol="openai"
upstream_url="http://127.0.0.1:{upstream.server_address[1]}"
[observability]
enabled=true
trace_context=true
usage=true
metrics_path="/metrics"
metrics_key_env="RESTAI_SMOKE_METRICS_KEY"
report_file={json.dumps(str(report))}
report_flush_interval_ms=1
[[routing.deployments]]
id="local"
protocol="openai"
url="http://127.0.0.1:{upstream.server_address[1]}"
model="provider-model"
[[routing.models]]
path="/v1/chat/completions"
model="alias"
deployments=["local"]
''')
            old={k:os.environ.get(k) for k in ('RESTAI_SMOKE_KEY','RESTAI_SMOKE_METRICS_KEY')}
            os.environ.update(RESTAI_SMOKE_KEY='client-smoke-only',RESTAI_SMOKE_METRICS_KEY='metrics-smoke-only')
            child=None
            try:
                child=smoke.Child([str(binary),'--config',str(config)])
                smoke.ready(child,url)
                def get(path,key=None):
                    r=urllib.request.Request(url+path,headers={'Authorization':'Bearer '+key} if key else {})
                    try:
                        with smoke.open_url(r,3) as response:return response.status,response.read()
                    except urllib.error.HTTPError as response:return response.code,response.read()
                assert get('/readyz')[0]==200
                assert get('/metrics')[0]==401
                assert get('/metrics','client-smoke-only')[0]==401
                body=json.dumps({'model':'alias','messages':[{'role':'user','content':'hello'}],'max_tokens':8}).encode()
                r=urllib.request.Request(url+'/v1/chat/completions',data=body,headers={'Content-Type':'application/json','Authorization':'Bearer client-smoke-only'})
                with smoke.open_url(r,3) as response:assert json.loads(response.read())['choices'][0]['message']['content']=='hello'
                status,metrics=get('/metrics','metrics-smoke-only');assert status==200
                assert b'restai_requests_total' in metrics and b'deployment="local"' in metrics
                assert b'kind="input"} 3' in metrics
                assert len(calls)==1
                smoke.request_shutdown(child.process);assert child.process.wait(timeout=5)==0
                rows=[json.loads(line) for line in report.read_text().splitlines()]
                assert len(rows)==1 and rows[0]['phase']=='completed' and rows[0]['deployment']=='local'
                assert rows[0]['trace']['parent_span_id'] is None
                assert 'client-smoke-only' not in report.read_text()
                print('PASS: CLI routing, authenticated metrics, readiness, W3C propagation and bounded report flush')
            finally:
                if child:child.cleanup()
                for k,v in old.items():
                    if v is None:os.environ.pop(k,None)
                    else:os.environ[k]=v
    finally:
        upstream.shutdown();upstream.server_close();worker.join()
if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument('--gateway',type=Path,default=Path(smoke.binary('restai')));args=parser.parse_args();run(args.gateway.resolve())
