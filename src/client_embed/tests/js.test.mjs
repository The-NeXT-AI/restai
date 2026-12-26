import test from "node:test";
import assert from "node:assert/strict";
import {createRequire} from "node:module";
import {fileURLToPath,pathToFileURL} from "node:url";
import {readFile} from "node:fs/promises";
import {createFetch,createSession,createXMLHttpRequest,BillingLedger} from "../bindings/js/index.mjs";
const require=createRequire(import.meta.url);
const artifactRoot=process.env.RESTAI_WASM_ARTIFACT ? pathToFileURL(`${process.env.RESTAI_WASM_ARTIFACT}/`) : new URL("../../../target/client_embed/", import.meta.url);
const wasm=require(fileURLToPath(new URL("node/restai_client_embed.js",artifactRoot)));
const enc=new TextEncoder();
const body=(stream=false)=>JSON.stringify({model:"alias",messages:[{role:"user",content:"hi"}],max_tokens:32,stream,stream_options:{include_usage:true}});
const config=(extra={})=>({upstream_url:"https://provider.example/v1/messages",upstream_protocol:"anthropic",created_at:123,...extra});
const anthropic=()=>JSON.stringify({id:"m",model:"upstream",type:"message",role:"assistant",content:[{type:"text",text:"你好😀"}],stop_reason:"end_turn",usage:{input_tokens:3,cache_read_input_tokens:1,output_tokens:2}});
const events=()=>[
 {type:"message_start",message:{id:"m",model:"upstream",usage:{input_tokens:3,cache_read_input_tokens:1,output_tokens:0}}},
 {type:"content_block_start",index:0,content_block:{type:"text",text:""}},
 {type:"content_block_delta",index:0,delta:{type:"text_delta",text:"你好😀"}},
 {type:"content_block_stop",index:0},
 {type:"message_delta",delta:{stop_reason:"end_turn"},usage:{output_tokens:2}},
 {type:"message_stop"},
].map(v=>`event: ${v.type}\ndata: ${JSON.stringify(v)}\n\n`).join("");
function mapped(fetch,extra={}) {return createFetch({ClientSession:wasm.ClientSession,
 resolve:r=>new URL(r.url).hostname==="client.example"?{config:config(),headers:{"x-api-key":"host-owned"}}:null,fetch,...extra});}

test("real WASM converts a fetch request/JSON response; credential forwarding is explicit",async()=>{
 let request;
 const fetch=mapped(async(url,init)=>{request={url,init};return new Response(anthropic(),{headers:{"content-type":"application/json","content-length":"999","content-encoding":"gzip"}});});
 const response=await fetch("https://client.example/v1/chat/completions",{method:"POST",headers:{Authorization:"Bearer do-not-forward",Cookie:"private", "content-type":"application/json"},body:body()});
 assert.equal(request.url,"https://provider.example/v1/messages");assert.equal(request.init.headers.get("authorization"),null);
 assert.equal(request.init.headers.get("cookie"),null);assert.equal(request.init.headers.get("x-api-key"),"host-owned");
 assert.equal(request.init.redirect,"error");assert.equal(request.init.credentials,"omit");
 assert.equal(JSON.parse(request.init.body).max_tokens,32);assert.equal(response.headers.get("content-encoding"),null);
 const reply=await response.json();assert.equal(reply.choices[0].message.content,"你好😀");assert.equal(reply.model,"alias");assert.equal(reply.created,123);
});
test("JSON EOF records precise cache-aware display pricing and non-authoritative billing",async()=>{
 const bills=[];const fetch=createFetch({ClientSession:wasm.ClientSession,resolve:()=>({config:config({pricing:{currency:"USD",input_per_million:"2",output_per_million:"8",cached_input_per_million:"0.5"}})}),
 fetch:async()=>new Response(anthropic(),{headers:{"content-type":"application/json"}}),onBilling:b=>bills.push(b)});
 await (await fetch("https://client.example/api",{method:"POST",body:body()})).text();
 const bill=bills.at(-1);assert.equal(bill.state,"completed");assert.equal(bill.usage.total_tokens,"6");assert.equal(bill.usage.estimated_amount,"0.0000225");assert.equal(bill.authoritative,false);
});
test("upstream response is only pulled by the downstream consumer; SSE converts across single-byte UTF-8 chunks",async()=>{
 const wire=enc.encode(events());let position=0,pulls=0,cancelled=0;const bills=[];
 const upstream=new ReadableStream({pull(c){pulls++;if(position<wire.length)c.enqueue(wire.subarray(position,++position));else c.close();},cancel(){cancelled++;}},{highWaterMark:0});
 const fetch=mapped(async()=>new Response(upstream,{headers:{"content-type":"text/event-stream"}}),{onBilling:b=>bills.push(b)});
 const response=await fetch("https://client.example/api",{method:"POST",body:body(true)});assert.equal(pulls,0);
 const output=await response.text();assert.ok(output.includes("你好😀"));assert.ok(output.includes("[DONE]"));assert.ok(cancelled>=1);
 assert.equal(bills.at(-1).usage.total_tokens,"6");assert.equal(bills.at(-1).state,"completed");
});
test("cancelling a reader releases the WASM session and preserves partial observed usage",async()=>{
 let calls=0,cancelled=false;const bills=[];const first=events().split("\n\n")[0]+"\n\n";
 const upstream=new ReadableStream({pull(c){if(calls++===0)c.enqueue(enc.encode(first));else return new Promise(()=>{});},cancel(){cancelled=true;}},{highWaterMark:0});
 const fetch=mapped(async()=>new Response(upstream,{headers:{"content-type":"text/event-stream"}}),{onBilling:b=>bills.push(b)});
 const response=await fetch("https://client.example/api",{method:"POST",body:body(true)});const reader=response.body.getReader();await reader.read();await reader.cancel("stop");
 assert.ok(cancelled);assert.equal(bills.at(-1).state,"cancelled");assert.equal(bills.at(-1).usage.input_tokens,"4");assert.equal(bills.at(-1).usage.output_tokens,"0");
});
test("completion does not wait for a never-settling host cancel() promise",async()=>{
 const upstream=new ReadableStream({start(c){c.enqueue(enc.encode(events()));},cancel(){return new Promise(()=>{});}},{highWaterMark:0});
 const response=await mapped(async()=>new Response(upstream,{headers:{"content-type":"text/event-stream"}}))("https://client.example/api",{method:"POST",body:body(true)});
 const text=await Promise.race([response.text(),new Promise((_,reject)=>setTimeout(()=>reject(Error("blocked cancel")),1000))]);assert.ok(text.includes("[DONE]"));
});
test("truncated converted SSE is an error, never a fabricated DONE",async()=>{
 const bills=[];const fetch=mapped(async()=>new Response(events().slice(0,100),{headers:{"content-type":"text/event-stream"}}),{onBilling:b=>bills.push(b)});
 const response=await fetch("https://client.example/api",{method:"POST",body:body(true)});await assert.rejects(response.text());assert.equal(bills.at(-1).state,"failed");
});
test("error bodies are sanitized and requests are not retried",async()=>{
 let calls=0;const fetch=mapped(async()=>{calls++;return new Response("SECRET private error",{status:429,headers:{"retry-after":"3"}});});
 const response=await fetch("https://client.example/api",{method:"POST",body:body()});assert.equal(response.status,429);assert.equal(response.headers.get("retry-after"),"3");assert.ok(!(await response.text()).includes("SECRET"));assert.equal(calls,1);
});
test("observer exceptions never break a successful LLM response",async()=>{
 let errors=0;const fetch=mapped(async()=>new Response(anthropic()),{onBilling(){throw Error("storage failure");},onObserverError(){errors++;}});
 assert.equal((await (await fetch("https://client.example/api",{method:"POST",body:body()})).json()).model,"alias");assert.ok(errors>0);
});
test("nonmapped requests bypass conversion and preserve the original host request",async()=>{
 let observed;const fetch=mapped(async request=>{observed=request;return new Response("unmapped");});
 assert.equal(await (await fetch("https://other.example",{headers:{Authorization:"Bearer original"}})).text(),"unmapped");assert.equal(observed.headers.get("authorization"),"Bearer original");
});
test("unknown usage stays unknown; repeated usage and stale billing revisions do not double count",()=>{
 const s=createSession(wasm.ClientSession,config({upstream_protocol:"openai",request_id:"ledger"}));s.prepare(enc.encode(body(true)));s.begin(200,"text/event-stream");
 const wire=enc.encode('data: {"usage":{"prompt_tokens":9007199254740993,"completion_tokens":2}}\n\n');
 s.push(wire);const first=s.billing();s.push(wire);assert.deepEqual(s.billing(),first);
 const ledger=new BillingLedger({maxRecords:1});assert.equal(ledger.record(first),true);assert.equal(ledger.record(first),false);
 s.push(enc.encode("data: [DONE]\n\n"));const completed=s.billing();ledger.record(completed);assert.equal(ledger.record(first),false);
 assert.equal(ledger.get("ledger").usage.total_tokens,"9007199254740995");assert.throws(()=>ledger.record({...completed,request_id:"another"}));s.close();
});
test("browser-target WASM initialization works without a native clock or server runtime",async()=>{
 const module=await import(new URL("web/restai_client_embed.js",artifactRoot));
 await module.default({module_or_path:await readFile(new URL("web/restai_client_embed_bg.wasm",artifactRoot))});
 const s=new module.ClientSession(JSON.stringify(config()));assert.ok(JSON.parse(s.prepare_request(enc.encode(body()))).body);s.cancel();s.free();
});
function fakeXHR(chunks,contentType="application/json") {
 return class {
  readyState=0;status=200;statusText="OK";responseText="";responseURL="https://provider.example/api";headers=new Map();aborted=false;
  open(method,url){this.method=method;this.url=url;this.readyState=1;}
  setRequestHeader(name,value){this.headers.set(name,value);}
  getResponseHeader(name){return name.toLowerCase()==="content-type"?contentType:null;}
  abort(){this.aborted=true;this.onabort?.();}
  send(body){this.body=body;void(async()=>{
   this.readyState=2;this.onreadystatechange?.();
   for(const chunk of chunks){await new Promise(r=>setTimeout(r,1));if(this.aborted)return;this.responseText+=chunk;this.readyState=3;this.onreadystatechange?.();this.onprogress?.();}
   if(!this.aborted){this.readyState=4;this.onreadystatechange?.();this.onload?.();}
  })();}
 };
}
test("XHR adapter converts responseText and records billing through real WASM",async()=>{
 const bills=[];const XHR=createXMLHttpRequest({ClientSession:wasm.ClientSession,resolve:()=>({config:config()}),XMLHttpRequest:fakeXHR([anthropic()]),onBilling:b=>bills.push(b)});
 const xhr=new XHR();xhr.open("POST","https://client.example/api");
 const done=new Promise((resolve,reject)=>{xhr.onload=resolve;xhr.onerror=()=>reject(Error("XHR failed"));});xhr.send(body());await done;
 assert.equal(xhr.status,200);assert.equal(JSON.parse(xhr.responseText).choices[0].message.content,"你好😀");assert.equal(bills.at(-1).usage.total_tokens,"6");
});
test("XHR handles UTF-16 surrogate chunk boundaries and rejects synchronous mode",async()=>{
 const wire=events();const emoji=wire.indexOf("😀");const XHR=createXMLHttpRequest({ClientSession:wasm.ClientSession,resolve:()=>({config:config()}),XMLHttpRequest:fakeXHR([wire.slice(0,emoji+1),wire.slice(emoji+1)],"text/event-stream")});
 const xhr=new XHR();assert.throws(()=>xhr.open("POST","https://client.example/api",false));xhr.open("POST","https://client.example/api");
 const done=new Promise((resolve,reject)=>{xhr.onload=resolve;xhr.onerror=()=>reject(Error("XHR stream failed"));});xhr.send(body(true));await done;
 assert.ok(xhr.responseText.includes("你好😀"));assert.ok(xhr.responseText.includes("[DONE]"));assert.equal(xhr.readyState,4);
});

test("abort interrupts a pending request-body upload before any provider fetch",async()=>{
 let network=0,cancelled=false;const controller=new AbortController();
 const upload=new ReadableStream({pull(){return new Promise(()=>{});},cancel(){cancelled=true;}});
 const fetch=mapped(async()=>{network++;return new Response(anthropic());});
 const pending=fetch("https://client.example/api",{method:"POST",body:upload,duplex:"half",signal:controller.signal});
 await new Promise(r=>setTimeout(r,5));controller.abort();await assert.rejects(pending);assert.equal(network,0);assert.equal(cancelled,true);
});
test("abort interrupts pending route resolution without creating a session",async()=>{
 const controller=new AbortController();const fetch=createFetch({ClientSession:wasm.ClientSession,resolve:()=>new Promise(()=>{}),fetch:()=>{throw Error("must not call network");}});
 const pending=fetch("https://client.example/api",{method:"POST",body:body(),signal:controller.signal});controller.abort();await assert.rejects(pending);
});

test("billing observers may synchronously close a session without double-free or use-after-free",()=>{
 let session;
 session=createSession(wasm.ClientSession,config({upstream_protocol:"openai"}),{onBilling(snapshot){
  if(snapshot.usage_observed)session.close();
 }});
 session.prepare(enc.encode(body(true)));session.begin(200,"text/event-stream");
 session.push(enc.encode('data: {"usage":{"prompt_tokens":3,"completion_tokens":2}}\n\n'));
 assert.equal(session.done,true);assert.equal(session.billing().state,"cancelled");session.close();
 assert.throws(()=>session.push(new Uint8Array()),/closed/);
});
test("XHR reopened from readyState LOADING ignores callbacks from the old native request",async()=>{
 let opens=0,loads=0;const bills=[];
 const XHR=createXMLHttpRequest({ClientSession:wasm.ClientSession,resolve:()=>({config:config()}),
  XMLHttpRequest:fakeXHR([anthropic()]),onBilling:b=>bills.push(b)});
 const xhr=new XHR();xhr.open("POST","https://client.example/first");
 xhr.onreadystatechange=()=>{if(xhr.readyState===3&&opens++===0){xhr.open("POST","https://client.example/second");xhr.send(body());}};
 const done=new Promise((resolve,reject)=>{xhr.onload=()=>{loads++;resolve();};xhr.onerror=()=>reject(Error("reopened XHR failed"));});
 xhr.send(body());await done;assert.equal(loads,1);assert.equal(xhr.status,200);
 assert.equal(JSON.parse(xhr.responseText).choices[0].message.content,"你好😀");
 assert.ok(bills.some(b=>b.state==="cancelled"));assert.equal(bills.at(-1).state,"completed");
});
test("XHR cancellation from a usage observer cannot complete or leak the old request",async()=>{
 let xhr,loads=0;const bills=[];
 // First event is delivered separately so abort occurs before terminal usage.
 const YHR=createXMLHttpRequest({ClientSession:wasm.ClientSession,resolve:()=>({config:config()}),
  XMLHttpRequest:fakeXHR([events().split("\n\n")[0]+"\n\n"],"text/event-stream"),onBilling:b=>{bills.push(b);if(b.usage_observed&&b.state==="receiving")xhr.abort();}});
 xhr=new YHR();xhr.open("POST","https://client.example/api");xhr.onload=()=>loads++;
 const aborted=new Promise(resolve=>{xhr.onabort=resolve;});xhr.send(body(true));await aborted;
 assert.equal(loads,0);assert.equal(xhr.readyState,0);assert.equal(bills.at(-1).state,"cancelled");
});
test("AbortSignal interrupts a pending SSE read and records cancellation",async()=>{
 const controller=new AbortController(),bills=[];let cancelled=false;
 const upstream=new ReadableStream({pull(){return new Promise(()=>{});},cancel(){cancelled=true;}},{highWaterMark:0});
 const fetch=mapped(async()=>new Response(upstream,{headers:{"content-type":"text/event-stream"}}),{onBilling:b=>bills.push(b)});
 const response=await fetch("https://client.example/api",{method:"POST",body:body(true),signal:controller.signal});
 const output=response.text();controller.abort();await assert.rejects(output);
 assert.equal(cancelled,true);assert.equal(bills.at(-1).state,"cancelled");
});

test("real WASM Responses JSON and SSE use the shared typed adapter",async()=>{
 const fetch=createFetch({ClientSession:wasm.ClientSession,resolve:()=>({config:config({client_protocol:"openai-responses",client_path:"/v1/responses"})}),
  fetch:async(url,init)=>{const input=JSON.parse(init.body);assert.equal(input.max_tokens,32);return new Response(input.stream?events():anthropic(),{headers:{"content-type":input.stream?"text/event-stream":"application/json"}});}});
 for(const stream of [false,true]) {
  const response=await fetch("https://client.example/v1/responses",{method:"POST",body:JSON.stringify({model:"alias",input:"hi",max_output_tokens:32,stream})});
  if(stream){const output=await response.text();assert.ok(output.includes("response.completed"));assert.ok(output.includes("你好😀"));assert.ok(!output.includes("[DONE]"));}
  else {const output=await response.json();assert.equal(output.object,"response");assert.equal(output.created_at,123);assert.equal(output.output[0].content[0].text,"你好😀");}
 }
});

test("real WASM supports Interactions as an upstream without GenerateContent URL rewriting",async()=>{
 let seen;
 const fetch=createFetch({ClientSession:wasm.ClientSession,
  resolve:()=>({config:config({upstream_protocol:"gemini-interactions",upstream_url:"https://provider.example/v1beta/interactions",upstream_model:"fixed"}),headers:{"x-goog-api-key":"host-owned"}}),
  fetch:async(url,init)=>{seen={url,init};return new Response(JSON.stringify({id:"int_1",model:"fixed",status:"completed",steps:[{type:"model_output",content:[{type:"text",text:"你好😀"}]}],usage:{total_input_tokens:3,total_output_tokens:2,total_tokens:5}}),{headers:{"content-type":"application/json"}});}});
 const reply=await(await fetch("https://client.example/api",{method:"POST",body:body()})).json();
 assert.equal(seen.url,"https://provider.example/v1beta/interactions");
 const input=JSON.parse(seen.init.body);assert.equal(input.model,"fixed");assert.equal(input.store,false);
 assert.equal(input.generation_config.max_output_tokens,32);assert.equal(input.input[0].type,"user_input");
 assert.equal(reply.choices[0].message.content,"你好😀");assert.equal(reply.usage.total_tokens,5);
});
test("real WASM converts Interactions step SSE and recognizes partial final resources",async()=>{
 const wire=[
  {event_type:"interaction.created",interaction:{id:"int_1",model:"fixed",status:"in_progress"}},
  {event_type:"step.start",index:0,step:{type:"model_output"}},
  {event_type:"step.delta",index:0,delta:{type:"text",text:"你好😀"}},
  {event_type:"step.stop",index:0},
  {event_type:"interaction.completed",interaction:{id:"int_1",status:"completed",usage:{total_input_tokens:3,total_output_tokens:2,total_tokens:5}}},
 ].map(v=>`event: ${v.event_type}\ndata: ${JSON.stringify(v)}\n\n`).join("");
 const bytes=enc.encode(wire);let pos=0;
 const fetch=createFetch({ClientSession:wasm.ClientSession,resolve:()=>({config:config({upstream_protocol:"gemini-interactions",upstream_url:"https://provider.example/v1beta/interactions"})}),
  fetch:async()=>new Response(new ReadableStream({pull(c){if(pos<bytes.length)c.enqueue(bytes.subarray(pos,++pos));else c.close();}},{highWaterMark:0}),{headers:{"content-type":"text/event-stream"}})});
 const text=await(await fetch("https://client.example/api",{method:"POST",body:body(true)})).text();
 assert.ok(text.includes("你好😀"));assert.ok(text.includes("[DONE]"));
});

test("real WASM carries Chat token probabilities and cache options through Responses", async () => {
 const tokens = [{token:"A",bytes:[65],logprob:-0.5,top_logprobs:[{token:"B",bytes:[66],logprob:-2}]}];
 const fetch = createFetch({
  ClientSession:wasm.ClientSession,
  resolve:()=>({config:config({upstream_protocol:"openai-responses",upstream_url:"https://provider.example/v1/responses"})}),
  fetch:async (_url, init) => {
   const wire = JSON.parse(init.body);
   assert.deepEqual(wire.include, ["message.output_text.logprobs"]);
   assert.equal(wire.top_logprobs, 1);
   assert.equal(wire.service_tier, "flex");
   assert.deepEqual(wire.prompt_cache_options, {mode:"implicit",ttl:"30m"});
   const response = {object:"response",id:"resp_1",model:"up",status:"completed",
    output:[{type:"message",role:"assistant",content:[{type:"output_text",text:"A",annotations:[],logprobs:tokens}]}],
    usage:{input_tokens:2,output_tokens:1,total_tokens:3}};
   return Response.json(response);
  },
 });
 const input = {model:"alias",messages:[{role:"user",content:"hi"}],service_tier:"flex",
  prompt_cache_options:{mode:"implicit",ttl:"30m"},logprobs:true,top_logprobs:1,store:false};
 const out = await (await fetch("https://client.example/api",{method:"POST",body:JSON.stringify(input)})).json();
 assert.equal(out.choices[0].message.content, "A");
 assert.deepEqual(out.choices[0].logprobs.content, tokens);
});
