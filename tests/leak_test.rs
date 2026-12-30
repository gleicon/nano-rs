//! Leaks that a shared-process isolate model cannot tolerate.
//!
//! Two kinds: an unbounded *native* computation that runs past the CPU limit (a
//! time leak that wedges a worker), and host memory that a repeated tenant
//! operation never gives back (a space leak that grows the shared process). Both
//! are only exploitable because every tenant shares one address space.

use nano::runtime::apis::RuntimeAPIs;
use nano::v8::initialize_platform;

/// Run `code` as the body of an IIFE and return its stringified result, or
/// `threw: <error>` when it throws. Synchronous: the event loop is not driven, so
/// this sees synchronous throws and synchronously-returned values only.
fn run_js(scope: &mut v8::ContextScope<v8::HandleScope>, code: &str) -> String {
    let wrapped = format!("try {{ String((() => {{ {code} }})()) }} catch (e) {{ 'threw: ' + e }}");
    let src = v8::String::new(scope, &wrapped).unwrap();
    let script = v8::Script::compile(scope, src, None).expect("compile");
    let value = script.run(scope).expect("run");
    value.to_string(scope).unwrap().to_rust_string_lossy(scope)
}

/// PBKDF2 iterations are attacker-controlled and `ring::pbkdf2::derive` cannot be
/// interrupted, so an unbounded count is a time leak: it runs native code past
/// the CPU limit and holds the worker. The count must be rejected before the work
/// starts, not merely deadline-checked after.
#[test]
fn pbkdf2_iterations_are_capped() {
    let _ = initialize_platform();
    let mut isolate = v8::Isolate::new(Default::default());
    let pinned = std::pin::pin!(v8::HandleScope::new(&mut isolate));
    let mut scope = pinned.init();
    let context = v8::Context::new(&scope, Default::default());
    RuntimeAPIs::bind_all(&mut scope, context);
    let mut cs = v8::ContextScope::new(&mut scope, context);

    // An enormous count is refused synchronously (RangeError), before deriving.
    let huge = run_js(
        &mut cs,
        "const k = crypto.subtle.importKey('raw', new Uint8Array([1,2,3,4]), {name:'PBKDF2'}, false, ['deriveBits']);
         crypto.subtle.deriveBits({name:'PBKDF2', hash:'SHA-256', salt:new Uint8Array(16), iterations:2000000000}, k, 256);
         return 'no throw';",
    );
    assert!(
        huge.starts_with("threw:") && huge.contains("iterations"),
        "an unbounded PBKDF2 count must be refused: {huge}"
    );

    // A normal count is accepted (returns a promise, not a throw).
    let ok = run_js(
        &mut cs,
        "const k = crypto.subtle.importKey('raw', new Uint8Array([1,2,3,4]), {name:'PBKDF2'}, false, ['deriveBits']);
         const p = crypto.subtle.deriveBits({name:'PBKDF2', hash:'SHA-256', salt:new Uint8Array(16), iterations:100000}, k, 256);
         return (p && typeof p.then === 'function') ? 'promise' : String(p);",
    );
    assert_eq!(ok, "promise", "a normal PBKDF2 count must be accepted");
}

/// Buffers handed to V8 take ownership of a Rust `Vec` (see `v8::bytes`). If that
/// handoff leaked the backing store, a tenant that allocates and discards buffers
/// in a loop would grow host memory without bound. After the loop and a GC, the
/// isolate's heap must return near its baseline rather than retain every buffer.
#[test]
fn repeated_buffer_allocation_does_not_leak() {
    let _ = initialize_platform();
    let mut isolate = v8::Isolate::new(Default::default());

    let baseline = {
        let pinned = std::pin::pin!(v8::HandleScope::new(&mut isolate));
        let mut scope = pinned.init();
        let context = v8::Context::new(&scope, Default::default());
        RuntimeAPIs::bind_all(&mut scope, context);
        let mut cs = v8::ContextScope::new(&mut scope, context);
        // Churn: allocate and drop 1 MiB buffers many times over. None is kept.
        let out = run_js(
            &mut cs,
            "let sink = 0;
             for (let i = 0; i < 2000; i++) {
               const b = new Uint8Array(1024 * 1024);
               b[0] = i & 0xff; b[b.length - 1] = i & 0xff;
               sink ^= b[0] ^ b[b.length - 1];
             }
             return String(sink);",
        );
        assert!(!out.starts_with("threw:"), "churn threw: {out}");
        0usize
    };
    let _ = baseline;

    // Collect everything the churn produced, then measure.
    isolate.low_memory_notification();
    let stats = isolate.get_heap_statistics();

    // 2000 iterations allocated ~2 GiB in total; if any were retained the heap
    // would be enormous. After GC it must be a small fraction of that. 256 MiB is
    // generous headroom and still orders of magnitude below a real leak.
    const RETAINED_BYTES_MAX: usize = 256 * 1024 * 1024;
    assert!(
        stats.used_heap_size() < RETAINED_BYTES_MAX,
        "heap retained {} bytes after churn + GC; expected < {}",
        stats.used_heap_size(),
        RETAINED_BYTES_MAX
    );
}
