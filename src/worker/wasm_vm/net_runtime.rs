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
//! Scope: TCP + UDP egress and DNS, deny-by-default policy. Rules match by CIDR or
//! by hostname (resolved at `lookup` time to the IPs it admits). Both TCP
//! directions are flow-controlled: host->guest reads block on the bounded event
//! queue (TCP backpressure to the server), and guest->host writes expose a
//! per-connection `buffered` byte count the guest's net stack reads to throttle,
//! with a hard cap that aborts a guest that ignores it. UDP is unreliable, so its
//! outbound queue drops on overflow rather than blocking.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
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
/// Hard cap on bytes queued guest->server but not yet written to the socket. The
/// guest's net stack reads `buffered` and throttles cooperatively; a guest that
/// ignores that and overruns this cap has its connection aborted (abuse, not a
/// slow peer), so a write-only guest cannot grow host memory without bound.
const NET_WRITE_BUF_MAX: usize = 8 * 1024 * 1024;
/// Bound on a UDP flow's outbound datagram queue. UDP is unreliable by design, so a
/// datagram enqueued past this is dropped (not blocked): a flooding guest cannot
/// grow host memory, and the semantics stay within what UDP already allows.
const NET_UDP_SEND_QUEUE_CAP: usize = 256;
/// Max resolved IPs held in the per-worker hostname allowlist (name-rule egress).
/// Bounds the memory a guest can pin by resolving many allowed names.
const NET_DYN_ALLOW_MAX: usize = 256;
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
    /// A datagram received on a UDP flow.
    UdpData(u64, Vec<u8>),
    /// A UDP flow ended; `true` on error (delivered to the guest as ECONNREFUSED).
    UdpClose(u64, bool),
}

/// Release a live-connection slot when a socket task exits by any path. Shared by
/// the TCP and UDP tasks so both count against the one [`NET_CONNS_MAX`] budget.
struct LiveSlot(Arc<AtomicUsize>);
impl Drop for LiveSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A command from the guest to one connection's socket task.
enum WriteCmd {
    Data(Vec<u8>),
    End,
    Destroy,
}

struct Conn {
    write_tx: UnboundedSender<WriteCmd>,
    /// Bytes queued guest->server but not yet written to the socket: incremented in
    /// `write`, decremented by the socket task after each `write_all`. The shim's
    /// `buffered` getter reads it so the guest can apply its own backpressure.
    buffered: Arc<AtomicUsize>,
}

struct UdpFlow {
    send_tx: Sender<Vec<u8>>,
}

struct WorkerNet {
    policy: NetPolicy,
    next_id: u64,
    conns: HashMap<u64, Conn>,
    udps: HashMap<u64, UdpFlow>,
    ev_tx: Sender<NetEvent>,
    ev_rx: Receiver<NetEvent>,
    /// Live socket tasks (TCP + UDP), incremented on open, decremented when a task
    /// exits. The connection cap reads this (not `conns.len()`), so rapid
    /// open/close churn cannot leave orphaned in-flight tasks above the cap.
    live: Arc<AtomicUsize>,
    /// IPs an allowed hostname resolved to, with the proto+ports the matching
    /// name-rule permits. Populated by `lookup` (name-rule egress), read by
    /// `connect`/`udp_open` so a name rule admits exactly the IPs its name resolves
    /// to — never a raw IP the guest dialed without resolving an allowed name.
    dyn_allow: HashMap<Ipv4Addr, Vec<(NetProto, Vec<u16>)>>,
}

impl WorkerNet {
    /// Whether the hostname allowlist admits this destination (name-rule egress).
    fn dyn_allows(&self, proto: NetProto, ip: Ipv4Addr, port: u16) -> bool {
        self.dyn_allow.get(&ip).is_some_and(|effects| {
            effects
                .iter()
                .any(|(p, ports)| *p == proto && (ports.is_empty() || ports.contains(&port)))
        })
    }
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
            udps: HashMap::new(),
            ev_tx,
            ev_rx,
            live: Arc::new(AtomicUsize::new(0)),
            dyn_allow: HashMap::new(),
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
            w.udps.clear();
            w.dyn_allow.clear();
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
        // Static CIDR/preset rules, or a name rule whose hostname resolved to this
        // IP — but the hard floor overrides the name-rule path (the static `allows`
        // already applies it) so a rebound name cannot reach a floor address.
        let ok = w.policy.allows(NetProto::Tcp, ip, port)
            || (!w.policy.floor_denied(ip) && w.dyn_allows(NetProto::Tcp, ip, port));
        if !ok {
            return -1;
        }
        if w.live.load(Ordering::Relaxed) >= NET_CONNS_MAX {
            return -1;
        }
        let id = w.next_id;
        w.next_id += 1;
        let (write_tx, write_rx) = unbounded_channel();
        let buffered = Arc::new(AtomicUsize::new(0));
        w.conns.insert(id, Conn { write_tx, buffered: buffered.clone() });
        w.live.fetch_add(1, Ordering::Relaxed);
        let ev = w.ev_tx.clone();
        let live = w.live.clone();
        runtime().spawn(conn_task(id, ip, port, write_rx, ev, live, buffered));
        id as i64
    })
}

/// Queue bytes for a connection (guest -> server). Tracks the queued-but-unwritten
/// byte count for backpressure; a guest that overruns [`NET_WRITE_BUF_MAX`] despite
/// the `buffered` signal has its connection aborted.
pub fn write(id: u64, bytes: Vec<u8>) {
    NET.with(|n| {
        let mut borrow = n.borrow_mut();
        let Some(w) = borrow.as_mut() else { return };
        let Some(c) = w.conns.get(&id) else { return };
        if c.buffered.load(Ordering::Relaxed) >= NET_WRITE_BUF_MAX {
            let _ = c.write_tx.send(WriteCmd::Destroy);
            w.conns.remove(&id);
            return;
        }
        c.buffered.fetch_add(bytes.len(), Ordering::Relaxed);
        let _ = c.write_tx.send(WriteCmd::Data(bytes));
    });
}

/// Current queued-but-unwritten byte count for a connection (0 if unknown). The
/// shim's `NetConnection.buffered` getter reads this so the guest throttles writes.
pub fn buffered(id: u64) -> i64 {
    NET.with(|n| {
        n.borrow()
            .as_ref()
            .and_then(|w| w.conns.get(&id))
            .map_or(0, |c| c.buffered.load(Ordering::Relaxed) as i64)
    })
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
    // a scan/exfil channel. Also read any name-rule effects for this name up front.
    let (dns_any, effects) = NET.with(|n| {
        n.borrow().as_ref().map_or((false, Vec::new()), |w| {
            (w.policy.allows_dns(), w.policy.name_effects(name))
        })
    });
    // Resolve any name only under an explicit port-53 rule / allow_all. A name rule
    // alone resolves ONLY the names it matches — it must not become a general
    // resolver the guest can query for arbitrary names (DNS exfil channel).
    if !dns_any && effects.is_empty() {
        return Vec::new();
    }
    // ToSocketAddrs needs a port; 0 is fine, we only read the IPs.
    let Ok(addrs) = (name, 0u16).to_socket_addrs() else {
        return Vec::new();
    };
    let ips: Vec<Ipv4Addr> = addrs
        .filter_map(|a| match a.ip() {
            std::net::IpAddr::V4(v4) => Some(v4),
            std::net::IpAddr::V6(_) => None,
        })
        .take(NET_LOOKUP_ADDRS_MAX)
        .collect();
    // Admit the resolved IPs for every name rule that matched this name, so a later
    // connect/udp_open to one of them passes (name-rule egress).
    if !effects.is_empty() {
        NET.with(|n| {
            if let Some(w) = n.borrow_mut().as_mut() {
                for ip in &ips {
                    // Never admit a floor-blocked IP via a name rule (DNS rebinding
                    // to loopback/RFC1918/metadata); the floor still wins.
                    if w.policy.floor_denied(*ip) {
                        continue;
                    }
                    if w.dyn_allow.len() >= NET_DYN_ALLOW_MAX && !w.dyn_allow.contains_key(ip) {
                        continue;
                    }
                    w.dyn_allow.entry(*ip).or_default().extend(effects.iter().cloned());
                }
            }
        });
    }
    ips.iter().map(Ipv4Addr::to_string).collect()
}

/// Open a UDP flow to an already-resolved IPv4 `host:port`. Returns a flow id, or
/// `-1` if networking is off, the host is not IPv4, or the policy refuses it.
pub fn udp_open(host: &str, port: u16) -> i64 {
    let Ok(ip) = host.parse::<Ipv4Addr>() else {
        return -1;
    };
    NET.with(|n| {
        let mut borrow = n.borrow_mut();
        let Some(w) = borrow.as_mut() else { return -1 };
        let ok = w.policy.allows(NetProto::Udp, ip, port)
            || (!w.policy.floor_denied(ip) && w.dyn_allows(NetProto::Udp, ip, port));
        if !ok {
            return -1;
        }
        if w.live.load(Ordering::Relaxed) >= NET_CONNS_MAX {
            return -1;
        }
        let id = w.next_id;
        w.next_id += 1;
        let (send_tx, send_rx) = channel(NET_UDP_SEND_QUEUE_CAP);
        w.udps.insert(id, UdpFlow { send_tx });
        w.live.fetch_add(1, Ordering::Relaxed);
        let ev = w.ev_tx.clone();
        let live = w.live.clone();
        runtime().spawn(udp_task(id, ip, port, send_rx, ev, live));
        id as i64
    })
}

/// Queue a datagram on a UDP flow. Dropped if the flow's send queue is full — UDP
/// is unreliable, so loss under flood is within its semantics (and bounds memory).
pub fn udp_send(id: u64, bytes: Vec<u8>) {
    NET.with(|n| {
        if let Some(w) = n.borrow().as_ref() {
            if let Some(f) = w.udps.get(&id) {
                let _ = f.send_tx.try_send(bytes);
            }
        }
    });
}

/// Close a UDP flow (dropping the send sender ends its task).
pub fn udp_close(id: u64) {
    NET.with(|n| {
        if let Some(w) = n.borrow_mut().as_mut() {
            w.udps.remove(&id);
        }
    });
}

async fn conn_task(
    id: u64,
    ip: Ipv4Addr,
    port: u16,
    mut write_rx: UnboundedReceiver<WriteCmd>,
    ev: Sender<NetEvent>,
    live: Arc<AtomicUsize>,
    buffered: Arc<AtomicUsize>,
) {
    // Release the live-connection slot whenever this task exits, by any path.
    let _slot = LiveSlot(live);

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
                let len = d.len();
                let result = wr.write_all(&d).await;
                buffered.fetch_sub(len, Ordering::Relaxed);
                if result.is_err() {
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

/// One UDP flow: bind an ephemeral socket, connect it to the peer so send/recv are
/// bound to that address, then pump datagrams both ways until the flow closes.
async fn udp_task(
    id: u64,
    ip: Ipv4Addr,
    port: u16,
    mut send_rx: Receiver<Vec<u8>>,
    ev: Sender<NetEvent>,
    live: Arc<AtomicUsize>,
) {
    let _slot = LiveSlot(live);
    let sock = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await {
        Ok(s) => s,
        Err(_) => {
            let _ = ev.send(NetEvent::UdpClose(id, true)).await;
            return;
        }
    };
    if sock.connect((ip, port)).await.is_err() {
        let _ = ev.send(NetEvent::UdpClose(id, true)).await;
        return;
    }
    let mut buf = vec![0u8; NET_READ_CHUNK_BYTES];
    loop {
        tokio::select! {
            cmd = send_rx.recv() => match cmd {
                Some(d) => { let _ = sock.send(&d).await; }
                None => break, // flow closed (send sender dropped)
            },
            recv = sock.recv(&mut buf) => match recv {
                Ok(n) => {
                    if ev.send(NetEvent::UdpData(id, buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = ev.send(NetEvent::UdpClose(id, true)).await;
                    break;
                }
            },
        }
    }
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
            match e {
                NetEvent::Close(id, _) => {
                    w.conns.remove(id);
                }
                NetEvent::UdpClose(id, _) => {
                    w.udps.remove(id);
                }
                _ => {}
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
        NetEvent::UdpData(id, data) => {
            let context = cs.get_current_context();
            super::inject_array_buffer(cs, context, "__nd_data", data);
            let _ = super::run_script(
                cs,
                "net-ev",
                &format!("__netUdpDeliver({id},'message',globalThis.__nd_data)"),
            );
        }
        NetEvent::UdpClose(id, err) => {
            let _ = super::run_script(cs, "net-ev", &format!("__netUdpDeliver({id},'close',{err})"));
        }
    }
}
