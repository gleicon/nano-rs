//! ResidentGuest — a tab guest that boots once and answers many requests.
//!
//! Exec mode (`run_wasm_vm`) boots a fresh guest per request: correct, but a whole
//! Linux boot (~seconds) per call. Server mode keeps one booted guest resident on
//! a worker thread and turns each incoming nano request into a single
//! `vm.fetch(url)` against the guest's in-VM HTTP server (the unmodified `:port`
//! binding proven by `run_wasm_vm_fetch`).
//!
//! The isolate is `!Send`, so a `ResidentGuest` lives for its whole life on the
//! one thread that created it (the pool worker thread). The V8 `Context` is held
//! as a `Global` and re-entered with a fresh `HandleScope` per request; the guest
//! `vm` itself is kept on the JS side as `globalThis.__vm`.
//!
//! Execution model: the guest only advances while nano pumps its event loop, and
//! nano pumps only while servicing a `fetch`. Between requests the guest is frozen
//! and burns no CPU — the right trade for a request/response server and for
//! nano's many-tenant footprint. A guest that needs to make progress between
//! requests is out of scope for this mode.

use crate::runtime::apis::RuntimeAPIs;
use crate::worker::wasm_vm::shim;
use crate::worker::wasm_vm::{WasmVmConfig, WASM_VM_HEAP_LIMIT_BYTES_MIN};
use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use std::time::{Duration, Instant};

/// Default idle ceiling: a resident guest untouched this long is torn down.
pub const WASM_VM_IDLE_TIMEOUT_SECS_DEFAULT: u64 = 300;
/// Default absolute age ceiling: a guest older than this is recycled regardless
/// of traffic, bounding the blast radius of any accumulated guest-side state.
pub const WASM_VM_MAX_LIFETIME_SECS_DEFAULT: u64 = 3600;
/// Default request ceiling: a guest is recycled after serving this many requests.
pub const WASM_VM_MAX_REQUESTS_DEFAULT: u64 = 10_000;

/// Retry attempts for the first `vm.fetch` while the guest server is still
/// binding its socket. Bounded so a dead server fails fast, not forever.
const RESIDENT_FETCH_RETRY_MAX: u32 = 50;

/// Cap on the guest response body copied back to the host. The body is read into
/// a host `Vec` (not the V8 heap, so the heap-limit guard does not bound it), so
/// an untrusted guest's oversized response is truncated here to bound host memory.
const WASM_VM_RESP_BODY_BYTES_MAX: usize = 32 * 1024 * 1024;

/// Upper bound on an encoded snapshot read out of the guest. A snapshot grows with
/// the guest's `memoryMiB` and resident set; this bounds the host copy for a 2 GiB
/// guest with headroom. Our own encode is the source, so this is a sanity cap.
const WASM_VM_SNAPSHOT_BYTES_MAX: usize = 1024 * 1024 * 1024;

/// Cap on the guest console buffer (`__out`) kept in the isolate, in UTF-16 code
/// units. A resident guest can print to its console indefinitely; without a cap
/// `__out` grows unbounded for the guest's whole life. Only the most recent
/// bytes are retained — enough to inspect, bounded against a chatty guest.
const WASM_VM_CONSOLE_TAIL_UNITS_MAX: usize = 64 * 1024;

/// Cap on the console *stream* buffer (`__outStream`) that a live console attach
/// drains. Between drains a chatty guest could fill it unbounded; once it exceeds
/// this the oldest units are dropped (a streamed console may lose a burst, never
/// the isolate's memory). In UTF-16 code units.
const WASM_VM_CONSOLE_STREAM_UNITS_MAX: usize = 256 * 1024;

/// Milliseconds the worker pumps the guest per attached console tick so buffered
/// console output flushes to `onOutput`. Bounded: a burst, not a busy spin.
pub const WASM_VM_CONSOLE_PUMP_MS: u64 = 50;

/// Lifecycle bounds for a resident guest. Any bound hit recycles the guest
/// (power off, re-boot) before the next request is served.
#[derive(Debug, Clone)]
pub struct WasmVmLifetime {
    pub idle_timeout_secs: u64,
    pub max_lifetime_secs: u64,
    pub max_requests: u64,
}

impl Default for WasmVmLifetime {
    fn default() -> Self {
        Self {
            idle_timeout_secs: WASM_VM_IDLE_TIMEOUT_SECS_DEFAULT,
            max_lifetime_secs: WASM_VM_MAX_LIFETIME_SECS_DEFAULT,
            max_requests: WASM_VM_MAX_REQUESTS_DEFAULT,
        }
    }
}

/// Result of one request served by a resident guest.
#[derive(Debug, Clone)]
pub struct WasmVmRequestOutcome {
    /// True if the fetch resolved and the guest signalled completion in time.
    pub completed: bool,
    /// HTTP status from the guest server (0 if the fetch never connected).
    pub status: u16,
    /// Response headers the guest server returned.
    pub headers: Vec<(String, String)>,
    /// Raw response body bytes (binary-safe).
    pub body: Vec<u8>,
    /// Guest- or fetch-side error text, empty on success.
    pub error: String,
}

impl WasmVmRequestOutcome {
    /// Success iff the fetch completed with no error and a non-zero status.
    pub fn is_success(&self) -> bool {
        self.completed && self.error.is_empty() && self.status != 0
    }
}

/// Request shape handed to the guest. Method/url/headers travel as JSON (parsed
/// guest-side); a body, if any, is injected separately as an ArrayBuffer so
/// binary payloads survive without base64.
#[derive(Serialize)]
struct WireRequest<'a> {
    method: &'a str,
    url: String,
    headers: Vec<(String, String)>,
    has_body: bool,
}

/// A booted guest resident on this thread, ready to serve `fetch` requests.
pub struct ResidentGuest {
    isolate: v8::OwnedIsolate,
    context: v8::Global<v8::Context>,
    booted_at: Instant,
    last_active: Instant,
    requests_served: u64,
    boot_timeout_ms: u64,
    // Declared after `isolate` so it is dropped after it: the isolate holds a
    // near-heap-limit callback with a raw pointer into this box.
    heap_guard: Box<super::HeapGuard>,
}

impl ResidentGuest {
    /// Boot a guest, run `server_command` to start its HTTP server, and return
    /// the resident guest once the kernel is created. Server-socket readiness is
    /// handled lazily by the first `fetch`'s retry loop, not here.
    pub fn boot(
        kernel_wasm: &[u8],
        bundle_js: &str,
        server_command: &str,
        distro_erofs: Option<&[u8]>,
        config: &WasmVmConfig,
    ) -> Result<Self> {
        Self::boot_inner(kernel_wasm, bundle_js, server_command, distro_erofs, None, config)
    }

    /// Boot restoring from a previously-captured snapshot (see [`Self::snapshot`]),
    /// skipping cold start. The snapshot's kernel fingerprint and distro identity
    /// must match `kernel_wasm`/`distro_erofs`, or `createKernel` rejects. The
    /// `server_command` is still written after restore (a no-op if its process is
    /// already captured), so the caller passes the same command as the original boot.
    pub fn boot_with_restore(
        kernel_wasm: &[u8],
        bundle_js: &str,
        server_command: &str,
        distro_erofs: Option<&[u8]>,
        restore: &[u8],
        config: &WasmVmConfig,
    ) -> Result<Self> {
        crate::assert_precondition!(!restore.is_empty(), "restore snapshot must not be empty");
        Self::boot_inner(kernel_wasm, bundle_js, server_command, distro_erofs, Some(restore), config)
    }

    fn boot_inner(
        kernel_wasm: &[u8],
        bundle_js: &str,
        server_command: &str,
        distro_erofs: Option<&[u8]>,
        restore: Option<&[u8]>,
        config: &WasmVmConfig,
    ) -> Result<Self> {
        crate::assert_precondition!(!kernel_wasm.is_empty(), "resident kernel wasm must not be empty");
        crate::assert_precondition!(!bundle_js.is_empty(), "resident bundle js must not be empty");
        crate::assert_precondition!(!server_command.is_empty(), "resident server command must not be empty");
        crate::assert_precondition!(config.boot_timeout_ms > 0, "resident boot timeout must be positive");
        crate::assert_precondition!(
            config.heap_limit_bytes >= WASM_VM_HEAP_LIMIT_BYTES_MIN,
            "resident heap limit {} below floor {}",
            config.heap_limit_bytes,
            WASM_VM_HEAP_LIMIT_BYTES_MIN
        );

        if !crate::v8::is_initialized() {
            crate::v8::initialize_platform().context("V8 platform init for resident wasm-vm")?;
        }
        super::host::reset_timers();
        super::net_runtime::reset();

        // Declared before the isolate so it outlives it (the isolate's
        // near-heap-limit callback holds a pointer into this box); also keeps the
        // early-return `?` paths below sound. Terminates the guest on heap
        // exhaustion instead of letting V8 abort the process.
        let heap_guard = super::HeapGuard::new(config.heap_limit_bytes);
        let params = v8::CreateParams::default().heap_limits(0, config.heap_limit_bytes);
        let mut isolate = v8::Isolate::new(params);
        heap_guard.register(&mut isolate);

        // Total image boot time (kernel create + guest init to ready), logged for
        // monitoring/benchmarking.
        let boot_start = Instant::now();
        let context_global = {
            // Wall-clock backstop for a guest that wedges inside a pump during boot.
            let _watchdog =
                crate::data_plane::CpuTimeoutGuard::new(&mut isolate, config.boot_timeout_ms as u32);
            Self::boot_context(
                &mut isolate,
                kernel_wasm,
                bundle_js,
                server_command,
                distro_erofs,
                restore,
                config,
            )?
        };
        if heap_guard.tripped() {
            return Err(anyhow::anyhow!("resident guest hit the V8 heap limit during boot"));
        }
        let boot_ms = boot_start.elapsed().as_millis();
        let how = match (restore.is_some(), distro_erofs.is_some()) {
            (true, _) => "restored",
            (false, true) => "distro",
            (false, false) => "base shell",
        };
        tracing::info!("resident wasm-vm image ready in {} ms ({})", boot_ms, how);

        let now = Instant::now();
        Ok(Self {
            isolate,
            context: context_global,
            booted_at: now,
            last_active: now,
            requests_served: 0,
            boot_timeout_ms: config.boot_timeout_ms,
            heap_guard,
        })
    }

    /// Build the context, bind APIs, load the bundle, run the boot script, and
    /// drive the loop until the kernel is created. Returns the context as a
    /// `Global` to re-enter per request.
    fn boot_context(
        isolate: &mut v8::OwnedIsolate,
        kernel_wasm: &[u8],
        bundle_js: &str,
        server_command: &str,
        distro_erofs: Option<&[u8]>,
        restore: Option<&[u8]>,
        config: &WasmVmConfig,
    ) -> Result<v8::Global<v8::Context>> {
        let scope = std::pin::pin!(v8::HandleScope::new(isolate));
        let mut scope = scope.init();
        let context = v8::Context::new(&scope, Default::default());

        RuntimeAPIs::bind_all_with(&mut scope, context, &super::wasm_vm_runtime_options());
        super::bind_host_functions(&mut scope, context);

        {
            let mut cs = v8::ContextScope::new(&mut scope, context);
            super::inject_kernel_wasm(&mut cs, context, kernel_wasm);
            if let Some(distro) = distro_erofs {
                super::inject_array_buffer(&mut cs, context, "__distro", distro);
            }
            if let Some(snapshot) = restore {
                super::inject_array_buffer(&mut cs, context, "__restore", snapshot);
            }
            super::run_script(&mut cs, "prelude", shim::PRELUDE_JS).context("install tab host shim")?;
            // Enable the guest network backend only when this worker armed a policy.
            let net_armed = super::net_runtime::is_armed();
            super::run_script(&mut cs, "net-arm", &format!("globalThis.__netEnabled={net_armed};"))
                .context("set wasm-vm net flag")?;
            super::load_bundle(&mut cs, bundle_js)?;
            super::run_script(&mut cs, "resident-boot", &build_resident_boot(server_command))
                .context("kick resident wasm-vm boot")?;

            let platform = v8::V8::get_current_platform();
            let deadline = Instant::now() + Duration::from_millis(config.boot_timeout_ms);
            let ready = super::drive_event_loop_until(
                &mut cs,
                &platform,
                deadline,
                config.boot_timeout_ms,
                "__vmReady",
            );
            if !ready {
                let err = super::read_global_string(&mut cs, "__err");
                return Err(anyhow!(
                    "resident guest did not reach vm-ready in {} ms: {}",
                    config.boot_timeout_ms,
                    if err.is_empty() { "timeout" } else { &err }
                ));
            }
        }

        Ok(v8::Global::new(&scope, context))
    }

    /// Serve one request against the resident guest's HTTP server.
    ///
    /// `method`/`url`/`headers` describe the request; `body` is its raw bytes, if
    /// any. The call re-enters the stored context, issues a single `vm.fetch`, and
    /// drives the event loop until it resolves or `boot_timeout_ms` elapses.
    pub fn fetch(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> WasmVmRequestOutcome {
        crate::assert_precondition!(!method.is_empty(), "resident fetch method must not be empty");
        crate::assert_precondition!(!url.is_empty(), "resident fetch url must not be empty");

        let wire = WireRequest {
            method,
            url: url.to_string(),
            headers: headers.to_vec(),
            has_body: body.is_some(),
        };
        let wire_json = match serde_json::to_string(&wire) {
            Ok(j) => j,
            Err(e) => return request_error(format!("encode request: {e}")),
        };

        let boot_timeout_ms = self.boot_timeout_ms;
        // Wall-clock backstop per request: terminate a guest that wedges inside a
        // pump (the event loop only checks the deadline between pumps). Dropped at
        // return, cancelling any pending termination before the next request.
        let _watchdog =
            crate::data_plane::CpuTimeoutGuard::new(&mut self.isolate, boot_timeout_ms as u32);
        let outcome = {
            let scope = std::pin::pin!(v8::HandleScope::new(&mut self.isolate));
            let mut scope = scope.init();
            let context = v8::Local::new(&scope, &self.context);
            let mut cs = v8::ContextScope::new(&mut scope, context);

            set_global_string(&mut cs, context, "__reqJson", &wire_json);
            match body {
                Some(bytes) => super::inject_array_buffer(&mut cs, context, "__reqBody", bytes),
                None => super::inject_array_buffer(&mut cs, context, "__reqBody", &[]),
            }

            if let Err(e) = super::run_script(&mut cs, "resident-fetch", &build_resident_fetch()) {
                return request_error(format!("dispatch fetch: {e}"));
            }

            let platform = v8::V8::get_current_platform();
            let deadline = Instant::now() + Duration::from_millis(boot_timeout_ms);
            let completed = super::drive_event_loop_until(
                &mut cs,
                &platform,
                deadline,
                boot_timeout_ms,
                "__reqDone",
            );
            collect_request(&mut cs, context, completed)
        };
        // If the heap guard fired this request, the guest was terminated and is
        // poisoned: report the request as not completed so the pool drops the
        // guest, regardless of what __reqDone / the done flag said.
        let outcome = if self.heap_guard.tripped() {
            request_error("resident guest hit the V8 heap limit".to_string())
        } else {
            outcome
        };
        self.last_active = Instant::now();
        self.requests_served += 1;
        outcome
    }

    /// True if any lifetime bound is now exceeded and the guest should recycle.
    pub fn is_expired(&self, limits: &WasmVmLifetime) -> bool {
        let age = self.booted_at.elapsed().as_secs();
        let idle = self.last_active.elapsed().as_secs();
        self.requests_served >= limits.max_requests
            || age >= limits.max_lifetime_secs
            || idle >= limits.idle_timeout_secs
    }

    pub fn requests_served(&self) -> u64 {
        self.requests_served
    }

    /// Read the guest console tail (`__out`, capped to `WASM_VM_CONSOLE_TAIL_UNITS_MAX`).
    /// Read-only: it does not feed the guest. A console *bridge* that also writes
    /// stdin must go through an authenticated operator path, never request input.
    pub fn console_tail(&mut self) -> String {
        let scope = std::pin::pin!(v8::HandleScope::new(&mut self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &self.context);
        let mut cs = v8::ContextScope::new(&mut scope, context);
        super::read_global_string(&mut cs, "__out")
    }

    /// Pump the guest for a short burst so buffered console output flushes, then
    /// drain and clear the console stream buffer, returning the new bytes.
    ///
    /// Used only while a console is attached — it advances an otherwise-idle guest,
    /// so it is never called on the request path. Read-only: no guest stdin.
    pub fn pump_and_drain_console(&mut self, pump_ms: u64) -> String {
        crate::assert_precondition!(pump_ms > 0, "console pump budget must be positive");
        let scope = std::pin::pin!(v8::HandleScope::new(&mut self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &self.context);
        let mut cs = v8::ContextScope::new(&mut scope, context);

        // Pump to a short deadline with a flag that never trips, so the loop runs
        // the whole budget and lets onOutput fire, then returns.
        let platform = v8::V8::get_current_platform();
        let deadline = Instant::now() + Duration::from_millis(pump_ms);
        super::drive_event_loop_until(&mut cs, &platform, deadline, pump_ms, "__neverDone");

        super::run_script(
            &mut cs,
            "console-drain",
            "(() => { const s = globalThis.__outStream || ''; globalThis.__outStream = ''; return s; })()",
        )
        .unwrap_or_default()
    }

    /// Advance an idle resident guest with a short, watchdog-protected pump when no
    /// console is attached (the opt-in idle tick). Returns whether the guest is
    /// still healthy; `false` means it was poisoned — the CPU watchdog terminated a
    /// callback that overran the burst, or the heap guard tripped — and the caller
    /// must recycle it.
    ///
    /// Unlike `pump_and_drain_console` (operator-attended, transient), this runs
    /// continuously and unattended, so it carries the same CPU watchdog + heap-
    /// poison check as the request path rather than pumping bare. Console output is
    /// discarded (nobody is attached); `last_active` is deliberately left untouched
    /// so a request-idle guest still idle-times-out.
    pub fn idle_pump(&mut self, pump_ms: u64) -> bool {
        crate::assert_precondition!(pump_ms > 0, "idle pump budget must be positive");
        let watchdog = crate::data_plane::CpuTimeoutGuard::new(
            &mut self.isolate,
            (pump_ms + super::WASM_VM_IDLE_PUMP_WATCHDOG_SLACK_MS) as u32,
        );
        {
            let scope = std::pin::pin!(v8::HandleScope::new(&mut self.isolate));
            let mut scope = scope.init();
            let context = v8::Local::new(&scope, &self.context);
            let mut cs = v8::ContextScope::new(&mut scope, context);
            let platform = v8::V8::get_current_platform();
            let deadline = Instant::now() + Duration::from_millis(pump_ms);
            super::drive_event_loop_until(&mut cs, &platform, deadline, pump_ms, "__neverDone");
        }
        // Read the watchdog before it drops (Drop cancels any pending termination).
        !watchdog.is_terminated() && !self.heap_guard.tripped()
    }

    /// Feed `bytes` to the guest's console stdin (`vm.write`). Root-equivalent —
    /// the caller must have authorized an operator with write access. Bytes are
    /// injected as an ArrayBuffer and decoded guest-side, so arbitrary input
    /// (including non-UTF-8) is never interpolated into the script source.
    pub fn write_stdin(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let scope = std::pin::pin!(v8::HandleScope::new(&mut self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &self.context);
        let mut cs = v8::ContextScope::new(&mut scope, context);
        super::inject_array_buffer(&mut cs, context, "__stdin", bytes);
        let _ = super::run_script(
            &mut cs,
            "console-write",
            "(() => { try { if (globalThis.__vm && globalThis.__stdin) globalThis.__vm.write(new TextDecoder().decode(globalThis.__stdin)); } catch (_) {} return ''; })()",
        );
    }

    /// Encode a snapshot of the guest, returning the bytes to persist and restore
    /// later with [`Self::boot_with_restore`]. With `stop` the guest is stopped
    /// after the copy (the caller then drops it); without `stop` the copy is taken
    /// and the guest runs on, so a resident server keeps serving. The snapshot is
    /// the guest memory (plus a few host values); an idle base shell is tens of
    /// MiB. Driven under the boot watchdog, since encoding a large guest can take a
    /// moment.
    pub fn snapshot(&mut self, stop: bool) -> Result<Vec<u8>> {
        let budget_ms = self.boot_timeout_ms;
        let _watchdog = crate::data_plane::CpuTimeoutGuard::new(&mut self.isolate, budget_ms as u32);
        let scope = std::pin::pin!(v8::HandleScope::new(&mut self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &self.context);
        let mut cs = v8::ContextScope::new(&mut scope, context);
        let script = format!(
            r#"
            globalThis.__snapDone = false; globalThis.__snapErr = ''; globalThis.__snap = new Uint8Array(0);
            (async () => {{
              try {{ globalThis.__snap = globalThis.encodeSnapshot(await globalThis.__vm.snapshot({{ stop: {stop} }})); }}
              catch (e) {{ globalThis.__snapErr = String((e && e.stack) || e); }}
              globalThis.__snapDone = true;
            }})();
            'snapshot-kicked'
        "#
        );
        super::run_script(&mut cs, "snapshot", &script).context("kick resident snapshot")?;
        let platform = v8::V8::get_current_platform();
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        let done = super::drive_event_loop_until(&mut cs, &platform, deadline, budget_ms, "__snapDone");
        if !done {
            return Err(anyhow!("snapshot did not complete in {} ms", budget_ms));
        }
        let err = super::read_global_string(&mut cs, "__snapErr");
        if !err.is_empty() {
            return Err(anyhow!("snapshot failed: {err}"));
        }
        let bytes = read_global_bytes_unbounded(&mut cs, context, "__snap");
        crate::assert_postcondition!(!bytes.is_empty(), "snapshot produced no bytes");
        Ok(bytes)
    }

    /// Ask the guest to power off and pump briefly so it can act on it. Best
    /// effort: a wedged guest is still dropped when this `ResidentGuest` is.
    pub fn poweroff(&mut self, pump_ms: u64) {
        let scope = std::pin::pin!(v8::HandleScope::new(&mut self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &self.context);
        let mut cs = v8::ContextScope::new(&mut scope, context);
        let _ = super::run_script(
            &mut cs,
            "console-poweroff",
            "(() => { try { if (globalThis.__vm) globalThis.__vm.write('poweroff\\n'); } catch (_) {} return ''; })()",
        );
        if pump_ms > 0 {
            let platform = v8::V8::get_current_platform();
            let deadline = Instant::now() + Duration::from_millis(pump_ms);
            super::drive_event_loop_until(&mut cs, &platform, deadline, pump_ms, "__neverDone");
        }
    }
}

/// Read the request globals the fetch script set and assemble the outcome.
fn collect_request(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    context: v8::Local<v8::Context>,
    completed: bool,
) -> WasmVmRequestOutcome {
    let status = super::read_global_string(cs, "__reqStatus").parse().unwrap_or(0);
    let error = super::read_global_string(cs, "__reqErr");
    let headers = parse_header_pairs(&super::read_global_string(cs, "__reqHeaders"));
    // Response body is a distinct global from the injected request body, so an
    // in-flight request can never read a payload that aliases its own input.
    let body = read_global_bytes(cs, context, "__respBody");
    WasmVmRequestOutcome { completed, status, headers, body, error }
}

/// An outcome representing a host-side failure before/around the fetch.
fn request_error(message: String) -> WasmVmRequestOutcome {
    WasmVmRequestOutcome {
        completed: false,
        status: 0,
        headers: Vec::new(),
        body: Vec::new(),
        error: message,
    }
}

/// Parse the `[["name","value"], ...]` header pairs the fetch script serialized.
/// An array of pairs (not a map) preserves duplicate header names — notably
/// multiple `set-cookie` values, which a map would collapse. A malformed or empty
/// value yields no headers rather than an error — the body still returns.
fn parse_header_pairs(json: &str) -> Vec<(String, String)> {
    if json.is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<(String, String)>>(json).unwrap_or_default()
}

/// Set a global string property named `name` to `value`.
fn set_global_string(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    context: v8::Local<v8::Context>,
    name: &str,
    value: &str,
) {
    let nested = std::pin::pin!(v8::HandleScope::new(&mut *cs));
    let nested = nested.init();
    let global = context.global(&nested);
    let (Some(key), Some(val)) = (v8::String::new(&nested, name), v8::String::new(&nested, value))
    else {
        return;
    };
    global.set(&nested, key.into(), val.into());
}

/// Read a global `Uint8Array` named `name` as raw bytes, copying out of its
/// backing store. Returns empty if the global is unset or not a byte array.
fn read_global_bytes(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    context: v8::Local<v8::Context>,
    name: &str,
) -> Vec<u8> {
    let nested = std::pin::pin!(v8::HandleScope::new(&mut *cs));
    let nested = nested.init();
    let global = context.global(&nested);
    let Some(key) = v8::String::new(&nested, name) else {
        return Vec::new();
    };
    let Some(value) = global.get(&nested, key.into()) else {
        return Vec::new();
    };
    let array: v8::Local<v8::Uint8Array> = match value.try_into() {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    // Truncate an oversized guest body before allocating: `byte_length` is
    // guest-controlled, so cap both the loop bound and the pre-allocation.
    let len = array.byte_length().min(WASM_VM_RESP_BODY_BYTES_MAX);
    let offset = array.byte_offset();
    let Some(buffer) = array.buffer(&nested) else {
        return Vec::new();
    };
    let store = buffer.get_backing_store();
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        match store.get(offset + i) {
            Some(cell) => out.push(cell.get()),
            None => break,
        }
    }
    out
}

/// Read a global `Uint8Array` as raw bytes with the larger snapshot cap. The
/// source is our own `encodeSnapshot`, not untrusted guest output, so the cap is a
/// sanity bound rather than a defense; otherwise identical to `read_global_bytes`.
fn read_global_bytes_unbounded(
    cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>,
    context: v8::Local<v8::Context>,
    name: &str,
) -> Vec<u8> {
    let nested = std::pin::pin!(v8::HandleScope::new(&mut *cs));
    let nested = nested.init();
    let global = context.global(&nested);
    let Some(key) = v8::String::new(&nested, name) else {
        return Vec::new();
    };
    let Some(value) = global.get(&nested, key.into()) else {
        return Vec::new();
    };
    let array: v8::Local<v8::Uint8Array> = match value.try_into() {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    let len = array.byte_length().min(WASM_VM_SNAPSHOT_BYTES_MAX);
    let offset = array.byte_offset();
    let Some(buffer) = array.buffer(&nested) else {
        return Vec::new();
    };
    let store = buffer.get_backing_store();
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        match store.get(offset + i) {
            Some(cell) => out.push(cell.get()),
            None => break,
        }
    }
    out
}

/// Boot script for resident mode: create the kernel, start the server command,
/// keep the `vm` on `globalThis.__vm`, and flip `__vmReady` once created. The
/// server command comes from trusted config but is still escaped into the literal.
fn build_resident_boot(server_command: &str) -> String {
    let command_js = server_command.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        r#"
        globalThis.__vmReady = false; globalThis.__err = ''; globalThis.__out = ''; globalThis.__outStream = '';
        (async () => {{
          try {{
            const vm = await globalThis.createKernel(globalThis.__kernelOpts());
            globalThis.__vm = vm;
            const dec = new TextDecoder();
            vm.onOutput((b) => {{
              const s = dec.decode(b);
              globalThis.__out += s;
              if (globalThis.__out.length > {tail}) {{
                globalThis.__out = globalThis.__out.slice(globalThis.__out.length - {tail});
              }}
              globalThis.__outStream += s;
              if (globalThis.__outStream.length > {stream}) {{
                globalThis.__outStream = globalThis.__outStream.slice(globalThis.__outStream.length - {stream});
              }}
            }});
            vm.write("{command_js}\n");
            globalThis.__vmReady = true;
          }} catch (e) {{ globalThis.__err = String((e && e.stack) || e); }}
        }})();
        'resident-boot-kicked'
    "#,
        tail = WASM_VM_CONSOLE_TAIL_UNITS_MAX,
        stream = WASM_VM_CONSOLE_STREAM_UNITS_MAX
    )
}

/// Per-request fetch script. Reads `__reqJson` + `__reqBody`, issues one
/// `vm.fetch` (retrying up to `RESIDENT_FETCH_RETRY_MAX` while the guest socket
/// comes up), and writes status, headers (JSON), and the raw body back into
/// `__reqBody` as a `Uint8Array` the host reads from its backing store.
fn build_resident_fetch() -> String {
    format!(
        r#"
globalThis.__reqDone = false; globalThis.__reqStatus = ''; globalThis.__reqHeaders = '[]'; globalThis.__reqErr = ''; globalThis.__respBody = new Uint8Array(0);
(async () => {{
  try {{
    const req = JSON.parse(globalThis.__reqJson);
    const init = {{ method: req.method, headers: req.headers }};
    if (req.has_body && globalThis.__reqBody && globalThis.__reqBody.byteLength > 0) {{
      init.body = new Uint8Array(globalThis.__reqBody);
    }}
    const ac = new globalThis.AbortController();
    init.signal = ac.signal;
    let resp = null, lastErr = '';
    for (let i = 0; i < {retry}; i++) {{
      try {{ resp = await globalThis.__vm.fetch(req.url, init); break; }}
      catch (e) {{ lastErr = String((e && e.stack) || e); await new Promise((r) => globalThis.setTimeout(r, 100)); }}
    }}
    if (resp) {{
      globalThis.__reqStatus = String(resp.status);
      // Collect headers as [name,value] pairs to preserve duplicates. set-cookie
      // must not be comma-joined, so pull it out individually when the impl
      // exposes getSetCookie(); otherwise fall back to the combined iteration.
      const pairs = [];
      try {{
        if (resp.headers) {{
          if (typeof resp.headers.forEach === 'function') {{
            resp.headers.forEach((v, k) => {{ if (String(k).toLowerCase() !== 'set-cookie') pairs.push([k, v]); }});
          }}
          if (typeof resp.headers.getSetCookie === 'function') {{
            for (const c of resp.headers.getSetCookie()) pairs.push(['set-cookie', c]);
          }} else if (typeof resp.headers.get === 'function') {{
            const sc = resp.headers.get('set-cookie');
            if (sc) pairs.push(['set-cookie', sc]);
          }}
        }}
      }} catch (_) {{}}
      globalThis.__reqHeaders = JSON.stringify(pairs);
      let ab = null;
      if (typeof resp.arrayBuffer === 'function') ab = await resp.arrayBuffer();
      else if (typeof resp.text === 'function') ab = new TextEncoder().encode(await resp.text()).buffer;
      else ab = new TextEncoder().encode(String(resp.body)).buffer;
      globalThis.__respBody = new Uint8Array(ab);
    }} else {{
      globalThis.__reqErr = 'vm.fetch never connected: ' + lastErr;
      globalThis.__respBody = new Uint8Array(0);
    }}
  }} catch (e) {{
    globalThis.__reqErr = String((e && e.stack) || e);
    globalThis.__respBody = new Uint8Array(0);
  }}
  globalThis.__reqDone = true;
}})();
'resident-fetch-kicked'
"#,
        retry = RESIDENT_FETCH_RETRY_MAX
    )
}
