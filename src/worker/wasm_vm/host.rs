//! Rust host functions and timer state for the tab worker.
//!
//! These back the `__`-prefixed bridges the shim (`shim::PRELUDE_JS`) exposes to
//! the guest. They run as raw V8 callbacks, so the V8 callback signature is
//! fixed and they cannot return `Result`; failures that matter to the guest are
//! surfaced by throwing a JS exception, never by silently degrading.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

/// Maximum number of pending guest timers.
///
/// A tab runs an untrusted guest that could call `setTimeout` without bound,
/// which would grow host memory and the event-loop work set without limit.
/// This caps that; exceeding it is guest misbehavior (error-handled with a
/// thrown exception), not a host bug (which would be an assertion).
pub(crate) const WASM_VM_TIMERS_CAP_MAX: usize = 4096;

thread_local! {
    /// Monotonic origin for `performance.now()`, per worker thread.
    static T0: Instant = Instant::now();
    /// Pending timers: (id, fire_at, callback). Bounded by `WASM_VM_TIMERS_CAP_MAX`.
    static TIMERS: RefCell<Vec<(u32, Instant, v8::Global<v8::Function>)>> = RefCell::new(Vec::new());
    /// Next timer id. Starts at 1 so 0 can mean "no timer".
    static TIMER_ID: Cell<u32> = const { Cell::new(1) };
}

/// Throw a JS `Error` with `message` into the current scope.
///
/// Used from callbacks to report guest-visible failures. If the message string
/// cannot be allocated (host OOM), there is nothing meaningful to do, so the
/// callback returns without setting a result rather than pretending success.
fn throw_error(scope: &mut v8::PinnedRef<v8::HandleScope>, message: &str) {
    if let Some(msg) = v8::String::new(scope, message) {
        let exc = v8::Exception::error(scope, msg);
        scope.throw_exception(exc);
    }
}

/// `__perfNow()` -> milliseconds since this worker's monotonic origin.
pub(crate) fn perf_now(
    _scope: &mut v8::PinnedRef<v8::HandleScope>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let ms = T0.with(|t| t.elapsed().as_secs_f64() * 1000.0);
    rv.set_double(ms);
}

/// `__getRandom(view)` -> fills `view` with CSPRNG bytes, returns it.
///
/// On host RNG failure the callback THROWS rather than returning a zero-filled
/// buffer: handing predictable bytes back to the guest's `crypto.getRandomValues`
/// would be a cryptographic vulnerability.
pub(crate) fn get_random_values(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let view = match v8::Local::<v8::ArrayBufferView>::try_from(args.get(0)) {
        Ok(v) => v,
        Err(_) => return throw_error(scope, "getRandomValues: argument is not an ArrayBufferView"),
    };
    let offset_bytes = view.byte_offset();
    let length_bytes = view.byte_length();
    let buffer = match view.buffer(scope) {
        Some(b) => b,
        None => return throw_error(scope, "getRandomValues: view has no backing buffer"),
    };

    let mut bytes = vec![0u8; length_bytes];
    if getrandom::getrandom(&mut bytes).is_err() {
        return throw_error(scope, "getRandomValues: host RNG failed");
    }

    let store = buffer.get_backing_store();
    // store.get() is itself bounds-checked (returns None past the end); this
    // invariant documents that the view range is expected to fit the store.
    debug_assert!(offset_bytes + length_bytes <= store.len());
    for i in 0..length_bytes {
        if let Some(cell) = store.get(offset_bytes + i) {
            cell.set(bytes[i]);
        }
    }
    rv.set(args.get(0));
}

/// `__log(msg)` -> guest console output, to the host's stderr-level tracing.
pub(crate) fn host_log(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    if let Some(s) = args.get(0).to_string(scope) {
        tracing::debug!(target: "wasm_vm::guest", "{}", s.to_rust_string_lossy(scope));
    }
}

/// `__setTimeout(fn, delay_ms)` -> timer id, or throws if the timer cap is hit.
pub(crate) fn set_timeout(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let callback = match v8::Local::<v8::Function>::try_from(args.get(0)) {
        Ok(f) => f,
        Err(_) => return throw_error(scope, "setTimeout: first argument is not a function"),
    };

    // Guest misbehavior, not a host bug: refuse rather than assert/abort.
    let pending = TIMERS.with(|t| t.borrow().len());
    if pending >= WASM_VM_TIMERS_CAP_MAX {
        return throw_error(scope, "setTimeout: too many pending timers");
    }

    let delay_ms = args.get(1).integer_value(scope).unwrap_or(0).max(0) as u64;
    let fire_at = Instant::now() + Duration::from_millis(delay_ms);
    let id = TIMER_ID.with(|c| {
        let v = c.get();
        c.set(v.wrapping_add(1).max(1));
        v
    });
    let global_cb = v8::Global::new(scope, callback);
    TIMERS.with(|t| {
        let mut timers = t.borrow_mut();
        timers.push((id, fire_at, global_cb));
        debug_assert!(timers.len() <= WASM_VM_TIMERS_CAP_MAX);
    });
    rv.set_uint32(id);
}

/// `__clearTimeout(id)` -> removes the pending timer with that id, if any.
pub(crate) fn clear_timeout(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).integer_value(scope).unwrap_or(0) as u32;
    TIMERS.with(|t| t.borrow_mut().retain(|(tid, _, _)| *tid != id));
}

/// Drain and invoke every timer whose deadline has passed.
///
/// Returns the number fired. Each callback is invoked with the global object as
/// `this`, matching browser timer semantics.
pub(crate) fn fire_due_timers(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
) -> usize {
    let now = Instant::now();
    let due: Vec<v8::Global<v8::Function>> = TIMERS.with(|t| {
        let mut timers = t.borrow_mut();
        let mut due = Vec::new();
        let mut i = 0;
        // Bounded by the live timer count, itself capped at WASM_VM_TIMERS_CAP_MAX.
        while i < timers.len() {
            if now >= timers[i].1 {
                let (_, _, cb) = timers.remove(i);
                due.push(cb);
            } else {
                i += 1;
            }
        }
        due
    });

    let context = cs.get_current_context();
    let receiver = context.global(&**cs);
    let fired = due.len();
    for cb in due {
        let local = v8::Local::new(&**cs, &cb);
        local.call(&**cs, receiver.into(), &[]);
    }
    fired
}

/// Reset per-thread timer state. Call between tab runs on a reused worker thread
/// so a prior guest's pending timers never leak into the next.
pub(crate) fn reset_timers() {
    TIMERS.with(|t| t.borrow_mut().clear());
    TIMER_ID.with(|c| c.set(1));
}

// --- Guest networking bridge (see net_runtime.rs). The policy decision and the
// sockets live host-side; these just marshal arguments. ---

/// `__netConnect(host, port)` -> connection id, or `-1` if refused/off. `host` is
/// an IPv4 literal (the guest resolved it through `__netLookup` first).
pub(crate) fn net_connect(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let host = args
        .get(0)
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope))
        .unwrap_or_default();
    let port = args.get(1).integer_value(scope).unwrap_or(0).clamp(0, 65535) as u16;
    rv.set_double(super::net_runtime::connect(&host, port) as f64);
}

/// `__netWrite(id, u8array)` -> queue bytes to the connection.
pub(crate) fn net_write(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).integer_value(scope).unwrap_or(-1);
    if id < 0 {
        return;
    }
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(1)) else {
        return;
    };
    let offset = view.byte_offset();
    let len = view.byte_length();
    let Some(buffer) = view.buffer(scope) else {
        return;
    };
    let store = buffer.get_backing_store();
    let mut bytes = vec![0u8; len];
    for (i, b) in bytes.iter_mut().enumerate() {
        if let Some(cell) = store.get(offset + i) {
            *b = cell.get();
        }
    }
    super::net_runtime::write(id as u64, bytes);
}

/// `__netBuffered(id)` -> bytes queued guest->server but not yet written (0 if
/// unknown). The shim's `NetConnection.buffered` getter reads this for backpressure.
pub(crate) fn net_buffered(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).integer_value(scope).unwrap_or(-1);
    let n = if id >= 0 { super::net_runtime::buffered(id as u64) } else { 0 };
    rv.set_double(n as f64);
}

/// `__netEnd(id)` -> half-close the connection.
pub(crate) fn net_end(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).integer_value(scope).unwrap_or(-1);
    if id >= 0 {
        super::net_runtime::end(id as u64);
    }
}

/// `__netDestroy(id)` -> abort the connection.
pub(crate) fn net_destroy(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).integer_value(scope).unwrap_or(-1);
    if id >= 0 {
        super::net_runtime::destroy(id as u64);
    }
}

/// `__netUdpOpen(host, port)` -> flow id, or `-1` if refused/off. `host` is an IPv4
/// literal (the guest put the resolved address in its UDP packet).
pub(crate) fn net_udp_open(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let host = args
        .get(0)
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope))
        .unwrap_or_default();
    let port = args.get(1).integer_value(scope).unwrap_or(0).clamp(0, 65535) as u16;
    rv.set_double(super::net_runtime::udp_open(&host, port) as f64);
}

/// `__netUdpSend(id, u8array)` -> queue a datagram on the flow.
pub(crate) fn net_udp_send(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).integer_value(scope).unwrap_or(-1);
    if id < 0 {
        return;
    }
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(1)) else {
        return;
    };
    let offset = view.byte_offset();
    let len = view.byte_length();
    let Some(buffer) = view.buffer(scope) else {
        return;
    };
    let store = buffer.get_backing_store();
    let mut bytes = vec![0u8; len];
    for (i, b) in bytes.iter_mut().enumerate() {
        if let Some(cell) = store.get(offset + i) {
            *b = cell.get();
        }
    }
    super::net_runtime::udp_send(id as u64, bytes);
}

/// `__netUdpClose(id)` -> close the UDP flow.
pub(crate) fn net_udp_close(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).integer_value(scope).unwrap_or(-1);
    if id >= 0 {
        super::net_runtime::udp_close(id as u64);
    }
}

/// `__netLookup(name)` -> comma-joined IPv4 dotted quads ("" if none). Blocking;
/// the shim's `lookup` wraps this in a resolved Promise.
pub(crate) fn net_lookup(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let name = args
        .get(0)
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope))
        .unwrap_or_default();
    let joined = super::net_runtime::lookup(&name).join(",");
    if let Some(s) = v8::String::new(scope, &joined) {
        rv.set(s.into());
    }
}
