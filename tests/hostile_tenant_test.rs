//! One-line attempts by a tenant to take the whole process down.
//!
//! A shared process is only as safe as its worst input, so each snippet runs in
//! a child process and must leave it alive. Whether the snippet itself throws or
//! returns does not matter.

use nano::outbound::Outbound;
use nano::runtime::apis::RuntimeAPIs;
use std::process::Command;
use std::sync::Arc;

const SNIPPETS: &[(&str, &str)] = &[
    ("buffer_alloc_huge", "Buffer.alloc(1e18)"),
    ("buffer_alloc_infinite", "Buffer.alloc(Infinity)"),
    ("buffer_alloc_100gb", "Buffer.alloc(1e11)"),
    ("buffer_ctor_huge", "new Buffer(1e15)"),
    ("buffer_from_sparse_array", "const a = []; a.length = 4294967295; Buffer.from(a)"),
    ("buffer_concat_forged", "Buffer.concat([{length: 1e15}], 1e15)"),
    ("buffer_from_negative", "Buffer.alloc(-1); Buffer.alloc(NaN)"),
    ("require_buffer_huge", "require('buffer').Buffer.alloc(1e18)"),
    ("text_decoder_600mb", "new TextDecoder().decode(new Uint8Array(6e8))"),
    ("text_encoder_big", "new TextEncoder().encode('x'.repeat(2 ** 28))"),
    ("btoa_big", "btoa('x'.repeat(2 ** 28 + 2 ** 27))"),
    ("atob_big", "atob('AAAA'.repeat(2 ** 26))"),
    ("random_1gb", "crypto.getRandomValues(new Uint8Array(1e9))"),
    ("response_600mb_text", "const r = Response.json({}); r.body = new Uint8Array(6e8); r.text()"),
    ("response_600mb_json", "const r = Response.json({}); r.body = new Uint8Array(6e8); r.json()"),
    ("digest_symbol", "crypto.subtle.digest(Symbol(), new Uint8Array(1))"),
    ("symbols", "for (const f of [atob, btoa, fetch, setTimeout, setInterval, clearTimeout, structuredClone,
        (s) => new URL(s), (s) => new Headers({a: s}), (s) => new Response(s), (s) => Buffer.from(s),
        (s) => new TextEncoder().encode(s), (s) => console.log(s), (s) => new Request(s),
        (s) => new URLSearchParams(s), (s) => new Blob([s]), (s) => new WebSocket(s)])
        { try { f(Symbol('x')) } catch (e) {} }"),
    ("throwing_getters", "const evil = new Proxy({}, {get() { throw 1 }, ownKeys() { throw 2 }, has() { throw 3 }});
        for (const f of [fetch, structuredClone, (s) => new Headers(s), (s) => new Response(s, s),
        (s) => new Request('http://a.test', s), (s) => fetch('http://a.test', s), (s) => Buffer.from(s),
        (s) => crypto.subtle.generateKey(s, true, s), (s) => crypto.subtle.importKey('raw', s, s, true, s),
        (s) => crypto.subtle.digest(s, s), (s) => new Blob(s), (s) => Response.json(s, s), (s) => console.log(s)])
        { try { f(evil) } catch (e) {} }"),
    ("odd_keys", "for (const n of [0, 1, 7, -1, 1e9, NaN]) for (const name of ['AES-GCM', 'HMAC', 'nope'])
        { try { crypto.subtle.generateKey({name, length: n, hash: 'SHA-256'}, true, ['encrypt', 'sign']) } catch (e) {} }"),
    ("odd_ivs", "const k = crypto.subtle.generateKey({name:'AES-GCM',length:256}, true, ['encrypt','decrypt']);
        for (const n of [0, 1, 11, 13, 1e6]) for (const f of ['encrypt', 'decrypt'])
        { try { crypto.subtle[f]({name:'AES-GCM', iv: new Uint8Array(n), tagLength: n}, k, new Uint8Array(n)) } catch (e) {} }"),
    ("reentrant_to_string", "const o = {toString() { return String(Buffer.from(String(o))) + atob(o) }}; atob(o)"),
    ("reentrant_url", "const o = {toString() { new URL(o); return 'x' }}; new URL(o)"),
    ("reentrant_headers", "const h = {}; Object.defineProperty(h, 'a', {enumerable: true, get() { return new Headers(h) }}); new Headers(h)"),
    ("deep_json", "const s = '['.repeat(1e6); try { JSON.parse(s) } catch (e) {} const r = Response.json({}); r.body = s; r.json()"),
    ("cyclic_clone", "const a = {}; a.a = a; structuredClone(a); Response.json(a)"),
    ("detached_buffer", "const b = new ArrayBuffer(8); const v = new Uint8Array(b); b.transfer();
        crypto.getRandomValues(v); new TextDecoder().decode(v); Buffer.from(b); crypto.subtle.digest('SHA-256', v)"),
    ("resizable_buffer", "const b = new ArrayBuffer(8, {maxByteLength: 64}); const v = new Uint8Array(b); b.resize(2);
        crypto.getRandomValues(v); Buffer.from(v); new TextDecoder().decode(v)"),
    ("shared_buffer", "const v = new Uint8Array(new SharedArrayBuffer(64)); crypto.getRandomValues(v);
        Buffer.from(v); new TextDecoder().decode(v); crypto.subtle.digest('SHA-256', v)"),
    ("timers_bad", "setTimeout(null, 1e30); setTimeout(() => {}, -1); setInterval(() => {}, NaN); setTimeout(() => {}, 1e300)"),
    ("lone_surrogates", "btoa('\\ud800'); new URL('http://a.test/\\ud800'); new TextEncoder().encode('\\ud800'); console.log('\\ud800')"),
    ("wasm_garbage", "try { new WebAssembly.Module(new Uint8Array(100)) } catch (e) {} new WebAssembly.Memory({initial: 65536})"),
    ("require_buffer_sparse", "const a = []; a.length = 4294967295; require('buffer').Buffer.from(a)"),
    ("array_join_max", "new Array(2 ** 32 - 1).join('x')"),
];

fn run_js(code: &str) {
    nano::v8::initialize_platform().unwrap();
    nano::runtime::fetch::set_current_outbound(Arc::new(Outbound::deny_all("t")));
    let mut isolate = v8::Isolate::new(v8::CreateParams::default().heap_limits(0, 1 << 30));
    let scope = std::pin::pin!(v8::HandleScope::new(&mut isolate));
    let mut scope = scope.init();
    let context = v8::Context::new(&scope, Default::default());
    RuntimeAPIs::bind_all(&mut scope, context);
    let mut cs = v8::ContextScope::new(&mut scope, context);
    let wrapped = format!("try {{ (() => {{ {code} }})() }} catch (e) {{}} 'alive'");
    let source = v8::String::new(&cs, &wrapped).unwrap();
    let script = v8::Script::compile(&cs, source, None).expect("snippet compiles");
    if let Some(value) = script.run(&cs) {
        println!("{}", value.to_rust_string_lossy(&mut cs));
    }
}

#[test]
fn child() {
    if let Ok(name) = std::env::var("NANO_HOSTILE_SNIPPET") {
        let (_, code) = SNIPPETS.iter().find(|(n, _)| *n == name).unwrap();
        run_js(code);
    }
}

#[test]
fn no_snippet_takes_the_process_down() {
    let me = std::env::current_exe().unwrap();
    let mut dead = Vec::new();
    for (name, _) in SNIPPETS {
        let mut child = Command::new(&me)
            .args(["--exact", "child", "--nocapture"])
            .env("NANO_HOSTILE_SNIPPET", name)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.to_string();
            }
            if start.elapsed().as_secs() > 60 {
                let _ = child.kill();
                let _ = child.wait();
                break "hung for 60 s".into();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        if status != "exit status: 0" {
            dead.push(format!("{name}: {status}"));
        }
    }
    assert!(dead.is_empty(), "process died:\n{}", dead.join("\n"));
}
