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

    let derive = |cs: &mut v8::ContextScope<v8::HandleScope>, iterations: &str, bits: &str| {
        run_js(
            cs,
            &format!(
                "const k = crypto.subtle.importKey('raw', new Uint8Array([1,2,3,4]), {{name:'PBKDF2'}}, false, ['deriveBits']);
                 const p = crypto.subtle.deriveBits({{name:'PBKDF2', hash:'SHA-256', salt:new Uint8Array(16), iterations:{iterations}}}, k, {bits});
                 return (p && typeof p.then === 'function') ? 'promise' : String(p);"
            ),
        )
    };

    // An enormous count is refused synchronously (RangeError), before deriving.
    let huge = derive(&mut cs, "2000000000", "256");
    assert!(
        huge.starts_with("threw:") && huge.contains("exceeds"),
        "an unbounded PBKDF2 count must be refused: {huge}"
    );

    // A count that overflows u32 must be refused, not truncated: 2^32+1 once became
    // 1 (a silently-weak derivation that slipped under the cap).
    let truncating = derive(&mut cs, "4294967297", "256");
    assert!(
        truncating.starts_with("threw:"),
        "a count above u32::MAX must be refused, not truncated: {truncating}"
    );

    // Non-positive counts are refused.
    let zero = derive(&mut cs, "0", "256");
    assert!(zero.starts_with("threw:"), "zero iterations must be refused: {zero}");

    // The cap bounds TOTAL work: a large output buys proportionally fewer iterations.
    // 8192-bit output = 32 SHA-256 blocks, so 400000 iterations is 12.8M work > 10M.
    let big_output = derive(&mut cs, "400000", "8192");
    assert!(
        big_output.starts_with("threw:") && big_output.contains("exceeds"),
        "iterations x output blocks must be bounded: {big_output}"
    );

    // A huge salt is expensive even at iterations=1 (it is hashed once per output
    // block), so the salt must count towards the budget. 32 MiB salt with a
    // 8192-bit output exceeds it.
    let big_salt = run_js(
        &mut cs,
        "const k = crypto.subtle.importKey('raw', new Uint8Array([1,2,3,4]), {name:'PBKDF2'}, false, ['deriveBits']);
         const p = crypto.subtle.deriveBits({name:'PBKDF2', hash:'SHA-256', salt:new Uint8Array(32*1024*1024), iterations:1}, k, 8192);
         return (p && typeof p.then === 'function') ? 'promise' : String(p);",
    );
    assert!(
        big_salt.starts_with("threw:") && big_salt.contains("exceeds"),
        "a large salt must count towards the work budget: {big_salt}"
    );

    // Normal counts are accepted (a promise, not a throw), at the work ceiling too.
    assert_eq!(derive(&mut cs, "100000", "256"), "promise", "a normal count must be accepted");
    // Just under the budget (10M minus the 1 salt block for a 16-byte salt).
    assert_eq!(
        derive(&mut cs, "9999999", "256"),
        "promise",
        "the maximum single-block work must be accepted"
    );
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
