//! Tab worker: boot an unkernel (Linux-in-WASM) guest inside a V8 isolate.
//!
//! A *tab* is a distinct worker profile (see docs/wasm-vm-architecture.md):
//! it runs an untrusted OS guest, so it gets a larger, more exposed V8 surface
//! than a regular JS worker and is therefore compiled only under the
//! `wasm-vm` cargo feature (default off). Nothing here is reachable, or even
//! built, in the default `nano` build.
//!
//! This module ports the proven boot spike into library form: create a
//! heap-capped isolate, install the host shim (`shim`) + host functions
//! (`host`), load the unkernel bundle, boot the guest, run one command to
//! completion, and collect its output. The HTTP/`AppSource` wiring is a separate
//! increment; this layer is the reusable runtime it will call.

pub mod console;
mod host;
pub mod net_policy;
pub mod net_runtime;
pub mod pool;
pub mod resident;
mod shim;

pub use console::{ConsoleHub, ConsoleRegistry};
// The control socket + attach client are Unix-only (see console.rs); the hub
// itself is portable, so server mode still works on non-unix without a console.
#[cfg(unix)]
pub use console::{attach_console, default_control_socket, serve_console_control};
pub use pool::{WasmVmPool, WasmVmStats, WasmVmStatsSnapshot};
pub use resident::{ResidentGuest, WasmVmLifetime, WasmVmRequestOutcome};

use crate::runtime::apis::{RuntimeAPIs, RuntimeApiOptions};
use anyhow::{anyhow, Context, Result};
use std::time::{Duration, Instant};

/// WASM import/export ceiling for a tab guest. A Linux-in-WASM kernel has far
/// more imports/exports than an edge function (the unkernel kernel exports
/// ~13k symbols), but the cap stays bounded, not unlimited.
pub const WASM_VM_IMPORT_COUNT_MAX: u32 = 32768;
pub const WASM_VM_EXPORT_COUNT_MAX: u32 = 32768;

/// Runtime API profile for a tab's fetch (server) mode: nano's real WinterTC
/// APIs with the raised WASM ceilings. Eval/dynamic-codegen hardening stays ON
/// (the unkernel loader needs neither); relaxing it would require an explicit
/// future knob.
fn wasm_vm_runtime_options() -> RuntimeApiOptions {
    RuntimeApiOptions {
        wasm_import_count_max: WASM_VM_IMPORT_COUNT_MAX,
        wasm_export_count_max: WASM_VM_EXPORT_COUNT_MAX,
        // eval stays removed (the loader needs none). But `Function` must remain:
        // the unkernel loader and the streams polyfill reference
        // `Function.prototype.apply`, which nano's default hardening breaks by
        // replacing globalThis.Function with a throwing stub. The guest is
        // sandboxed in WASM and speaks over byte streams, so it cannot inject JS
        // into this loader context; allowing Function here is bounded.
        remove_eval: true,
        block_dynamic_codegen: false,
    }
}

/// Default per-tab V8 heap ceiling. Larger than a regular worker's 128 MB
/// because a Linux guest legitimately needs it — the reason tabs are a separate
/// profile rather than a flag on the normal pool.
pub const WASM_VM_HEAP_LIMIT_BYTES_DEFAULT: usize = 512 * 1024 * 1024;
/// Floor for the heap ceiling: must comfortably hold the ~12 MB kernel wasm plus
/// its compile + working set. Below this a boot cannot succeed.
pub const WASM_VM_HEAP_LIMIT_BYTES_MIN: usize = 64 * 1024 * 1024;
/// Default wall-clock budget for a single boot+command run.
pub const BOOT_TIMEOUT_MS_DEFAULT: u64 = 60_000;

/// Floor for an opt-in resident idle tick (`wasm_vm.idle_tick_ms`). Below this the
/// wake rate would approach a busy loop, so a smaller value is rejected. With the
/// per-tick pump capped at `WASM_VM_IDLE_TICK_PUMP_MS`, the worst-case idle duty
/// cycle is `WASM_VM_IDLE_TICK_PUMP_MS / WASM_VM_IDLE_TICK_MS_MIN` per guest.
pub const WASM_VM_IDLE_TICK_MS_MIN: u64 = 100;
/// Hard upper bound on the event-loop pump burst per idle tick. Bounds the CPU an
/// idle guest can take: an idle tick advances background work, it never spins.
pub const WASM_VM_IDLE_TICK_PUMP_MS: u64 = 10;
/// Slack added to the idle-pump watchdog over the pump budget. The idle pump runs
/// its *full* budget by design (it never completes early), and the event loop only
/// checks its wall-clock deadline between pump turns, so a normal pump overshoots
/// the budget by a few ms. The watchdog must sit well above that overshoot or it
/// would spuriously terminate healthy guests; it exists only to break a genuinely
/// runaway synchronous callback (which the between-turn deadline check cannot). At
/// this margin a true hang is terminated within ~`PUMP_MS + SLACK` ms.
pub const WASM_VM_IDLE_PUMP_WATCHDOG_SLACK_MS: u64 = 90;
// The per-tick pump must stay below the minimum tick interval, or an idle guest
// could pump back-to-back with no gap (a busy loop). Enforced at compile time.
const _: () = assert!(WASM_VM_IDLE_TICK_PUMP_MS < WASM_VM_IDLE_TICK_MS_MIN);

/// Message-loop pumps per event-loop turn. Drains queued foreground tasks before
/// the next timer/microtask sweep.
const EVENT_LOOP_PUMP_ITERATIONS: usize = 50;
/// Sleep between event-loop turns when the guest is idle, yielding the CPU.
const EVENT_LOOP_SLEEP_MS: u64 = 1;
/// Slack added to the derived turn bound so the wall-clock deadline, not the
/// bound, is the normal stop; the bound is only a runaway backstop.
const EVENT_LOOP_ITERATION_SLACK: u64 = 1024;

/// How a tab should boot and what it should run.
#[derive(Debug, Clone)]
pub struct WasmVmConfig {
    /// Shell command the booted guest runs, then powers off.
    pub command: String,
    /// Wall-clock budget for the whole boot+command run, in milliseconds.
    pub boot_timeout_ms: u64,
    /// V8 heap ceiling for the tab isolate, in bytes.
    pub heap_limit_bytes: usize,
}

impl Default for WasmVmConfig {
    fn default() -> Self {
        Self {
            command: "echo NANO_GUEST_OK; uname -m".to_string(),
            boot_timeout_ms: BOOT_TIMEOUT_MS_DEFAULT,
            heap_limit_bytes: WASM_VM_HEAP_LIMIT_BYTES_DEFAULT,
        }
    }
}

/// Result of a single tab run.
#[derive(Debug, Clone)]
pub struct WasmVmOutcome {
    /// True if the guest reached power-off within the timeout.
    pub completed: bool,
    /// The guest's serial/console output.
    pub guest_output: String,
    /// JSON of the guest's exit result (contains e.g. `"code":0`), if any.
    pub exit_result_json: String,
    /// Guest-side error text, empty on success.
    pub error: String,
}

impl WasmVmOutcome {
    /// A run succeeded iff it completed, reported no guest error, and exited 0.
    pub fn is_success(&self) -> bool {
        self.completed && self.error.is_empty() && self.exit_result_json.contains("\"code\":0")
    }
}

/// Result of a single `vm.fetch` into a booted guest's HTTP server (server mode).
#[derive(Debug, Clone)]
pub struct WasmVmFetchOutcome {
    /// True if the guest booted, fetch completed, and the guest powered off.
    pub completed: bool,
    /// HTTP status the guest server returned (0 if fetch never connected).
    pub status: u16,
    /// Response body the guest server returned.
    pub body: String,
    /// The guest's serial/console output.
    pub guest_output: String,
    /// Guest- or fetch-side error text, empty on success.
    pub error: String,
}

impl WasmVmFetchOutcome {
    /// Success iff the guest completed with no error and a 2xx status.
    pub fn is_success(&self) -> bool {
        self.completed && self.error.is_empty() && (200..300).contains(&self.status)
    }
}

/// Boot `kernel_wasm` with `bundle_js` (the unkernel loader), run
/// `config.command`, and return its outcome (exec mode).
///
/// `bundle_js` must define `globalThis.createKernel`. `kernel_wasm` is the raw
/// unkernel module. The call owns a fresh isolate for the duration and leaves no
/// per-thread timer state behind.
pub fn run_wasm_vm(
    kernel_wasm: &[u8],
    bundle_js: &str,
    distro_erofs: Option<&[u8]>,
    config: &WasmVmConfig,
) -> Result<WasmVmOutcome> {
    let boot_js = build_exec_boot(&config.command);
    run_boot(kernel_wasm, bundle_js, &boot_js, distro_erofs, config, None, |completed, cs| WasmVmOutcome {
        completed,
        guest_output: read_global_string(cs, "__out"),
        exit_result_json: read_global_string(cs, "__result"),
        error: read_global_string(cs, "__err"),
    })
}

/// Boot the guest, start an HTTP server in it via `server_command`, then issue
/// a single `vm.fetch(url)` and return the response (server mode).
///
/// This is the in-nano proof of unkernel's ingress path. It owns a fresh isolate
/// for the call; a resident-guest pool that reuses one boot across many requests
/// is a later increment built on this.
pub fn run_wasm_vm_fetch(
    kernel_wasm: &[u8],
    bundle_js: &str,
    server_command: &str,
    url: &str,
    distro_erofs: Option<&[u8]>,
    config: &WasmVmConfig,
) -> Result<WasmVmFetchOutcome> {
    crate::assert_precondition!(!server_command.is_empty(), "wasm-vm server command must not be empty");
    crate::assert_precondition!(!url.is_empty(), "tab fetch url must not be empty");
    let boot_js = build_fetch_boot(server_command, url);
    run_boot(kernel_wasm, bundle_js, &boot_js, distro_erofs, config, Some(wasm_vm_runtime_options()), |completed, cs| WasmVmFetchOutcome {
        completed,
        status: read_global_string(cs, "__status").parse().unwrap_or(0),
        body: read_global_string(cs, "__body"),
        guest_output: read_global_string(cs, "__out"),
        error: read_global_string(cs, "__err"),
    })
}

/// Shared boot driver: set up a heap-capped isolate, install the shim + host
/// functions, load the bundle, run `boot_js`, drive the event loop to the
/// deadline, then `collect` the result from globals before teardown.
fn run_boot<T>(
    kernel_wasm: &[u8],
    bundle_js: &str,
    boot_js: &str,
    distro_erofs: Option<&[u8]>,
    config: &WasmVmConfig,
    runtime_opts: Option<RuntimeApiOptions>,
    collect: impl FnOnce(bool, &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>) -> T,
) -> Result<T> {
    crate::assert_precondition!(!kernel_wasm.is_empty(), "tab kernel wasm must not be empty");
    crate::assert_precondition!(!bundle_js.is_empty(), "tab bundle js must not be empty");
    crate::assert_precondition!(!boot_js.is_empty(), "wasm-vm boot script must not be empty");
    crate::assert_precondition!(config.boot_timeout_ms > 0, "wasm-vm boot timeout must be positive");
    crate::assert_precondition!(
        config.heap_limit_bytes >= WASM_VM_HEAP_LIMIT_BYTES_MIN,
        "tab heap limit {} is below the {}-byte floor",
        config.heap_limit_bytes,
        WASM_VM_HEAP_LIMIT_BYTES_MIN
    );

    if !crate::v8::is_initialized() {
        crate::v8::initialize_platform().context("V8 platform init for tab worker")?;
    }
    host::reset_timers();
    net_runtime::reset();

    // Declared before the isolate so it is dropped AFTER it (reverse local drop
    // order): the isolate's near-heap-limit callback holds a pointer into this
    // box, so the box must outlive the isolate. A guest can exhaust the V8 heap;
    // without this callback V8 aborts the whole process (DoS). `tripped()` forces
    // the run to be treated as failed.
    let heap_guard = HeapGuard::new(config.heap_limit_bytes);
    let params = v8::CreateParams::default().heap_limits(0, config.heap_limit_bytes);
    let mut isolate = v8::Isolate::new(params);
    heap_guard.register(&mut isolate);
    // Hard wall-clock backstop: the event loop checks the deadline only between
    // pumps, so a guest wedged inside one pump would never yield. The watchdog
    // terminates execution past the budget (reused CPU-time guard). Dropped at
    // return, which cancels any pending termination.
    let _watchdog = crate::data_plane::CpuTimeoutGuard::new(&mut isolate, config.boot_timeout_ms as u32);

    let scope = std::pin::pin!(v8::HandleScope::new(&mut isolate));
    let mut scope = scope.init();
    let context = v8::Context::new(&scope, Default::default());

    // Fetch (server) mode binds nano's real WinterTC APIs first (Request,
    // Response, Headers, ReadableStream, URL, streams), which vm.fetch needs.
    // The shim below then overrides setTimeout (so the proven event loop drives
    // timers) and adds the gaps bind_all does not cover.
    if let Some(opts) = runtime_opts {
        RuntimeAPIs::bind_all_with(&mut scope, context, &opts);
    }
    bind_host_functions(&mut scope, context);

    let mut cs = v8::ContextScope::new(&mut scope, context);

    inject_kernel_wasm(&mut cs, context, kernel_wasm);
    if let Some(distro) = distro_erofs {
        inject_array_buffer(&mut cs, context, "__distro", distro);
    }
    run_script(&mut cs, "prelude", shim::PRELUDE_JS).context("install tab host shim")?;
    let net_armed = net_runtime::is_armed();
    run_script(&mut cs, "net-arm", &format!("globalThis.__netEnabled={net_armed};"))
        .context("set wasm-vm net flag")?;
    load_bundle(&mut cs, bundle_js)?;
    run_script(&mut cs, "boot", boot_js).context("kick wasm-vm boot")?;

    let platform = v8::V8::get_current_platform();
    let boot_start = Instant::now();
    let deadline = boot_start + Duration::from_millis(config.boot_timeout_ms);
    // A heap-guard trip means the guest hit the V8 ceiling and was terminated;
    // never report it as completed, whatever the done flag says.
    let completed =
        drive_event_loop(&mut cs, &platform, deadline, config.boot_timeout_ms) && !heap_guard.tripped();
    tracing::info!(
        "exec wasm-vm image ran in {} ms ({})",
        boot_start.elapsed().as_millis(),
        if distro_erofs.is_some() { "distro" } else { "base shell" }
    );

    let result = collect(completed, &mut cs);
    host::reset_timers();
    net_runtime::reset();
    Ok(result)
}

/// Per-isolate state for the near-heap-limit guard. Lives in a `Box` the guest
/// owns; the callback holds a raw pointer into it. `tripped` latches true the
/// first time the guard fires and is never cleared, so a guest that ever hit the
/// heap ceiling is always treated as poisoned and recycled — independent of
/// whether the request completed or whether `CpuTimeoutGuard` later cancels its
/// own termination.
pub(super) struct HeapGuard {
    isolate: std::sync::atomic::AtomicPtr<v8::Isolate>,
    limit_bytes: usize,
    tripped: std::sync::atomic::AtomicBool,
}

impl HeapGuard {
    /// Create the guard state before the isolate exists, so callers can declare
    /// it first and let it outlive the isolate (the isolate drops first, and its
    /// near-heap-limit callback holds a pointer into this box).
    pub(super) fn new(limit_bytes: usize) -> Box<Self> {
        Box::new(HeapGuard {
            isolate: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            limit_bytes,
            tripped: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Register the near-heap-limit callback on `isolate`. Terminates the guest
    /// when it approaches the V8 heap ceiling instead of letting V8 abort the
    /// whole process on OOM, and latches `tripped` so the guest is recycled.
    pub(super) fn register(&self, isolate: &mut v8::Isolate) {
        self.isolate
            .store(isolate as *mut v8::Isolate, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: `data` points into this box, which the caller keeps alive past
        // the isolate (declared before it, so dropped after). The callback runs
        // synchronously on this thread during allocation; terminate_execution is
        // idempotent and safe from any thread.
        unsafe extern "C" fn near_limit(
            data: *mut std::ffi::c_void,
            current: usize,
            _initial: usize,
        ) -> usize {
            let st = &*(data as *const HeapGuard);
            st.tripped.store(true, std::sync::atomic::Ordering::SeqCst);
            let iso = st.isolate.load(std::sync::atomic::Ordering::SeqCst);
            if let Some(i) = iso.as_ref() {
                i.terminate_execution();
            }
            // Must return strictly greater than `current`: a value <= current
            // makes V8 abort the whole process. Grant fixed slack while within a
            // bounded overshoot of the configured limit; past that, only a small
            // step (still > current, no abort). terminate_execution halts the
            // guest within a few safepoints, and the latched `tripped` flag
            // guarantees the guest is recycled regardless.
            const SLACK_BYTES: usize = 16 * 1024 * 1024;
            const MAX_OVERSHOOT_BYTES: usize = 64 * 1024 * 1024;
            const SMALL_STEP_BYTES: usize = 1024 * 1024;
            if current < st.limit_bytes + MAX_OVERSHOOT_BYTES {
                current + SLACK_BYTES
            } else {
                current + SMALL_STEP_BYTES
            }
        }
        let data = self as *const HeapGuard as *mut std::ffi::c_void;
        isolate.add_near_heap_limit_callback(near_limit, data);
    }

    /// True once the heap guard has fired for this isolate (latched).
    pub(super) fn tripped(&self) -> bool {
        self.tripped.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Bind the five `__`-prefixed host functions onto the global object.
fn bind_host_functions(
    scope: &mut v8::PinnedRef<v8::HandleScope<()>>,
    context: v8::Local<v8::Context>,
) {
    bind_fn(scope, context, "__perfNow", host::perf_now);
    bind_fn(scope, context, "__getRandom", host::get_random_values);
    bind_fn(scope, context, "__log", host::host_log);
    bind_fn(scope, context, "__setTimeout", host::set_timeout);
    bind_fn(scope, context, "__clearTimeout", host::clear_timeout);
    bind_fn(scope, context, "__netConnect", host::net_connect);
    bind_fn(scope, context, "__netWrite", host::net_write);
    bind_fn(scope, context, "__netBuffered", host::net_buffered);
    bind_fn(scope, context, "__netEnd", host::net_end);
    bind_fn(scope, context, "__netDestroy", host::net_destroy);
    bind_fn(scope, context, "__netLookup", host::net_lookup);
    bind_fn(scope, context, "__netUdpOpen", host::net_udp_open);
    bind_fn(scope, context, "__netUdpSend", host::net_udp_send);
    bind_fn(scope, context, "__netUdpClose", host::net_udp_close);
}

/// Bind one Rust callback as a global function named `name`.
fn bind_fn(
    scope: &mut v8::PinnedRef<v8::HandleScope<()>>,
    context: v8::Local<v8::Context>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
) {
    let global = context.global(scope);
    let mut cs = v8::ContextScope::new(scope, context);
    if let Some(f) = v8::Function::new(&mut cs, cb) {
        if let Some(key) = v8::String::new(&mut cs, name) {
            global.set(&mut cs, key.into(), f.into());
        }
    }
}

/// Inject the kernel wasm as a global `__wasm` ArrayBuffer the boot script reads.
fn inject_kernel_wasm(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    context: v8::Local<v8::Context>,
    wasm: &[u8],
) {
    inject_array_buffer(cs, context, "__wasm", wasm);
}

/// Inject `bytes` as a global ArrayBuffer named `name`, copying through the
/// backing store so no intermediate JS string (or base64) is needed. Used for
/// the kernel wasm and for a request body handed to the resident guest.
pub(super) fn inject_array_buffer(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    context: v8::Local<v8::Context>,
    name: &str,
    bytes: &[u8],
) {
    let nested = std::pin::pin!(v8::HandleScope::new(&mut *cs));
    let nested = nested.init();
    // Adopt one owned copy as the backing store (a single bulk memcpy) instead of
    // filling a V8-allocated buffer cell by cell — a ~60 MB distro erofs is 60M
    // cell writes the old way. Ownership stays per-isolate on purpose: the guest
    // is untrusted and a JS ArrayBuffer is writable, so sharing one store across
    // tenant isolates would let one guest corrupt another's kernel/distro bytes.
    let store = v8::ArrayBuffer::new_backing_store_from_vec(bytes.to_vec()).make_shared();
    let buffer = v8::ArrayBuffer::with_backing_store(&nested, &store);
    let global = context.global(&nested);
    if let Some(key) = v8::String::new(&nested, name) {
        global.set(&nested, key.into(), buffer.into());
    }
}

/// Load the unkernel loader bundle, surfacing any throw it raises.
fn load_bundle(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    bundle_js: &str,
) -> Result<()> {
    let wrapped = format!(
        "globalThis.__bundleErr='';\ntry {{\n{bundle_js}\n}} catch (e) {{ globalThis.__bundleErr = String((e && e.stack) || e); }}\n'bundle-done'"
    );
    run_script(cs, "bundle", &wrapped).context("run unkernel bundle")?;
    let bundle_err = read_global_string(cs, "__bundleErr");
    if !bundle_err.is_empty() {
        return Err(anyhow!("unkernel bundle threw: {bundle_err}"));
    }
    let has_create_kernel = run_script(cs, "check", "typeof globalThis.createKernel")?;
    if has_create_kernel != "function" {
        return Err(anyhow!("unkernel bundle did not define createKernel"));
    }
    Ok(())
}

/// Wrap a run-once boot `body` in the standard async envelope: reset the result
/// globals, create the kernel, install the console sink into `__out`, run `body`
/// (with `vm` and `dec` in scope), trap errors into `__err`, and flip `__done`.
/// `extra_globals` is the per-mode reset appended after the common three (e.g.
/// `__result`, or `__status`/`__body`).
///
/// The resident boot (resident.rs) is deliberately *not* built through this: it
/// keeps the vm on `__vm`, signals `__vmReady` instead of `__done`, and never
/// powers off, so sharing an envelope would only add leaky parameters.
fn wrap_run_once_boot(extra_globals: &str, body: &str, label: &str) -> String {
    format!(
        r#"
        globalThis.__done = false; globalThis.__out = ''; globalThis.__err = '';{extra_globals}
        (async () => {{
          try {{
            const vm = await globalThis.createKernel(globalThis.__kernelOpts());
            const dec = new TextDecoder();
            vm.onOutput((b) => {{ globalThis.__out += dec.decode(b); }});
{body}
          }} catch (e) {{ globalThis.__err = String((e && e.stack) || e); }}
          globalThis.__done = true;
        }})();
        '{label}'
    "#
    )
}

/// Build the exec-mode boot script: run the command to completion, power off,
/// and record the exit result.
fn build_exec_boot(command: &str) -> String {
    let command_js = command.replace('\\', "\\\\").replace('"', "\\\"");
    let body = format!(
        r#"            vm.write("{command_js}; poweroff\n");
            const r = await vm.exited;
            globalThis.__result = JSON.stringify(r);"#
    );
    wrap_run_once_boot(" globalThis.__result = '';", &body, "boot-kicked")
}

/// Build the server-mode boot script: start a guest HTTP server via
/// `server_command`, retry `vm.fetch(url)` until the listener is up, record
/// status + body, then power off.
fn build_fetch_boot(server_command: &str, url: &str) -> String {
    let command_js = server_command.replace('\\', "\\\\").replace('"', "\\\"");
    let url_js = url.replace('\\', "\\\\").replace('"', "\\\"");
    let body = format!(
        r#"            vm.write("{command_js}\n");
            let resp = null, lastErr = '';
            for (let i = 0; i < 50; i++) {{
              try {{
                const ac = new globalThis.AbortController();
                resp = await vm.fetch("{url_js}", {{ method: "GET", signal: ac.signal }});
                break;
              }}
              catch (e) {{ lastErr = String((e && e.stack) || e); await new Promise((r) => globalThis.setTimeout(r, 100)); }}
            }}
            if (resp) {{
              globalThis.__status = String(resp.status);
              // resp.body is coerced to a string by unkernel; read the real bytes
              // via arrayBuffer() (a streaming body drains correctly there).
              if (typeof resp.arrayBuffer === 'function') {{
                const ab = await resp.arrayBuffer();
                globalThis.__body = new TextDecoder().decode(ab);
              }} else if (typeof resp.text === 'function') {{
                globalThis.__body = await resp.text();
              }} else {{
                globalThis.__body = String(resp.body);
              }}
            }}
            else {{ globalThis.__err = 'vm.fetch never connected: ' + lastErr; }}
            vm.write("poweroff\n");
            await vm.exited;"#
    );
    wrap_run_once_boot(
        " globalThis.__status = ''; globalThis.__body = '';",
        &body,
        "fetch-boot-kicked",
    )
}

/// Drive timers + message loop + microtasks until the guest signals `__done` or
/// the deadline passes. Returns whether the guest completed.
fn drive_event_loop(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    platform: &v8::SharedRef<v8::Platform>,
    deadline: Instant,
    boot_timeout_ms: u64,
) -> bool {
    drive_event_loop_until(cs, platform, deadline, boot_timeout_ms, "__done")
}

/// Drive timers + message loop + microtasks until the global `done_flag` is true
/// or the deadline passes. Returns the flag's final value. `budget_ms` only sizes
/// the runaway iteration backstop; the wall-clock deadline is the real stop.
pub(super) fn drive_event_loop_until(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    platform: &v8::SharedRef<v8::Platform>,
    deadline: Instant,
    budget_ms: u64,
    done_flag: &str,
) -> bool {
    crate::assert_precondition!(!done_flag.is_empty(), "tab event loop done flag must be named");
    let iterations_max = budget_ms / EVENT_LOOP_SLEEP_MS + EVENT_LOOP_ITERATION_SLACK;
    let mut iterations: u64 = 0;
    while Instant::now() < deadline {
        crate::assert_invariant!(
            iterations < iterations_max,
            "tab event loop exceeded its iteration bound"
        );
        iterations += 1;

        host::fire_due_timers(cs);
        net_runtime::drain(cs);
        for _ in 0..EVENT_LOOP_PUMP_ITERATIONS {
            let isolate: &v8::Isolate = &**cs;
            v8::Platform::pump_message_loop(platform, isolate, false);
        }
        cs.perform_microtask_checkpoint();
        if get_global_bool(cs, done_flag) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(EVENT_LOOP_SLEEP_MS));
    }
    get_global_bool(cs, done_flag)
}

/// Compile and run `code` in a nested scope; return its result as a string.
fn run_script(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    label: &str,
    code: &str,
) -> Result<String> {
    let nested = std::pin::pin!(v8::HandleScope::new(&mut *cs));
    let nested = nested.init();
    let src = v8::String::new(&nested, code)
        .ok_or_else(|| anyhow!("tab script '{label}': could not allocate source string"))?;
    let script = v8::Script::compile(&nested, src, None)
        .ok_or_else(|| anyhow!("tab script '{label}': compilation failed"))?;
    let value = script
        .run(&nested)
        .ok_or_else(|| anyhow!("tab script '{label}': execution threw"))?;
    let string = value
        .to_string(&nested)
        .ok_or_else(|| anyhow!("tab script '{label}': result not stringifiable"))?;
    Ok(string.to_rust_string_lossy(&nested))
}

/// Read a global string property, returning "" if unset or non-string.
fn read_global_string(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    name: &str,
) -> String {
    let context = cs.get_current_context();
    let global = context.global(&**cs);
    let Some(key) = v8::String::new(&**cs, name) else {
        return String::new();
    };
    match global.get(&**cs, key.into()) {
        Some(v) => v
            .to_string(&**cs)
            .map(|s| s.to_rust_string_lossy(&**cs))
            .unwrap_or_default(),
        None => String::new(),
    }
}

/// Read a global boolean property, returning false if unset.
fn get_global_bool(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    name: &str,
) -> bool {
    let context = cs.get_current_context();
    let global = context.global(&**cs);
    let Some(key) = v8::String::new(&**cs, name) else {
        return false;
    };
    global
        .get(&**cs, key.into())
        .map(|v| v.boolean_value(&**cs))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Guards the shared run-once envelope (wrap_run_once_boot): both modes must
    // still create the kernel, sink output to __out, set their result globals,
    // and flip __done, with the right label.
    #[test]
    fn exec_boot_has_envelope_and_body() {
        let js = build_exec_boot("echo hi");
        for needle in [
            "globalThis.__done = false",
            "globalThis.__result = ''",
            "globalThis.createKernel(",
            "vm.onOutput(",
            r#"vm.write("echo hi; poweroff\n")"#,
            "globalThis.__result = JSON.stringify(r)",
            "globalThis.__done = true",
            "'boot-kicked'",
        ] {
            assert!(js.contains(needle), "exec boot missing {needle:?}:\n{js}");
        }
    }

    #[test]
    fn fetch_boot_has_envelope_and_body() {
        let js = build_fetch_boot("start-server", "http://localhost:8080/");
        for needle in [
            "globalThis.__done = false",
            "globalThis.__status = ''; globalThis.__body = ''",
            "globalThis.createKernel(",
            r#"vm.write("start-server\n")"#,
            r#"vm.fetch("http://localhost:8080/""#,
            r#"vm.write("poweroff\n")"#,
            "globalThis.__done = true",
            "'fetch-boot-kicked'",
        ] {
            assert!(js.contains(needle), "fetch boot missing {needle:?}:\n{js}");
        }
    }
}
