// Actual WASM ABI, independent wire fixtures and independent JS output readers.
import test from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";
import { readFileSync } from "node:fs";
const require = createRequire(import.meta.url);
const artifact = process.env.RESTAI_WASM_ARTIFACT ? pathToFileURL(`${process.env.RESTAI_WASM_ARTIFACT}/`) : new URL("../../../target/client_embed/", import.meta.url);
const wasm = require(fileURLToPath(new URL("node/restai_client_embed.js", artifact)));
const names = ["openai", "openai-responses", "anthropic", "gemini", "gemini-interactions"];
const fixtures = Object.fromEntries(names.map(name => [name, JSON.parse(readFileSync(new URL(`../../kernel/tests/fixtures/protocols/${name}.json`, import.meta.url), "utf8"))]));
const enc = new TextEncoder();
const text = new TextDecoder();
function endpoint(name) {
  return {openai:"/v1/chat/completions", "openai-responses":"/v1/responses", anthropic:"/v1/messages", gemini:"/v1beta/models/fixture-model:generateContent", "gemini-interactions":"/v1beta/interactions"}[name];
}
function jsonContent(name, value) {
  switch (name) {
    case "openai": return {text:value.choices[0].message.content, calls:value.choices[0].message.tool_calls.map(c => ({id:c.id, name:c.function.name, arguments:JSON.parse(c.function.arguments)}))};
    case "anthropic": return {text:value.content.filter(c=>c.type==="text").map(c=>c.text).join(""), calls:value.content.filter(c=>c.type==="tool_use").map(c=>({id:c.id,name:c.name,arguments:c.input}))};
    case "gemini": return {text:value.candidates[0].content.parts.filter(p=>p.text).map(p=>p.text).join(""),calls:value.candidates[0].content.parts.filter(p=>p.functionCall).map(p=>({id:p.functionCall.id,name:p.functionCall.name,arguments:p.functionCall.args}))};
    case "openai-responses": return {text:value.output.filter(c=>c.type==="message").flatMap(c=>c.content).map(c=>c.text).join(""),calls:value.output.filter(c=>c.type==="function_call").map(c=>({id:c.call_id,name:c.name,arguments:JSON.parse(c.arguments)}))};
    default: return {text:value.steps.filter(c=>c.type==="model_output").flatMap(c=>c.content).map(c=>c.text).join(""),calls:value.steps.filter(c=>c.type==="function_call").map(c=>({id:c.id,name:c.name,arguments:c.arguments}))};
  }
}
function streamContent(name, wire) {
  const calls = new Map(); let output = "", terminal = 0;
  const add = (i,id,n,args="") => { assert.ok(!calls.has(i),"duplicate tool start");calls.set(i,{id,name:n,args}); };
  const args = (i,value) => { assert.ok(calls.has(i),"arguments before start");calls.get(i).args += value; };
  for (const frame of wire.replaceAll("\r\n","\n").split("\n\n")) {
    const data=frame.split("\n").filter(l=>l.startsWith("data: ")).map(l=>l.slice(6)).join("\n");
    if (!data) continue;
    if (data==="[DONE]") { terminal++;continue; }
    const v=JSON.parse(data);assert.notEqual(v.type,"error");assert.notEqual(v.event_type,"error");
    switch (name) {
      case "openai":
        for (const c of v.choices) {const d=c.delta;output += d.content ?? "";for(const c of d.tool_calls ?? []) {if(c.id)add(c.index,c.id,c.function.name);args(c.index,c.function.arguments ?? "");}}
        break;
      case "anthropic":
        if(v.type==="content_block_start"){if(v.content_block.type==="text")output+=v.content_block.text;else add(v.index,v.content_block.id,v.content_block.name);}
        if(v.type==="content_block_delta"){if(v.delta.type==="text_delta")output+=v.delta.text;else args(v.index,v.delta.partial_json);}
        if(v.type==="message_stop")terminal++;
        break;
      case "gemini":
        for(const c of v.candidates ?? []){for(const p of c.content?.parts ?? []){output+=p.text ?? "";if(p.functionCall){const f=p.functionCall;add(calls.size,f.id,f.name,JSON.stringify(f.args));}}if(c.finishReason)terminal++;}
        break;
      case "openai-responses":
        if(v.type==="response.output_text.delta")output+=v.delta;
        if(v.type==="response.output_item.added"&&v.item.type==="function_call")add(v.output_index,v.item.call_id,v.item.name);
        if(v.type==="response.function_call_arguments.delta")args(v.output_index,v.delta);
        if(v.type==="response.completed")terminal++;
        break;
      default:
        if(v.event_type==="step.start"&&v.step.type==="function_call")add(v.index,v.step.id,v.step.name);
        if(v.event_type==="step.delta"){if(v.delta.type==="text")output+=v.delta.text;else args(v.index,v.delta.arguments);}
        if(v.event_type==="interaction.completed")terminal++;
    }
  }
  assert.equal(terminal,1,"exactly one successful terminal is required");
  return {text:output,calls:[...calls.values()].map(c=>({id:c.id,name:c.name,arguments:JSON.parse(c.args||"{}")}))};
}
for (const client of names) for (const upstream of names) {
  test(`official fixture WASM ${client} <-> ${upstream}, JSON and one-byte SSE`, () => {
    for (const streaming of [false,true]) {
      const f=fixtures[client], source=fixtures[upstream];
      const session=new wasm.ClientSession(JSON.stringify({client_protocol:client,upstream_protocol:upstream,client_path:streaming?f.path:f.path.replace(":streamGenerateContent",":generateContent"),upstream_url:`https://fixture.invalid${endpoint(upstream)}`,...(upstream!=="gemini"?{upstream_model:"fixture-model"}:{}),created_at:123}));
      try {
        const input={...f.request,stream:streaming};const plan=JSON.parse(session.prepare_request(enc.encode(JSON.stringify(input))));
        assert.equal(plan.headers.authorization,undefined);assert.equal(plan.headers.cookie,undefined);
        session.start_response(200,streaming?"text/event-stream":"application/json");
        const inputWire=streaming?source.tool_events.map(e=>`${e.event?`event: ${e.event}\n`:""}data: ${typeof e.data==="string"?e.data:JSON.stringify(e.data)}\n\n`).join(""):JSON.stringify(source.tool_response);
        const chunks=[];for(const byte of enc.encode(inputWire)){const out=session.push_response(Uint8Array.of(byte));if(out.length)chunks.push(out);}
        chunks.push(session.finish());const data=Buffer.concat(chunks);const bill=JSON.parse(session.billing());
        assert.equal(bill.state,"completed");assert.equal(bill.usage.input_tokens,"11");assert.equal(bill.usage.output_tokens,"7");
        const actual=streaming?streamContent(client,text.decode(data)):jsonContent(client,JSON.parse(text.decode(data)));
        actual.calls.sort((a,b)=>a.id.localeCompare(b.id));const expected=structuredClone(f.expected.calls).sort((a,b)=>a.id.localeCompare(b.id));
        assert.equal(actual.text,f.expected.text);assert.deepEqual(actual.calls,expected);
      } finally {session.free();}
    }
  });
}
