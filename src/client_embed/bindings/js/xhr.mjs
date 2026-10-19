import { createSession } from "./index.mjs";
const encoder = new TextEncoder();
/** Explicit asynchronous text/JSON XHR facade. Not a native XHR subclass or a
 * global patch. Native XHR follows redirects; use fetch for strict redirect
 * rejection and byte-exact, backpressured streaming. */
export function createXMLHttpRequest({ ClientSession, resolve, XMLHttpRequest: NativeXHR = globalThis.XMLHttpRequest,
  onBilling, onObserverError, maxResponseTextBytes = 8 * 1024 * 1024 } = {}) {
  if (!NativeXHR || !ClientSession || !resolve) throw new TypeError("ClientSession, resolve and XMLHttpRequest are required");
  if (!Number.isSafeInteger(maxResponseTextBytes) || maxResponseTextBytes < 1) throw new RangeError("invalid XHR text limit");
  class ClientXHR extends EventTarget {
    static UNSENT = 0; static OPENED = 1; static HEADERS_RECEIVED = 2; static LOADING = 3; static DONE = 4;
    #xhr; #session; #sent = false; #method; #url; #headers = new Headers(); #seen = 0;
    #epoch = 0; #abort = new AbortController(); #head; #text = ""; #textBytes = 0; #responseType = "";
    #decoder = new TextDecoder("utf-8", { fatal: true }); #ended = false;
    readyState = 0; status = 0; statusText = ""; responseURL = ""; timeout = 0; withCredentials = false;

    #active(epoch) { return epoch === this.#epoch && !this.#ended; }
    #event(type, source, epoch = this.#epoch) {
      const event = typeof ProgressEvent === "function" && ["progress", "load", "loadend"].includes(type)
        ? new ProgressEvent(type, { lengthComputable: false, loaded: this.#textBytes, total: 0 }) : new Event(type);
      this.dispatchEvent(event);
      if (epoch !== this.#epoch) return false;
      try { this[`on${type}`]?.call(this, event); }
      catch (error) { try { onObserverError?.(error); } catch {} }
      return epoch === this.#epoch;
    }
    #state(state, epoch = this.#epoch) {
      this.readyState = state;
      return this.#event("readystatechange", undefined, epoch);
    }
    #append(bytes) {
      this.#textBytes += bytes.length;
      if (this.#textBytes > maxResponseTextBytes) throw new RangeError("XHR response text limit exceeded");
      this.#text += this.#decoder.decode(bytes, { stream: true });
    }
    get responseType() { return this.#responseType; }
    set responseType(value) {
      if (!["", "text", "json", "arraybuffer"].includes(value)) throw new TypeError("unsupported client XHR responseType");
      if (this.readyState >= 3) throw new DOMException("Invalid state", "InvalidStateError");
      this.#responseType = value;
    }
    get responseText() {
      if (!["", "text"].includes(this.#responseType)) throw new DOMException("responseText unavailable", "InvalidStateError");
      return this.#text;
    }
    get response() {
      if (["", "text"].includes(this.#responseType)) return this.#text;
      if (this.readyState !== 4) return null;
      if (this.#responseType === "json") { try { return JSON.parse(this.#text); } catch { return null; } }
      return encoder.encode(this.#text).buffer;
    }
    open(method, url, async = true, user, password) {
      if (async === false || user !== undefined || password !== undefined) throw new TypeError("only async credential-free open() is supported");
      if (this.#sent && !this.#ended) this.abort();
      this.#epoch++; this.#abort = new AbortController();
      this.#method = String(method).toUpperCase(); this.#url = String(url); this.#headers = new Headers();
      this.#sent = false; this.#ended = false; this.#seen = 0; this.#head = undefined; this.#xhr = undefined;
      this.#text = ""; this.#textBytes = 0; this.#decoder = new TextDecoder("utf-8", { fatal: true });
      this.status = 0; this.statusText = ""; this.responseURL = ""; this.#state(1);
    }
    setRequestHeader(name, value) {
      if (this.readyState !== 1 || this.#sent) throw new DOMException("Invalid state", "InvalidStateError");
      this.#headers.append(name, value);
    }
    getAllResponseHeaders() {
      if (!this.#head || this.readyState < 2) return "";
      return Object.entries(this.#head.headers).map(([k, v]) => `${k}: ${v}\r\n`).join("");
    }
    getResponseHeader(name) {
      if (!this.#head || this.readyState < 2) return null;
      return new Headers(this.#head.headers).get(name);
    }
    overrideMimeType() { throw new TypeError("MIME override is not supported by the LLM facade"); }
    abort() {
      if (this.#ended) return;
      const epoch = this.#epoch, session = this.#session, xhr = this.#xhr;
      this.#ended = true; this.#session = undefined; this.#abort.abort();
      session?.cancel(); session?.close(); xhr?.abort();
      if (epoch !== this.#epoch) return;
      this.status = 0; this.statusText = ""; this.#text = "";
      if (!this.#state(0, epoch)) return;
      if (this.#event("abort", undefined, epoch)) this.#event("loadend", undefined, epoch);
    }
    send(body) {
      if (this.readyState !== 1 || this.#sent) throw new DOMException("Invalid state", "InvalidStateError");
      this.#sent = true; void this.#send(body, this.#epoch, this.#abort.signal);
    }
    async #send(body, epoch, signal) {
      try {
        const request = new Request(new URL(this.#url, globalThis.location?.href).href, {
          method: this.#method, headers: this.#headers, signal,
          body: this.#method === "GET" ? undefined : body,
        });
        const route = await abortable(Promise.resolve().then(() => resolve(request)), signal);
        if (!this.#active(epoch)) return;
        if (!route) throw new TypeError("unmapped XHR: use native XMLHttpRequest outside owned routes");
        if (this.#method !== "POST") throw new TypeError("mapped LLM requests must use POST");
        if (request.headers.has("content-encoding") && request.headers.get("content-encoding") !== "identity") {
          throw new TypeError("compressed requests are not supported");
        }
        const session = this.#session = createSession(ClientSession, route.config, { onBilling, onObserverError });
        const bytes = await boundedRequest(request.body, session.options.limits.max_request_bytes, signal);
        if (!this.#active(epoch)) return;
        const plan = session.prepare(bytes);
        if (!this.#active(epoch)) return;
        const headers = new Headers(plan.headers);
        const extra = typeof route.headers === "function"
          ? await abortable(Promise.resolve().then(() => route.headers(plan, request)), signal) : route.headers;
        if (!this.#active(epoch)) return;
        new Headers(extra).forEach((value, key) => headers.set(key, value));
        const xhr = this.#xhr = new NativeXHR();
        xhr.open("POST", plan.url, true); xhr.responseType = "text"; xhr.timeout = this.timeout;
        // Credentials are target policy, never inferred from the original XHR.
        xhr.withCredentials = route.credentials === "include";
        headers.forEach((value, key) => xhr.setRequestHeader(key, value));
        xhr.onreadystatechange = () => {
          if (!this.#active(epoch)) return;
          try {
            if (xhr.readyState === 2) {
              this.#head = session.begin(xhr.status, xhr.getResponseHeader("content-type") ?? "");
              this.status = this.#head.status; this.statusText = xhr.statusText; this.responseURL = xhr.responseURL;
              this.#state(2, epoch);
            }
          } catch (error) { this.#fail(error, "error", epoch); }
        };
        const progress = () => {
          if (!this.#active(epoch) || !this.#head) return;
          if (xhr.responseText.length > maxResponseTextBytes) throw new RangeError("XHR upstream text limit exceeded");
          let text = xhr.responseText.slice(this.#seen);
          // Retain an incomplete UTF-16 surrogate pair across native callbacks.
          if (text.length && /[\uD800-\uDBFF]/.test(text.at(-1)) && xhr.readyState !== 4) text = text.slice(0, -1);
          this.#seen += text.length;
          if (text.length) {
            const output = session.push(encoder.encode(text));
            if (!this.#active(epoch)) return; // billing observers may abort/reopen
            this.#append(output);
            if (!this.#state(3, epoch) || !this.#active(epoch)) return;
            this.#event("progress", undefined, epoch);
          }
          if (this.#active(epoch) && session.done && this.#head.stream) this.#complete(epoch);
        };
        xhr.onprogress = () => { try { progress(); } catch (error) { this.#fail(error, "error", epoch); } };
        xhr.onload = () => {
          if (!this.#active(epoch)) return;
          try { progress(); if (this.#active(epoch)) this.#complete(epoch); }
          catch (error) { this.#fail(error, "error", epoch); }
        };
        xhr.onerror = error => this.#fail(error, "error", epoch);
        xhr.ontimeout = () => this.#fail(new Error("upstream timeout"), "timeout", epoch);
        xhr.onabort = () => { if (this.#active(epoch)) this.abort(); };
        this.#event("loadstart", undefined, epoch);
        if (this.#active(epoch)) xhr.send(plan.body);
      } catch (error) { this.#fail(error, "error", epoch); }
    }
    #complete(epoch) {
      if (!this.#active(epoch)) return;
      const session = this.#session, xhr = this.#xhr;
      const tail = session.finish();
      if (!this.#active(epoch)) return;
      this.#append(tail); this.#text += this.#decoder.decode();
      this.#ended = true; this.#session = undefined; session.close();
      if (xhr.readyState !== 4) xhr.abort();
      if (epoch !== this.#epoch || !this.#state(4, epoch)) return;
      if (this.#event("load", undefined, epoch)) this.#event("loadend", undefined, epoch);
    }
    #fail(error, type = "error", epoch = this.#epoch) {
      if (!this.#active(epoch)) return;
      const session = this.#session, xhr = this.#xhr;
      this.#ended = true; this.#session = undefined; this.#abort.abort();
      session?.fail(); session?.close(); xhr?.abort();
      if (epoch !== this.#epoch) return;
      this.status = 0; this.statusText = ""; this.#text = "";
      if (!this.#state(4, epoch)) return;
      if (this.#event(type, undefined, epoch)) this.#event("loadend", undefined, epoch);
      try { onObserverError?.(error); } catch {}
    }
  }
  for (const [name, value] of Object.entries({ UNSENT: 0, OPENED: 1, HEADERS_RECEIVED: 2, LOADING: 3, DONE: 4 })) {
    Object.defineProperty(ClientXHR.prototype, name, { value });
  }
  return ClientXHR;
}

async function boundedRequest(body, max, signal) {
  if (!body) return new Uint8Array();
  const reader = body.getReader(); let size = 0; const chunks = [];
  const abort = () => { void reader.cancel(signal.reason).catch(() => {}); };
  signal.addEventListener("abort", abort, { once: true });
  try {
    if (signal.aborted) throw signal.reason;
    while (true) {
      const { value, done } = await reader.read();
      if (signal.aborted) throw signal.reason;
      if (done) break;
      size += value.length;
      if (size > max) throw new RangeError("XHR request byte limit exceeded");
      chunks.push(value);
    }
  } catch (error) { void reader.cancel(error).catch(() => {}); throw error; }
  finally { signal.removeEventListener("abort", abort); reader.releaseLock(); }
  const bytes = new Uint8Array(size); let offset = 0;
  for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.length; }
  return bytes;
}
function abortable(promise, signal) {
  return new Promise((resolve, reject) => {
    const abort = () => { signal.removeEventListener("abort", abort); reject(signal.reason); };
    if (signal.aborted) { abort(); return; }
    signal.addEventListener("abort", abort, { once: true });
    Promise.resolve(promise).then(value => { signal.removeEventListener("abort", abort); resolve(value); },
      error => { signal.removeEventListener("abort", abort); reject(error); });
  });
}
