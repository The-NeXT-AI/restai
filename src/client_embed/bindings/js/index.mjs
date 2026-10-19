// Transport adapters are opt-in. WASM never owns HTTP, credentials or persistence.
let sequence = 0;
const defaults = { max_request_bytes: 2 * 1024 * 1024, max_response_bytes: 8 * 1024 * 1024,
  max_event_bytes: 1024 * 1024, max_chunk_bytes: 256 * 1024, max_output_batch_bytes: 4 * 1024 * 1024,
  max_stream_bytes: 128 * 1024 * 1024 };
export function clientOptions(options) {
  const id = globalThis.crypto?.randomUUID?.() ?? `client-${Date.now()}-${++sequence}`;
  return { ...options, request_id: options.request_id ?? id,
    created_at: options.created_at ?? Math.floor(Date.now() / 1000),
    limits: { ...defaults, ...options.limits } };
}
function observer(call, error, value) {
  try { const promise = call?.(value); promise?.catch?.(e => { try { error?.(e); } catch {} }); }
  catch (e) { try { error?.(e); } catch {} }
}
export function createSession(ClientSession, options, { onBilling, onObserverError } = {}) {
  options = clientOptions(options);
  const raw = new ClientSession(JSON.stringify(options));
  let last, closed = false;
  const publish = text => {
    if (last !== text) { last = text; observer(onBilling, onObserverError, JSON.parse(text)); }
  };
  const emit = () => { if (!closed) publish(raw.billing()); };
  const ensureOpen = () => { if (closed) throw new Error("client session is closed"); };
  const feed = bytes => {
    ensureOpen();
    if (!(bytes instanceof Uint8Array)) bytes = new Uint8Array(bytes);
    const output = [];
    let size = 0;
    for (let offset = 0; offset < bytes.length; offset += options.limits.max_chunk_bytes) {
      if (closed || raw.is_complete()) break;
      const chunk = raw.push_response(bytes.subarray(offset, offset + options.limits.max_chunk_bytes));
      if (chunk.length) { output.push(chunk); size += chunk.length; }
      emit();
    }
    if (output.length === 1) return output[0];
    const result = new Uint8Array(size); let offset = 0;
    for (const chunk of output) { result.set(chunk, offset); offset += chunk.length; }
    return result;
  };
  return {
    options,
    prepare(bytes) { ensureOpen(); const plan = JSON.parse(raw.prepare_request(bytes)); emit(); return plan; },
    begin(status, contentType) { ensureOpen(); return JSON.parse(raw.start_response(status, contentType)); },
    push(bytes) { return feed(bytes); },
    finish() { ensureOpen(); try { return raw.finish(); } finally { emit(); } },
    get done() { return closed || raw.is_complete(); },
    billing() { return JSON.parse(closed ? last : raw.billing()); },
    cancel() { if (!closed) { raw.cancel(); emit(); } },
    fail() { if (!closed) { raw.fail_response(); emit(); } },
    close() {
      if (closed) return;
      raw.cancel();
      const text = raw.billing();
      // Mark closed and free before observers: a callback may call close again.
      closed = true; raw.free(); publish(text);
    },
  };
}
async function readBounded(body, max, signal) {
  if (!body) return new Uint8Array();
  const reader = body.getReader(); const chunks = []; let total = 0;
  const abort = () => { void reader.cancel(signal.reason).catch(() => {}); };
  signal?.addEventListener("abort", abort, {once:true});
  try {
    if(signal?.aborted)throw signal.reason ?? new DOMException("Aborted","AbortError");
    while (true) {
      const { value, done } = await reader.read();
      if(signal?.aborted)throw signal.reason ?? new DOMException("Aborted","AbortError");
      if (done) break;
      total += value.byteLength;
      if (total > max) throw new RangeError("request byte limit exceeded");
      chunks.push(value);
    }
  } catch (error) { void reader.cancel(error).catch(() => {}); throw error; }
  finally { signal?.removeEventListener("abort",abort); reader.releaseLock(); }
  const bytes = new Uint8Array(total); let offset = 0;
  for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
  return bytes;
}
function safeResponseHeaders(upstream, head) {
  const headers = new Headers(head.headers);
  for (const name of ["retry-after", "x-request-id"]) {
    const value = upstream.headers.get(name); if (value !== null) headers.set(name, value);
  }
  return headers;
}
/**
 * resolve(Request) -> null (untouched) or { config, headers?, credentials? }.
 * Only explicitly supplied target headers are used; original Authorization and
 * cookies are NOT copied to a different provider. There is no retry or redirect.
 */
export function createFetch({ ClientSession, resolve, fetch: rawFetch = globalThis.fetch?.bind(globalThis),
  onBilling, onObserverError } = {}) {
  if (!ClientSession || !resolve || !rawFetch) throw new TypeError("ClientSession, resolve and fetch are required");
  return async function clientFetch(input, init) {
    const request = new Request(input, init);
    const route = await abortable(Promise.resolve().then(() => resolve(request)),request.signal);
    if (!route) return rawFetch(request);
    if (request.method !== "POST") throw new TypeError("mapped LLM requests must use POST");
    if (request.headers.has("content-encoding") && request.headers.get("content-encoding") !== "identity") {
      throw new TypeError("compressed requests are not supported");
    }
    const session = createSession(ClientSession, route.config, { onBilling, onObserverError });
    let reader, upstream, released = false;
    const stop = async (cancel, reason) => {
      if (released) return; released = true;
      request.signal.removeEventListener("abort", abort);
      if (cancel) session.cancel();
      session.close();
      // Releasing WASM and delivering terminal output must not wait for a host
      // stream's potentially never-settling cancel promise.
      try { const pending = reader ? reader.cancel(reason) : upstream?.body?.cancel(reason); pending?.catch?.(() => {}); } catch {}
    };
    const abort = () => { void stop(true, request.signal.reason); };
    try {
      if (request.signal.aborted) throw request.signal.reason ?? new DOMException("Aborted", "AbortError");
      const inputBytes = await readBounded(request.body, session.options.limits.max_request_bytes, request.signal);
      const plan = session.prepare(inputBytes);
      const headers = new Headers(plan.headers);
      const authorized = typeof route.headers === "function" ? await abortable(Promise.resolve().then(()=>route.headers(plan, request)),request.signal) : route.headers;
      new Headers(authorized).forEach((value, name) => headers.set(name, value));
      upstream = await rawFetch(plan.url, { method: "POST", headers, body: plan.body,
        signal: request.signal, redirect: "error", credentials: route.credentials ?? "omit", cache: "no-store" });
      const head = session.begin(upstream.status, upstream.headers.get("content-type") ?? "");
      const responseHeaders = safeResponseHeaders(upstream, head);
      reader = upstream.body?.getReader();
      request.signal.addEventListener("abort", abort, { once: true });
      if (request.signal.aborted) { await stop(true, request.signal.reason); throw request.signal.reason ?? new DOMException("Aborted", "AbortError"); }
      if (!head.stream) {
        if (reader) {
          while (true) { const { value, done } = await reader.read(); if(released)throw request.signal.reason ?? new DOMException("Aborted","AbortError"); if (done) break; session.push(value); }
        }
        const output = session.finish(); await stop(false);
        responseHeaders.set("content-length", String(output.length));
        return new Response(output, { status: head.status, headers: responseHeaders });
      }
      // pull() is the sole producer. No detached pump or whole-SSE buffering.
      const body = new ReadableStream({
        async pull(controller) {
          try {
            if (released) throw request.signal.reason ?? new DOMException("Aborted", "AbortError");
            while (true) {
              const chunk = reader ? await reader.read() : { done: true };
              if(released)throw request.signal.reason ?? new DOMException("Aborted","AbortError");
              if (chunk.done) {
                const tail = session.finish(); if (tail.length) controller.enqueue(tail);
                controller.close(); await stop(false); return;
              }
              const output = session.push(chunk.value);
              if (output.length) controller.enqueue(output);
              if (session.done) {
                const tail = session.finish(); if (tail.length) controller.enqueue(tail);
                controller.close(); await stop(false); return;
              }
              if (output.length) return;
            }
          } catch (error) { if (!released) session.fail(); controller.error(error); await stop(false, error); }
        },
        async cancel(reason) { await stop(true, reason); },
      }, { highWaterMark: 0 });
      return new Response(body, { status: head.status, headers: responseHeaders });
    } catch (error) {
      if (!released) { if (request.signal.aborted) session.cancel(); else session.fail(); }
      await stop(false, error); throw error;
    }
  };
}
/** Bounded, idempotent local snapshots. No automatic debit or durable storage. */
export class BillingLedger {
  #records = new Map();
  constructor({ maxRecords = 1024 } = {}) {
    if (!Number.isSafeInteger(maxRecords) || maxRecords < 1) throw new RangeError("invalid ledger capacity");
    this.maxRecords = maxRecords;
  }
  record(snapshot) {
    if (!snapshot || snapshot.authoritative !== false || typeof snapshot.request_id !== "string" || !snapshot.request_id || new TextEncoder().encode(snapshot.request_id).length > 128 || typeof snapshot.revision !== "string" || !/^\d{1,20}$/.test(snapshot.revision)) throw new TypeError("invalid client billing snapshot");
    const previous = this.#records.get(snapshot.request_id);
    if (previous && BigInt(snapshot.revision) <= BigInt(previous.revision)) return false;
    const terminal = state => ["completed", "failed", "cancelled"].includes(state);
    if (previous && terminal(previous.state) && snapshot.state!==previous.state) return false;
    if (previous && JSON.stringify(previous) === JSON.stringify(snapshot)) return false;
    if (!previous && this.#records.size >= this.maxRecords) throw new RangeError("billing ledger capacity reached");
    this.#records.set(snapshot.request_id, structuredClone(snapshot)); return true;
  }
  get(requestId) { const item = this.#records.get(requestId); return item ? structuredClone(item) : undefined; }
  snapshots() { return [...this.#records.values()].map(item => structuredClone(item)); }
  clear() { this.#records.clear(); }
}
export { createXMLHttpRequest } from "./xhr.mjs";

function abortable(promise,signal) {
  return new Promise((resolve,reject)=>{
    const abort=()=>{signal.removeEventListener("abort",abort);reject(signal.reason??new DOMException("Aborted","AbortError"));};
    if(signal.aborted){abort();return;}
    signal.addEventListener("abort",abort,{once:true});
    Promise.resolve(promise).then(value=>{signal.removeEventListener("abort",abort);resolve(value);},error=>{signal.removeEventListener("abort",abort);reject(error);});
  });
}
