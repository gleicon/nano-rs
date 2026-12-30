//! Tenant JavaScript must not be able to corrupt or abort the host process.
//!
//! Every isolate shares one address space, so these are the properties that
//! keep the isolate model viable: no host pointer is reachable from JS, and
//! exhausting one isolate's heap costs that isolate only.

use nano::http::NanoRequest;
use nano::runtime::apis::RuntimeAPIs;
use nano::v8::initialize_platform;
use nano::worker::{HandlerTask, WorkerPool};
use std::collections::HashMap;
use std::time::Duration;

fn run_js(code: &str) -> String {
    let _ = initialize_platform();
    let mut isolate = v8::Isolate::new(Default::default());
    let pinned = std::pin::pin!(v8::HandleScope::new(&mut isolate));
    let mut scope = pinned.init();
    let context = v8::Context::new(&scope, Default::default());
    RuntimeAPIs::bind_all(&mut scope, context);
    let mut cs = v8::ContextScope::new(&mut scope, context);
    let wrapped = format!("try {{ String((() => {{ {code} }})()) }} catch (e) {{ 'threw: ' + e }}");
    let src = v8::String::new(&cs, &wrapped).unwrap();
    let script = v8::Script::compile(&cs, src, None).expect("compile");
    let value = script.run(&cs).expect("run");
    value.to_string(&cs).unwrap().to_rust_string_lossy(&mut cs)
}

const MAKE_KEY: &str =
    "const key = crypto.subtle.generateKey({name:'AES-GCM',length:256}, true, ['encrypt','decrypt']);";

/// Host pointers used to sit in ordinary properties, so one native type could be
/// passed where another was expected.
#[test]
fn a_crypto_key_cannot_be_read_as_a_response_body() {
    let out = run_js(&format!(
        "{MAKE_KEY}
         const r = Response.json({{ok: 1}});
         r.__response_data = key.__crypto_key_ptr__;
         return r.text();"
    ));
    assert_eq!(out, r#"{"ok":1}"#);
}

#[test]
fn no_property_of_a_key_or_response_exposes_a_host_pointer() {
    let out = run_js(&format!(
        "{MAKE_KEY}
         const names = Object.getOwnPropertyNames(key).concat(Object.getOwnPropertyNames(Response.json({{}})));
         return names.filter((n) => n.startsWith('__')).join(',');"
    ));
    assert_eq!(out, "");
}

/// An object that only looks like a key must be refused, not dereferenced.
#[test]
fn a_forged_key_object_is_rejected() {
    let out = run_js(
        "const forged = {type:'secret', extractable:true, algorithm:{name:'AES-GCM',length:256},
                         usages:['encrypt'], __crypto_key_ptr__: 4096};
         const r = crypto.subtle.encrypt({name:'AES-GCM', iv:new Uint8Array(12)}, forged, new Uint8Array(4));
         return r instanceof Error || r === undefined;",
    );
    assert!(out == "true" || out.starts_with("threw: "), "got {out}");
}

async fn send(pool: &WorkerPool, entrypoint: &str) -> anyhow::Result<nano::http::NanoResponse> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let request = NanoRequest::new(
        "GET".to_string(),
        nano::http::NanoUrl::parse("http://tenant.test/").unwrap(),
        nano::http::NanoHeaders::new(),
        None,
    );
    let mut task = HandlerTask::new(entrypoint.to_string(), request, tx);
    task.cpu_time_limit_ms = 10_000;
    pool.dispatch(task)?;
    tokio::time::timeout(Duration::from_secs(60), rx).await??
}

/// A tenant that exhausts its heap must lose its own isolate, never the process
/// (which would take every other tenant with it). A regression here aborts the
/// whole test binary rather than failing an assertion.
#[tokio::test(flavor = "multi_thread")]
async fn heap_exhaustion_does_not_abort_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let hog = dir.path().join("hog.js");
    std::fs::write(
        &hog,
        "export default { fetch() { const a = []; for (;;) a.push(new Array(100000).fill(1.5)); } };",
    )
    .unwrap();
    let ok = dir.path().join("ok.js");
    std::fs::write(
        &ok,
        "export default { fetch() { return new Response('alive'); } };",
    )
    .unwrap();

    let pool = WorkerPool::with_source_backend_and_env(
        "tenant.test".into(),
        1,
        64,
        nano::vfs::VfsBackendEnum::memory(nano::vfs::MemoryBackend::default()),
        nano::worker::AppSource::Entrypoint {
            path: hog.to_string_lossy().into_owned(),
        },
        HashMap::new(),
        nano::config::CompatMode::default(),
        std::sync::Arc::new(nano::outbound::Outbound::deny_all("tenant.test")),
    );
    // Typed arrays are outside the V8 heap and need their own check.
    let external = dir.path().join("external.js");
    std::fs::write(
        &external,
        "export default { fetch() { const a = []; for (;;) { const b = new Uint8Array(1 << 22); b.fill(1); a.push(b); } } };",
    )
    .unwrap();
    let r = send(&pool, &external.to_string_lossy())
        .await
        .expect("a response");
    assert_eq!(
        r.status(),
        503,
        "typed arrays must count towards the memory limit"
    );

    for _ in 0..2 {
        let hogged = send(&pool, &hog.to_string_lossy()).await;
        assert_eq!(hogged.expect("a response").status(), 503);
        let after = send(&pool, &ok.to_string_lossy())
            .await
            .expect("worker must recover");
        assert_eq!(
            after.body().map(|b| b.to_vec()).unwrap_or_default(),
            b"alive"
        );
    }
}

/// Top-level module code runs before the handler and needs the same limits.
#[tokio::test(flavor = "multi_thread")]
async fn a_module_that_never_finishes_loading_gives_the_worker_back() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, code: &str| {
        let path = dir.path().join(name).to_string_lossy().into_owned();
        std::fs::write(&path, code).unwrap();
        path
    };
    let spin = write("spin.js", "for (;;) {} export default { fetch() {} };");
    let spin_classic = write("classic.js", "for (;;) {}");
    let hog = write(
        "hog.js",
        "const a = []; for (;;) a.push(new Array(1e5).fill(1.5)); export default {};",
    );
    let ok = write(
        "ok.js",
        "export default { fetch() { return new Response('alive'); } };",
    );
    let pool = WorkerPool::with_source_backend_and_env(
        "tenant.test".into(),
        1,
        64,
        nano::vfs::VfsBackendEnum::memory(nano::vfs::MemoryBackend::default()),
        nano::worker::AppSource::entrypoint(&ok),
        HashMap::new(),
        nano::config::CompatMode::default(),
        std::sync::Arc::new(nano::outbound::Outbound::deny_all("tenant.test")),
    );
    for bad in [&spin, &spin_classic, &hog] {
        let r = send(&pool, bad).await;
        assert!(
            r.as_ref().map_or(true, |r| r.status() >= 500),
            "{bad}: {r:?}"
        );
        let r = send(&pool, &ok).await.expect("the worker must serve again");
        assert_eq!(r.status(), 200, "after {bad}");
    }
}
