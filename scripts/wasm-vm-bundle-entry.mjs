// Entry point for the nano wasm-vm loader bundle (see build-wasm-vm-bundle.sh).
//
// nano runs the built bundle as a classic script in a V8 isolate with no module
// loader, so this entry installs the WHATWG streams globals, defines minimal
// stream-aware fetch primitives, and exports createKernel onto globalThis.
// esbuild inlines every import into one IIFE. This file is copied next to the
// unkernel package's dist/ at build time (so `./dist/web.mjs` resolves) and is
// the canonical source for the bundle — edit it here, not a generated copy.
import { ReadableStream, WritableStream, TransformStream, ByteLengthQueuingStrategy, CountQueuingStrategy } from "web-streams-polyfill";
Object.assign(globalThis, { ReadableStream, WritableStream, TransformStream, ByteLengthQueuingStrategy, CountQueuingStrategy });

// Minimal, stream-aware WHATWG fetch primitives. unkernel reads bodies via
// `new Response(stream).arrayBuffer()`, so Response MUST drain a ReadableStream.
async function _drain(body) {
  if (body == null) return new Uint8Array(0);
  if (typeof body === "string") return new TextEncoder().encode(body);
  if (body instanceof Uint8Array) return body;
  if (body instanceof ArrayBuffer) return new Uint8Array(body);
  if (ArrayBuffer.isView(body)) return new Uint8Array(body.buffer, body.byteOffset, body.byteLength);
  if (typeof body.getReader === "function") {
    const reader = body.getReader(); const chunks = []; let total = 0;
    for (;;) { const { done, value } = await reader.read(); if (done) break;
      const u = value instanceof Uint8Array ? value : new Uint8Array(value); chunks.push(u); total += u.length; }
    const out = new Uint8Array(total); let off = 0; for (const c of chunks) { out.set(c, off); off += c.length; } return out;
  }
  return new TextEncoder().encode(String(body));
}

// Stores a list of values per (lowercased) name, so repeated headers survive.
// `get` returns them comma-joined (WHATWG), but `getSetCookie()` returns the
// set-cookie values uncombined — Set-Cookie must never be comma-folded, and the
// nano host reads response cookies through getSetCookie(). forEach/entries yield
// the joined value per name; the host excludes set-cookie there and pulls it via
// getSetCookie() instead.
class HeadersP {
  constructor(init) { this._m = new Map();
    if (init) { if (typeof init.forEach === "function" && !(init instanceof HeadersP)) { init.forEach((v, k) => this.append(k, v)); }
      else if (init instanceof HeadersP) { for (const [k, a] of init._m) for (const v of a) this.append(k, v); }
      else if (Array.isArray(init)) { for (const [k, v] of init) this.append(k, v); }
      else { for (const k of Object.keys(init)) this.append(k, init[k]); } } }
  append(k, v) { k = String(k).toLowerCase(); const a = this._m.get(k); if (a) a.push(String(v)); else this._m.set(k, [String(v)]); }
  set(k, v) { this._m.set(String(k).toLowerCase(), [String(v)]); }
  get(k) { const a = this._m.get(String(k).toLowerCase()); return a && a.length ? a.join(", ") : null; }
  getSetCookie() { const a = this._m.get("set-cookie"); return a ? a.slice() : []; }
  has(k) { return this._m.has(String(k).toLowerCase()); }
  delete(k) { this._m.delete(String(k).toLowerCase()); }
  forEach(fn, thisArg) { for (const [k, a] of this._m) fn.call(thisArg, a.join(", "), k, this); }
  *entries() { for (const [k, a] of this._m) yield [k, a.join(", ")]; }
  keys() { return this._m.keys(); }
  *values() { for (const a of this._m.values()) yield a.join(", "); }
  [Symbol.iterator]() { return this.entries(); }
}

class ResponseP {
  constructor(body, init) { init = init || {}; this._body = body; this.status = init.status == null ? 200 : init.status;
    this.ok = this.status >= 200 && this.status < 300; this.statusText = init.statusText || "";
    this.headers = init.headers instanceof HeadersP ? init.headers : new HeadersP(init.headers); this.bodyUsed = false; }
  get body() { return this._body; }
  async arrayBuffer() { this.bodyUsed = true; const u = await _drain(this._body); return u.buffer.slice(u.byteOffset, u.byteOffset + u.byteLength); }
  async text() { this.bodyUsed = true; return new TextDecoder().decode(await _drain(this._body)); }
  async json() { return JSON.parse(await this.text()); }
  clone() { return new ResponseP(this._body, { status: this.status, statusText: this.statusText, headers: this.headers }); }
}

class RequestP {
  constructor(input, init) { init = init || {}; this.url = typeof input === "string" ? input : (input && input.url) || "";
    this.method = (init.method || (input && input.method) || "GET").toUpperCase();
    this.headers = init.headers instanceof HeadersP ? init.headers : new HeadersP(init.headers || (input && input.headers));
    this._body = init.body != null ? init.body : (input && input.body) || null;
    this.signal = init.signal || (input && input.signal) || new globalThis.AbortSignal(); this.bodyUsed = false; }
  get body() { return this._body; }
  async arrayBuffer() { this.bodyUsed = true; const u = await _drain(this._body); return u.buffer.slice(u.byteOffset, u.byteOffset + u.byteLength); }
  async text() { this.bodyUsed = true; return new TextDecoder().decode(await _drain(this._body)); }
  async json() { return JSON.parse(await this.text()); }
  clone() { return new RequestP(this, {}); }
}

globalThis.Headers = HeadersP;
globalThis.Response = ResponseP;
globalThis.Request = RequestP;

import { createKernel, encodeSnapshot, decodeSnapshot, checkSupport } from "./dist/web.mjs";
globalThis.createKernel = createKernel;
// Snapshot/restore (unkernel >= 0.3.0-261208): the host persists an encoded
// snapshot and restores it on a later boot to skip cold start. checkSupport
// gates JSPI before boot.
globalThis.encodeSnapshot = encodeSnapshot;
globalThis.decodeSnapshot = decodeSnapshot;
globalThis.checkSupport = checkSupport;
