//! Host side of wasm-vm guest networking: bridges the guest's TCP connections and
//! DNS lookups to real host sockets, gated by the per-app [`NetPolicy`].
//!
//! The guest's JS `NetBackend` (installed by the shim) calls the host functions
//! here: `connect`/`write`/`end`/`destroy` and a synchronous `lookup`. TCP runs on
//! a shared tokio runtime; each connection's socket events (connect/data/end/
//! close) are pushed to a per-worker channel and delivered into the isolate by
//! [`drain`], which the boot/serve pump calls each turn. Because a wasm-vm worker
//! is one std thread with one isolate, the per-worker state is a `thread_local`.
//!
//! Slice scope: TCP + DNS, deny-by-default policy. No UDP (beyond the guest's own
//! DHCP/DNS handling), no pause/resume backpressure yet (reads are delivered as
//! they arrive); a large, slow consumer could buffer in the isolate — bounded work
//! for a later pass.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{
    channel, unbounded_channel, Receiver, Sender, UnboundedReceiver, UnboundedSender,
};

use super::net_policy::{NetPolicy, NetProto};

/// Per read from a guest socket.
const NET_READ_CHUNK_BYTES: usize = 64 * 1024;
/// Events delivered into the isolate per pump turn, so one busy connection cannot
/// starve the rest of the loop.
const NET_EVENTS_PER_DRAIN_MAX: usize = 256;
/// Bound on the per-worker event queue: a socket task blocks sending once it is
/// full, which stops reading the socket and applies TCP backpressure — so a fast
/// server cannot pile unbounded bytes into host memory ahead of the isolate.
const NET_EVENT_QUEUE_CAP: usize = 1024;
/// Max concurrent connections one guest may hold open (DoS cap). Counted by live
/// socket tasks, not map entries, so connect/destroy churn cannot bypass it.
const NET_CONNS_MAX: usize = 128;
/// Bound on a pending TCP connect, so a hanging connect cannot pin a task (and its
/// slot in the live-connection count) indefinitely.
const NET_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap on resolved addresses returned to the guest for one name.
const NET_LOOKUP_ADDRS_MAX: usize = 8;
/// tokio worker threads for all guests' sockets.
const NET_RUNTIME_WORKER_THREADS: usize = 2;

/// Shared runtime for every guest's sockets (the wasm-vm workers are std threads,
/// so they need their own runtime to drive async sockets).
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(NET_RUNTIME_WORKER_THREADS)
            .enable_all()
            .build()
            .expect("guest-net tokio runtime")
    })
}

/// A socket event bound for the isolate.
enum NetEvent {
    Connect(u64),
    Data(u64, Vec<u8>),
    End(u64),
    /// `true` when the close was an error/reset.
    Close(u64, bool),
}

/// A command from the guest to one connection's socket task.
enum WriteCmd {
    Data(Vec<u8>),
    End,
    Destroy,
}

struct Conn {
    write_tx: UnboundedSender<WriteCmd>,
}

struct WorkerNet {
    policy: NetPolicy,
    next_id: u64,
    conns: HashMap<u64, Conn>,
    ev_tx: Sender<NetEvent>,
    ev_rx: Receiver<NetEvent>,
    /// Live socket tasks, incremented in `connect`, decremented when a task exits.
    /// The connection cap reads this (not `conns.len()`), so rapid connect/destroy
    /// cannot leave orphaned in-flight tasks above the cap.
    live: Arc<AtomicUsize>,
}

thread_local! {
    static NET: RefCell<Option<WorkerNet>> = const { RefCell::new(None) };
}

/// Arm guest networking for this worker thread with its policy. Call once at boot,
/// only when the policy actually allows something (else leave networking off).
pub fn init_worker(policy: NetPolicy) {
    let (ev_tx, ev_rx) = channel(NET_EVENT_QUEUE_CAP);
    NET.with(|n| {
        *n.borrow_mut() = Some(WorkerNet {
            policy,
            next_id: 1,
            conns: HashMap::new(),
            ev_tx,
            ev_rx,
            live: Arc::new(AtomicUsize::new(0)),
        });
    });
}

/// Whether this worker has networking armed (so the shim installs the backend).
pub fn is_armed() -> bool {
    NET.with(|n| n.borrow().is_some())
}

/// Drop every live connection and any queued events, keeping the policy. Call at
/// the start of each guest boot so connections from a previous guest on this
/// reused worker thread never leak into the next (notably the per-request exec
/// guests). Dropping the write senders ends the socket tasks.
pub fn reset() {
    NET.with(|n| {
        if let Some(w) = n.borrow_mut().as_mut() {
            w.conns.clear();
            while w.ev_rx.try_recv().is_ok() {}
        }
    });
}

/// Start a TCP connection to an already-resolved IPv4 `host`. Returns the
/// connection id, or `-1` if networking is off, the host is not an IPv4 literal,
/// or the policy refuses it.
pub fn connect(host: &str, port: u16) -> i64 {
    let Ok(ip) = host.parse::<Ipv4Addr>() else {
        return -1;
    };
    NET.with(|n| {
        let mut borrow = n.borrow_mut();
        let Some(w) = borrow.as_mut() else { return -1 };
        if !w.policy.allows(NetProto::Tcp, ip, port) {
            return -1;
        }
        if w.live.load(Ordering::Relaxed) >= NET_CONNS_MAX {
            return -1;
        }
        let id = w.next_id;
        w.next_id += 1;
        let (write_tx, write_rx) = unbounded_channel();
        w.conns.insert(id, Conn { write_tx });
        w.live.fetch_add(1, Ordering::Relaxed);
        let ev = w.ev_tx.clone();
        let live = w.live.clone();
        runtime().spawn(conn_task(id, ip, port, write_rx, ev, live));
        id as i64
    })
}

/// Queue bytes for a connection (guest -> server).
pub fn write(id: u64, bytes: Vec<u8>) {
    NET.with(|n| {
        if let Some(w) = n.borrow().as_ref() {
            if let Some(c) = w.conns.get(&id) {
                let _ = c.write_tx.send(WriteCmd::Data(bytes));
            }
        }
    });
}

/// Half-close (guest sent FIN): the server reads EOF, may still send.
pub fn end(id: u64) {
    send_cmd(id, WriteCmd::End);
}

/// Abort the connection; no further events are expected by the guest.
pub fn destroy(id: u64) {
    send_cmd(id, WriteCmd::Destroy);
    NET.with(|n| {
        if let Some(w) = n.borrow_mut().as_mut() {
            w.conns.remove(&id);
        }
    });
}

fn send_cmd(id: u64, cmd: WriteCmd) {
    NET.with(|n| {
        if let Some(w) = n.borrow().as_ref() {
            if let Some(c) = w.conns.get(&id) {
                let _ = c.write_tx.send(cmd);
            }
        }
    });
}

/// Resolve a name to IPv4 dotted quads for the guest's `lookup`. Blocking (the
/// system resolver), bounded, run on the worker thread — DNS is quick and the
/// guest's lookup is a discrete step, so a brief stall is acceptable in this slice.
/// Returns an empty vec for a name that does not resolve.
pub fn lookup(name: &str) -> Vec<String> {
    // Gate on the policy: a guest with no DNS rule cannot use the host resolver as
    // a scan/exfil channel.
    let allowed = NET.with(|n| n.borrow().as_ref().is_some_and(|w| w.policy.allows_dns()));
    if !allowed {
        return Vec::new();
    }
    // ToSocketAddrs needs a port; 0 is fine, we only read the IPs.
    let Ok(addrs) = (name, 0u16).to_socket_addrs() else {
        return Vec::new();
    };
    addrs
        .filter_map(|a| match a.ip() {
            std::net::IpAddr::V4(v4) => Some(v4.to_string()),
            std::net::IpAddr::V6(_) => None,
        })
        .take(NET_LOOKUP_ADDRS_MAX)
        .collect()
}

async fn conn_task(
    id: u64,
    ip: Ipv4Addr,
    port: u16,
    mut write_rx: UnboundedReceiver<WriteCmd>,
    ev: Sender<NetEvent>,
    live: Arc<AtomicUsize>,
) {
    // Release the live-connection slot whenever this task exits, by any path.
    struct Slot(Arc<AtomicUsize>);
    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let _slot = Slot(live);

    let stream = match tokio::time::timeout(NET_CONNECT_TIMEOUT, TcpStream::connect((ip, port))).await {
        Ok(Ok(s)) => s,
        _ => {
            let _ = ev.send(NetEvent::Close(id, true)).await;
            return;
        }
    };
    let _ = ev.send(NetEvent::Connect(id)).await;
    let (mut rd, mut wr) = stream.into_split();

    let ev_read = ev.clone();
    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; NET_READ_CHUNK_BYTES];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) => {
                    let _ = ev_read.send(NetEvent::End(id)).await;
                    return;
                }
                Ok(n) => {
                    // `.await` blocks once the queue is full -> socket stops being
                    // read -> TCP backpressure; caps host-side buffering.
                    if ev_read.send(NetEvent::Data(id, buf[..n].to_vec())).await.is_err() {
                        return;
                    }
                }
                Err(_) => {
                    let _ = ev_read.send(NetEvent::Close(id, true)).await;
                    return;
                }
            }
        }
    });

    while let Some(cmd) = write_rx.recv().await {
        match cmd {
            WriteCmd::Data(d) => {
                if wr.write_all(&d).await.is_err() {
                    break;
                }
            }
            WriteCmd::End => {
                let _ = wr.shutdown().await;
                break;
            }
            WriteCmd::Destroy => break,
        }
    }
    reader.abort();
    let _ = ev.send(NetEvent::Close(id, false)).await;
}

/// Deliver queued socket events into the isolate by calling the shim's
/// `__netDeliver(id, kind, data)`. Called each pump turn; a no-op when networking
/// is off or the queue is empty. Events are collected under the borrow, then
/// delivered without it (the V8 calls must not hold the `thread_local` borrow).
pub fn drain(cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>) {
    let events = NET.with(|n| {
        let mut borrow = n.borrow_mut();
        let Some(w) = borrow.as_mut() else { return Vec::new() };
        let mut out = Vec::new();
        while out.len() < NET_EVENTS_PER_DRAIN_MAX {
            match w.ev_rx.try_recv() {
                Ok(e) => out.push(e),
                Err(_) => break,
            }
        }
        // A closed connection's id is retired here; later events for it are ignored
        // guest-side (the shim drops it from its map on 'close').
        for e in &out {
            if let NetEvent::Close(id, _) = e {
                w.conns.remove(id);
            }
        }
        out
    });
    for e in events {
        deliver(cs, &e);
    }
}

fn deliver(cs: &mut v8::ContextScope<'_, '_, v8::HandleScope<'_, v8::Context>>, e: &NetEvent) {
    match e {
        NetEvent::Connect(id) => {
            let _ = super::run_script(cs, "net-ev", &format!("__netDeliver({id},'connect',null)"));
        }
        NetEvent::Data(id, data) => {
            let context = cs.get_current_context();
            super::inject_array_buffer(cs, context, "__nd_data", data);
            let _ = super::run_script(
                cs,
                "net-ev",
                &format!("__netDeliver({id},'data',globalThis.__nd_data)"),
            );
        }
        NetEvent::End(id) => {
            let _ = super::run_script(cs, "net-ev", &format!("__netDeliver({id},'end',null)"));
        }
        NetEvent::Close(id, err) => {
            let _ = super::run_script(
                cs,
                "net-ev",
                &format!("__netDeliver({id},'close',{err})"),
            );
        }
    }
}
