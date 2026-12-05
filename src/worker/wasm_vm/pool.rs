//! WasmVmPool — a worker pool that serves a tab (Linux-in-WASM) image.
//!
//! A tab is not a JS handler, so it does not go through the unified JS
//! `WorkerPool`; like `Static`, it gets its own pool. `WasmVmPool` implements the
//! shared `WorkerPoolTrait` so routing treats it uniformly with the other pools.
//!
//! Two execution models, selected by `WasmVmImage::mode`:
//!
//! - **Exec**: each request boots a fresh guest, runs the image's command to
//!   completion, and returns its output as the HTTP body. Booting a whole guest
//!   per request is ~seconds — acceptable for batch/exec workloads.
//! - **Server**: each worker thread keeps one guest resident (boot once, serve
//!   many) and turns each request into a single `vm.fetch` against the guest's
//!   in-VM HTTP server. The guest is recycled when a lifetime bound is hit.

use crate::http::{NanoResponse, NanoRequest};
use crate::worker::app_source::{WasmVmImage, WasmVmMode};
use crate::worker::wasm_vm::resident::WASM_VM_CONSOLE_PUMP_MS;
use crate::worker::wasm_vm::{
    run_wasm_vm, ConsoleHub, ResidentGuest, WasmVmConfig, WasmVmLifetime, WasmVmRequestOutcome,
    WASM_VM_HEAP_LIMIT_BYTES_MIN, WASM_VM_IDLE_TICK_PUMP_MS,
};
use crate::worker::HandlerTask;
use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tracing::{error, info, warn};

/// Bounded per-worker request queue depth. Small: a boot is slow, so queueing
/// deeply only hides backpressure the caller should see.
const WASM_VM_QUEUE_DEPTH_PER_WORKER: usize = 8;

/// Poll interval for a console-attached server worker: wakes it to pump the guest
/// console and deliver operator input even with no request traffic.
const CONSOLE_POLL_MS: u64 = 200;

/// Poll interval for a server worker with no console attached: wakes it only
/// often enough to enforce the idle/age lifetime bounds on a resident guest.
const REAP_POLL_MS: u64 = 1000;

/// Budget for pumping a guest after asking it to power off (reap / shutdown).
const WASM_VM_POWEROFF_PUMP_MS: u64 = 200;

/// Lightweight server-mode counters, shared across a pool's workers. Read via
/// `WasmVmPool::stats` for health/observability.
#[derive(Debug, Default)]
pub struct WasmVmStats {
    /// Resident guest boots (initial + every recycle/reboot).
    pub boots: AtomicU64,
    /// Requests served (any outcome).
    pub requests: AtomicU64,
    /// Guests recycled because a lifetime bound was hit.
    pub reaps: AtomicU64,
}

/// A point-in-time copy of `WasmVmStats` (plain numbers, no atomics).
#[derive(Debug, Clone, Copy)]
pub struct WasmVmStatsSnapshot {
    pub boots: u64,
    pub requests: u64,
    pub reaps: u64,
}

/// A pool of threads each serving a tab guest (exec: per request; server: resident).
pub struct WasmVmPool {
    hostname: String,
    worker_count: u32,
    senders: Vec<SyncSender<HandlerTask>>,
    next_worker: AtomicUsize,
    handles: Vec<JoinHandle<()>>,
    // One console hub per worker: with >1 worker each resident guest is distinct,
    // so a shared hub would interleave their output ambiguously. Index == worker id.
    console_hubs: Vec<Arc<ConsoleHub>>,
    stats: Arc<WasmVmStats>,
}

impl std::fmt::Debug for WasmVmPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmVmPool")
            .field("hostname", &self.hostname)
            .field("worker_count", &self.worker_count)
            .finish()
    }
}

impl WasmVmPool {
    /// Build a pool of `worker_count` threads serving `image`.
    ///
    /// `heap_limit_bytes` is the per-tab V8 heap ceiling; it must be at least
    /// `WASM_VM_HEAP_LIMIT_BYTES_MIN` or a guest cannot boot.
    pub fn new(
        hostname: String,
        worker_count: u32,
        image: WasmVmImage,
        heap_limit_bytes: usize,
    ) -> Self {
        crate::assert_precondition!(worker_count > 0, "tab pool worker_count must be >= 1");
        crate::assert_precondition!(
            !image.kernel_wasm.is_empty(),
            "tab image kernel wasm must not be empty"
        );
        crate::assert_precondition!(
            heap_limit_bytes >= WASM_VM_HEAP_LIMIT_BYTES_MIN,
            "tab heap limit {} below floor {}",
            heap_limit_bytes,
            WASM_VM_HEAP_LIMIT_BYTES_MIN
        );

        // Initialize the V8 platform once here, before spawning workers, so the
        // workers never race on first-time platform init.
        if !crate::v8::is_initialized() {
            crate::v8::initialize_platform().expect("V8 platform init for WasmVmPool");
        }

        let console_hubs: Vec<Arc<ConsoleHub>> = (0..worker_count)
            .map(|_| Arc::new(ConsoleHub::new(image.console_allow_write)))
            .collect();
        let stats = Arc::new(WasmVmStats::default());
        let mut senders = Vec::with_capacity(worker_count as usize);
        let mut handles = Vec::with_capacity(worker_count as usize);
        for id in 0..worker_count {
            let (tx, rx) = sync_channel::<HandlerTask>(WASM_VM_QUEUE_DEPTH_PER_WORKER);
            let worker_image = image.clone();
            let worker_hostname = hostname.clone();
            let worker_hub = console_hubs[id as usize].clone();
            let worker_stats = stats.clone();
            let handle = thread::spawn(move || match worker_image.mode {
                WasmVmMode::Exec => exec_worker_loop(
                    id,
                    worker_hostname,
                    worker_image,
                    heap_limit_bytes,
                    rx,
                    worker_stats,
                ),
                WasmVmMode::Server => server_worker_loop(
                    id,
                    worker_hostname,
                    worker_image,
                    heap_limit_bytes,
                    rx,
                    worker_hub,
                    worker_stats,
                ),
            });
            senders.push(tx);
            handles.push(handle);
        }

        crate::assert_postcondition!(
            senders.len() == worker_count as usize,
            "tab pool must have one sender per worker"
        );
        info!(
            "WasmVmPool for {} created with {} workers (mode={:?})",
            hostname, worker_count, image.mode
        );
        Self {
            hostname,
            worker_count,
            senders,
            next_worker: AtomicUsize::new(0),
            handles,
            console_hubs,
            stats,
        }
    }

    /// Per-worker console hubs for this pool's server-mode guests, indexed by
    /// worker id. The control socket registers an operator client on the hub for
    /// the worker it attached to; that worker broadcasts its guest's output there.
    pub fn console_hubs(&self) -> Vec<Arc<ConsoleHub>> {
        self.console_hubs.clone()
    }

    /// A snapshot of this pool's server-mode counters.
    pub fn stats(&self) -> WasmVmStatsSnapshot {
        WasmVmStatsSnapshot {
            boots: self.stats.boots.load(Ordering::Relaxed),
            requests: self.stats.requests.load(Ordering::Relaxed),
            reaps: self.stats.reaps.load(Ordering::Relaxed),
        }
    }
}

/// Exec-mode loop: boot a guest for each task, reply with its output.
fn exec_worker_loop(
    id: u32,
    hostname: String,
    image: WasmVmImage,
    heap_limit_bytes: usize,
    rx: Receiver<HandlerTask>,
    stats: Arc<WasmVmStats>,
) {
    info!("TabWorker {} (exec) starting for {}", id, hostname);
    // Bounded by channel closure (shutdown drops the sender), so this terminates.
    while let Ok(task) = rx.recv() {
        stats.requests.fetch_add(1, Ordering::Relaxed);
        stats.boots.fetch_add(1, Ordering::Relaxed); // exec boots a guest per request
        let config = WasmVmConfig {
            command: image.command.clone(),
            heap_limit_bytes,
            ..WasmVmConfig::default()
        };
        let distro = image.distro_erofs.as_deref().map(|a| a.as_slice());
        let response = match run_wasm_vm(&image.kernel_wasm, &image.bundle_js, distro, &config) {
            Ok(outcome) if outcome.is_success() => NanoResponse::ok()
                .with_header("content-type", "text/plain; charset=utf-8")
                .with_body(outcome.guest_output),
            Ok(outcome) => {
                // Detail is logged, not returned: the guest is untrusted and its
                // error text could leak internals to the client.
                error!("TabWorker {}: guest did not exit cleanly: {}", id, outcome.error);
                NanoResponse::with_status(500).with_body("Internal Server Error")
            }
            Err(e) => {
                error!("TabWorker {}: boot failed: {}", id, e);
                NanoResponse::with_status(500).with_body("Internal Server Error")
            }
        };
        // Receiver gone (client hung up) is the only failure here and is benign.
        let _ = task.response_tx.send(Ok(response));
    }
    info!("TabWorker {} (exec) for {} exiting", id, hostname);
}

/// Server-mode loop: keep one resident guest, serving each request as a
/// `vm.fetch`. The guest is (re)booted lazily (or eagerly) and recycled when a
/// lifetime bound is hit.
///
/// The worker always wakes on a timed receive — a short interval while a console
/// is attached (to pump output / deliver input), otherwise `REAP_POLL_MS` so the
/// idle/age bounds are enforced even with no request traffic. By default an idle
/// guest is only *pumped* while a console is attached, so it burns negligible CPU;
/// an opt-in `idle_tick_ms` additionally pumps a bounded burst each tick to keep an
/// idle guest's runnable work advancing (a "keep warm" — guest timer/`sleep` jobs
/// need more contiguous pump than the bound allows; see `idle_tick`).
fn server_worker_loop(
    id: u32,
    hostname: String,
    image: WasmVmImage,
    heap_limit_bytes: usize,
    rx: Receiver<HandlerTask>,
    hub: Arc<ConsoleHub>,
    stats: Arc<WasmVmStats>,
) {
    info!("TabWorker {} (server) starting for {}", id, hostname);
    let lifetime = image.lifetime.clone();
    let idle_tick_ms = image.idle_tick_ms;
    let mut guest: Option<ResidentGuest> = None;
    if image.eager_boot {
        guest = boot_resident(id, &image, heap_limit_bytes, &stats);
    }
    loop {
        match next_task(&rx, hub.is_attached(), idle_tick_ms) {
            TaskPoll::Task(task) => {
                serve_request(id, &image, heap_limit_bytes, &lifetime, &stats, &mut guest, task);
                drive_console(&hub, guest.as_mut());
            }
            TaskPoll::Tick => {
                reap_if_expired(id, &lifetime, &stats, &mut guest);
                idle_tick(id, idle_tick_ms, &hub, &stats, &mut guest);
                drive_console(&hub, guest.as_mut());
            }
            TaskPoll::Closed => break, // shutdown dropped the sender
        }
    }
    if let Some(mut g) = guest.take() {
        g.poweroff(WASM_VM_POWEROFF_PUMP_MS);
    }
    info!("TabWorker {} (server) for {} exiting", id, hostname);
}

/// Serve one request: recycle an expired guest, (re)boot if needed, run the
/// `vm.fetch`, and reply. A guest that fails to connect is dropped as suspect.
fn serve_request(
    id: u32,
    image: &WasmVmImage,
    heap_limit_bytes: usize,
    lifetime: &WasmVmLifetime,
    stats: &WasmVmStats,
    guest: &mut Option<ResidentGuest>,
    task: HandlerTask,
) {
    stats.requests.fetch_add(1, Ordering::Relaxed);
    reap_if_expired(id, lifetime, stats, guest);
    if guest.is_none() {
        *guest = boot_resident(id, image, heap_limit_bytes, stats);
    }
    let (response, healthy) = match guest.as_mut() {
        Some(g) => serve_one(g, &task.request, image.port),
        None => (
            NanoResponse::with_status(500).with_body("Internal Server Error"),
            false,
        ),
    };
    // A guest that never connected (status 0) may be wedged; drop it so the next
    // request gets a clean boot rather than repeating the failure.
    if !healthy {
        *guest = None;
    }
    let _ = task.response_tx.send(Ok(response));
}

/// Recycle the resident guest if any lifetime bound is exceeded: power it off and
/// drop it so the next request boots a fresh one.
fn reap_if_expired(
    id: u32,
    lifetime: &WasmVmLifetime,
    stats: &WasmVmStats,
    guest: &mut Option<ResidentGuest>,
) {
    let expired = guest.as_ref().is_some_and(|g| g.is_expired(lifetime));
    if expired {
        info!("TabWorker {}: recycling resident guest (lifetime bound hit)", id);
        if let Some(g) = guest.as_mut() {
            g.poweroff(WASM_VM_POWEROFF_PUMP_MS);
        }
        *guest = None;
        stats.reaps.fetch_add(1, Ordering::Relaxed);
    }
}

/// Outcome of waiting for the next task on a server worker.
enum TaskPoll {
    Task(HandlerTask),
    Tick,
    Closed,
}

/// Receive the next task on a timed poll. The interval is short while a console is
/// attached (prompt console I/O), otherwise `REAP_POLL_MS` (lifetime enforcement);
/// an enabled `idle_tick_ms` caps it further so the guest wakes each tick.
fn next_task(
    rx: &Receiver<HandlerTask>,
    console_attached: bool,
    idle_tick_ms: Option<u64>,
) -> TaskPoll {
    let mut poll_ms = if console_attached { CONSOLE_POLL_MS } else { REAP_POLL_MS };
    if let Some(tick_ms) = idle_tick_ms {
        poll_ms = poll_ms.min(tick_ms);
    }
    match rx.recv_timeout(Duration::from_millis(poll_ms)) {
        Ok(task) => TaskPoll::Task(task),
        Err(RecvTimeoutError::Timeout) => TaskPoll::Tick,
        Err(RecvTimeoutError::Disconnected) => TaskPoll::Closed,
    }
}

/// Opt-in idle tick: advance an idle resident guest's runnable work with a
/// bounded, watchdog-protected pump. A no-op unless `idle_tick_ms` is set, and
/// skipped when a console is attached (drive_console already pumps for it). The
/// pump budget is capped at `WASM_VM_IDLE_TICK_PUMP_MS`, so idle CPU per guest
/// stays well under one core; output produced while unattached is discarded.
///
/// A guest poisoned during the pump (CPU watchdog fired or heap guard tripped) is
/// powered off and dropped here, so an unattended idle guest cannot stay wedged or
/// over-budget — the next request boots a fresh one.
fn idle_tick(
    id: u32,
    idle_tick_ms: Option<u64>,
    hub: &ConsoleHub,
    stats: &WasmVmStats,
    guest: &mut Option<ResidentGuest>,
) {
    if idle_tick_ms.is_none() || hub.is_attached() {
        return;
    }
    let healthy = match guest.as_mut() {
        Some(g) => g.idle_pump(WASM_VM_IDLE_TICK_PUMP_MS),
        None => return,
    };
    if !healthy {
        // Drop a poisoned guest without powering off: its isolate was terminated
        // (watchdog/heap), so pumping it again is unsafe — mirror the request path,
        // which drops an unhealthy guest. The next request boots a fresh one.
        info!("TabWorker {}: recycling resident guest poisoned during idle tick", id);
        *guest = None;
        stats.reaps.fetch_add(1, Ordering::Relaxed);
    }
}

/// Deliver any buffered operator input to the guest, then (while attached) pump a
/// short burst and broadcast new console output. A no-op without a resident guest,
/// so an idle guest with nobody attached stays frozen.
fn drive_console(hub: &ConsoleHub, guest: Option<&mut ResidentGuest>) {
    let Some(g) = guest else { return };
    if hub.allow_write() {
        let input = hub.drain_input();
        if !input.is_empty() {
            g.write_stdin(&input);
        }
    }
    if hub.is_attached() {
        let chunk = g.pump_and_drain_console(WASM_VM_CONSOLE_PUMP_MS);
        if !chunk.is_empty() {
            hub.broadcast(&chunk);
        }
    }
}

/// Boot a fresh resident guest, logging and returning `None` on failure.
fn boot_resident(
    id: u32,
    image: &WasmVmImage,
    heap_limit_bytes: usize,
    stats: &WasmVmStats,
) -> Option<ResidentGuest> {
    let config = WasmVmConfig {
        command: image.command.clone(),
        heap_limit_bytes,
        ..WasmVmConfig::default()
    };
    let distro = image.distro_erofs.as_deref().map(|a| a.as_slice());
    match ResidentGuest::boot(&image.kernel_wasm, &image.bundle_js, &image.command, distro, &config) {
        Ok(g) => {
            stats.boots.fetch_add(1, Ordering::Relaxed);
            info!("TabWorker {}: resident guest booted", id);
            Some(g)
        }
        Err(e) => {
            error!("TabWorker {}: resident boot failed: {}", id, e);
            None
        }
    }
}

/// Translate one nano request into a `vm.fetch` against the guest's `port` and
/// map the guest's response back to a `NanoResponse`. The bool is whether the
/// guest looks healthy (connected with a non-zero status) and may be reused.
fn serve_one(
    guest: &mut ResidentGuest,
    request: &NanoRequest,
    port: u16,
) -> (NanoResponse, bool) {
    let url = format!(
        "http://localhost:{}{}{}",
        port,
        request.url().pathname(),
        request.url().search()
    );
    let method = request.method().to_string();
    // One pair per value (not joined), so duplicate request headers survive to
    // the guest; the bundle's Headers appends them.
    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, values) in request.headers().entries() {
        // Drop the client's connection header; we force close below so the guest
        // server (e.g. nginx with keep-alive) ends the response and vm.fetch
        // completes instead of hanging on a kept-alive socket.
        if name.eq_ignore_ascii_case("connection") {
            continue;
        }
        for value in values {
            headers.push((name.clone(), value.clone()));
        }
    }
    headers.push(("connection".to_string(), "close".to_string()));
    let body = request.body().map(|b| b.to_vec());
    let outcome = guest.fetch(&method, &url, &headers, body.as_deref());
    // Reusable only if the fetch ran to completion with a real status. An
    // incomplete request may have left an in-flight fetch in the guest, so the
    // caller drops the guest rather than risk a later write landing in the next
    // request's result globals.
    let healthy = outcome.completed && outcome.status != 0;
    (map_outcome(outcome), healthy)
}

/// Map a resident fetch outcome to an HTTP response. A non-zero guest status
/// (including 4xx/5xx) passes through; a dead socket is 502, an incomplete run
/// (deadline hit, possibly mid-response) is 504 — never a partial 2xx body.
fn map_outcome(outcome: WasmVmRequestOutcome) -> NanoResponse {
    if !outcome.completed {
        warn!("tab server request did not complete in time: {}", outcome.error);
        return NanoResponse::with_status(504).with_body("Gateway Timeout");
    }
    if outcome.status == 0 {
        warn!("tab server request did not connect: {}", outcome.error);
        return NanoResponse::with_status(502).with_body("Bad Gateway");
    }
    let mut response = NanoResponse::with_status(outcome.status).with_body_bytes(outcome.body);
    // Append (not set) so duplicate response headers — notably multiple
    // set-cookie — are each preserved as their own value. The guest is untrusted,
    // so drop hop-by-hop and framing headers: it must not control the wire framing
    // (content-length/transfer-encoding would desync against the length nano/hyper
    // computes from the buffered body) or connection semantics.
    for (name, value) in &outcome.headers {
        if is_forbidden_guest_header(name) {
            continue;
        }
        response = response.with_header_appended(name, value);
    }
    response
}

/// Hop-by-hop and message-framing response headers an untrusted guest must not
/// set on the proxied response. nano/hyper recomputes framing from the buffered
/// body; passing the guest's would allow response smuggling/desync.
fn is_forbidden_guest_header(name: &str) -> bool {
    const FORBIDDEN: [&str; 8] = [
        "content-length",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "proxy-connection",
        "upgrade",
        "te",
        "trailer",
    ];
    FORBIDDEN.iter().any(|f| name.eq_ignore_ascii_case(f))
}

impl crate::worker::r#trait::WorkerPool for WasmVmPool {
    fn dispatch(&self, task: HandlerTask) -> Result<()> {
        use std::sync::mpsc::TrySendError;
        let worker_total = self.senders.len();
        crate::assert_precondition!(worker_total > 0, "tab pool has no workers to dispatch to");
        // Round-robin start, then probe the remaining workers: a full (or gone)
        // queue on one worker should not reject the request while another worker
        // is idle. Reject only when every worker is busy or disconnected.
        let start = self.next_worker.fetch_add(1, Ordering::Relaxed) % worker_total;
        let mut task = task;
        for offset in 0..worker_total {
            let index = (start + offset) % worker_total;
            match self.senders[index].try_send(task) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(returned)) => task = returned,
                Err(TrySendError::Disconnected(returned)) => task = returned,
            }
        }
        Err(anyhow!("tab pool: all {worker_total} worker(s) busy"))
    }

    fn shutdown(mut self) -> Result<()> {
        info!("Shutting down WasmVmPool for {}", self.hostname);
        self.senders.clear(); // drop senders → worker loops observe closure and exit
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                error!("WasmVmPool {}: a worker thread panicked during shutdown", self.hostname);
            }
        }
        Ok(())
    }

    fn worker_count(&self) -> u32 {
        self.worker_count
    }

    fn hostname(&self) -> &str {
        &self.hostname
    }
}
