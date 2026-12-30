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
//! by hostname (looked up as a stand-in address, resolved by nano on connect).
//! Plain HTTP to a host with a secret is answered by `intercept`. Both TCP
//! directions are flow-controlled: host->guest reads block on the bounded event
//! queue (TCP backpressure to the server), and guest->host writes expose a
//! per-connection `buffered` byte count the guest's net stack reads to throttle,
//! with a hard cap that aborts a guest that ignores it. UDP is unreliable, so its
//! outbound queue drops on overflow rather than blocking.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc::{
    channel, unbounded_channel, Receiver, Sender, UnboundedReceiver, UnboundedSender,
};

use super::net_policy::{NetPolicy, NetProto};
use crate::outbound::Outbound;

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
/// First stand-in address handed out for an allowed name. 198.18.0.0/15 is
/// reserved for benchmarking, so it is never a real destination.
const STAND_IN_BASE: u32 = u32::from_be_bytes([198, 18, 0, 1]);
/// Size of the stand-in range.
const STAND_IN_MAX: usize = (1 << 17) - 2;
/// Buffer between the guest's side of an intercepted connection and nano's.
const INTERCEPT_BUFFER_BYTES: usize = 64 * 1024;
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
    /// Names the policy allows. Index `i` answers to stand-in address `base + i`,
    /// so the mapping is fixed for a given policy and never grows.
    names: Vec<String>,
    /// Client for intercepted requests; per worker so tenants never share one.
    client: Option<reqwest::Client>,
}

/// Where an allowed connection really goes.
enum Dest {
    Addr(Ipv4Addr),
    /// Resolved by nano, on the network runtime, when the connection opens.
    Name { host: String, allow_private: bool },
    /// Plain HTTP to a host with a secret: answered inside nano.
    Intercept { host: String, policy: Arc<Outbound>, client: reqwest::Client },
}

impl WorkerNet {
    fn stand_in_for(&self, name: &str) -> Option<Ipv4Addr> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let index = self.names.binary_search(&name).ok().filter(|i| *i < STAND_IN_MAX)?;
        Some(Ipv4Addr::from(STAND_IN_BASE + index as u32))
    }

    fn name_behind(&self, ip: Ipv4Addr) -> Option<&str> {
        let index = u32::from(ip).checked_sub(STAND_IN_BASE)? as usize;
        self.names.get(index).map(String::as_str)
    }

    /// Decide an outbound flow. `None` = refuse.
    fn route(&self, proto: NetProto, ip: Ipv4Addr, port: u16) -> Option<Dest> {
        let Some(name) = self.name_behind(ip) else {
            return self.policy.allows(proto, ip, port).then_some(Dest::Addr(ip));
        };
        if proto == NetProto::Tcp && port == 80 {
            if let (Some(policy), Some(client)) = (self.policy.secrets_for(name), &self.client) {
                return Some(Dest::Intercept {
                    host: name.to_string(),
                    policy: policy.clone(),
                    client: client.clone(),
                });
            }
        }
        let listed = self
            .policy
            .name_effects(name)
            .iter()
            .any(|(p, ports)| *p == proto && (ports.is_empty() || ports.contains(&port)));
        listed.then(|| Dest::Name {
            host: name.to_string(),
            allow_private: self.policy.allow_private,
        })
    }
}

/// Resolve and pick addresses for a named destination.
async fn resolve(host: &str, port: u16, allow_private: bool) -> std::io::Result<Vec<SocketAddr>> {
    if allow_private {
        return Ok(tokio::net::lookup_host((host, port)).await?.collect());
    }
    crate::outbound::resolve_public(host, port).await
}

thread_local! {
    static NET: RefCell<Option<WorkerNet>> = const { RefCell::new(None) };
}

/// Arm guest networking for this worker thread with its policy. Call once at boot,
/// only when the policy actually allows something (else leave networking off).
pub fn init_worker(policy: NetPolicy) {
    let (ev_tx, ev_rx) = channel(NET_EVENT_QUEUE_CAP);
    let names = policy.names();
    let client = match &policy.outbound {
        Some(outbound) if !outbound.secrets().is_empty() => crate::outbound::client(true)
            .map_err(|e| tracing::error!("wasm-vm: no client for intercepted requests: {e}"))
            .ok(),
        _ => None,
    };
    NET.with(|n| {
        *n.borrow_mut() = Some(WorkerNet {
            policy,
            next_id: 1,
            conns: HashMap::new(),
            udps: HashMap::new(),
            ev_tx,
            ev_rx,
            live: Arc::new(AtomicUsize::new(0)),
            names,
            client,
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
        let Some(dest) = w.route(NetProto::Tcp, ip, port) else { return -1 };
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
        runtime().spawn(conn_task(id, dest, port, write_rx, ev, live, buffered));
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

/// Resolve a name for the guest. A name the policy allows gets its stand-in
/// address at once, without touching DNS; the real lookup happens when the
/// connection opens. Any other name resolves only under an explicit port-53 rule
/// or `allow_all`, so the host resolver is not a side channel.
pub fn lookup(name: &str) -> Vec<String> {
    let (stand_in, dns_any) = NET.with(|n| {
        n.borrow()
            .as_ref()
            .map_or((None, false), |w| (w.stand_in_for(name), w.policy.allows_dns()))
    });
    if let Some(ip) = stand_in {
        return vec![ip.to_string()];
    }
    if !dns_any {
        return Vec::new();
    }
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

/// Open a UDP flow to an already-resolved IPv4 `host:port`. Returns a flow id, or
/// `-1` if networking is off, the host is not IPv4, or the policy refuses it.
pub fn udp_open(host: &str, port: u16) -> i64 {
    let Ok(ip) = host.parse::<Ipv4Addr>() else {
        return -1;
    };
    NET.with(|n| {
        let mut borrow = n.borrow_mut();
        let Some(w) = borrow.as_mut() else { return -1 };
        let Some(dest) = w.route(NetProto::Udp, ip, port) else { return -1 };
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
        runtime().spawn(udp_task(id, dest, port, send_rx, ev, live));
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
    dest: Dest,
    port: u16,
    write_rx: UnboundedReceiver<WriteCmd>,
    ev: Sender<NetEvent>,
    live: Arc<AtomicUsize>,
    buffered: Arc<AtomicUsize>,
) {
    // Release the live-connection slot whenever this task exits, by any path.
    let _slot = LiveSlot(live);

    let connected = match dest {
        Dest::Intercept { host, policy, client } => {
            let (guest, nano) = tokio::io::duplex(INTERCEPT_BUFFER_BYTES);
            // Ends when either side drops its half.
            tokio::spawn(super::intercept::serve(nano, client, policy, host));
            let _ = ev.send(NetEvent::Connect(id)).await;
            return pump(id, guest, write_rx, ev, buffered).await;
        }
        Dest::Addr(ip) => {
            tokio::time::timeout(NET_CONNECT_TIMEOUT, TcpStream::connect((ip, port))).await
        }
        Dest::Name { host, allow_private } => {
            tokio::time::timeout(NET_CONNECT_TIMEOUT, async {
                TcpStream::connect(resolve(&host, port, allow_private).await?.as_slice()).await
            })
            .await
        }
    };
    let Ok(Ok(stream)) = connected else {
        let _ = ev.send(NetEvent::Close(id, true)).await;
        return;
    };
    let _ = ev.send(NetEvent::Connect(id)).await;
    pump(id, stream, write_rx, ev, buffered).await;
}

/// Move bytes both ways between the guest's connection and `stream`.
async fn pump<S>(
    id: u64,
    stream: S,
    mut write_rx: UnboundedReceiver<WriteCmd>,
    ev: Sender<NetEvent>,
    buffered: Arc<AtomicUsize>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(stream);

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
    dest: Dest,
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
    let connected = match dest {
        Dest::Addr(ip) => sock.connect((ip, port)).await,
        Dest::Name { host, allow_private } => match resolve(&host, port, allow_private).await {
            // The socket is IPv4.
            Ok(found) => match found.iter().find(|a| a.is_ipv4()) {
                Some(addr) => sock.connect(addr).await,
                None => Err(std::io::ErrorKind::AddrNotAvailable.into()),
            },
            Err(e) => Err(e),
        },
        Dest::Intercept { .. } => Err(std::io::ErrorKind::Unsupported.into()),
    };
    if connected.is_err() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbound::OutboundConfig;
    use std::time::Instant;

    fn arm(allow: &[String], secret_host: Option<String>) -> String {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s");
        std::fs::write(&file, "real-credential-0123456789").unwrap();
        let secrets = match secret_host {
            Some(host) => serde_json::json!({ "KEY": { "host": host, "file": file } }),
            None => serde_json::json!({}),
        };
        let config: OutboundConfig =
            serde_json::from_value(serde_json::json!({ "allow": allow, "secrets": secrets })).unwrap();
        let outbound = config.resolve("guest.test").unwrap();
        let mark = outbound.placeholders().next().map(|p| p.1.to_string()).unwrap_or_default();
        init_worker(NetPolicy::from_outbound(Arc::new(outbound)));
        mark
    }

    /// Collect what the guest would receive on `id` until the connection ends.
    fn read_until_closed(id: i64) -> (String, bool) {
        let (mut data, start) = (Vec::new(), Instant::now());
        while start.elapsed() < Duration::from_secs(10) {
            let event = NET.with(|n| n.borrow_mut().as_mut().unwrap().ev_rx.try_recv());
            match event {
                Ok(NetEvent::Data(i, d)) if i as i64 == id => data.extend(d),
                Ok(NetEvent::End(_)) => return (String::from_utf8_lossy(&data).into(), false),
                Ok(NetEvent::Close(_, reset)) => return (String::from_utf8_lossy(&data).into(), reset),
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        panic!("connection {id} never ended");
    }

    #[test]
    fn allowed_names_get_fixed_stand_ins_and_repeats_cost_nothing() {
        arm(&["b.test".into(), "a.test:5432".into()], None);
        let a = lookup("A.test.");
        assert_eq!(a, vec!["198.18.0.1"]);
        assert_eq!(lookup("b.test"), vec!["198.18.0.2"]);
        assert!(lookup("evil.test").is_empty(), "unlisted names do not resolve");
        assert!(lookup("secret-data.evil.test").is_empty());
        for _ in 0..100_000 {
            lookup("a.test");
        }
        NET.with(|n| assert_eq!(n.borrow().as_ref().unwrap().names.len(), 2));
    }

    #[test]
    fn a_stand_in_admits_only_its_own_name_and_port() {
        arm(&["a.test:5432".into(), "udp://a.test:123".into()], None);
        assert!(connect("198.18.0.1", 5432) > 0);
        assert_eq!(connect("198.18.0.1", 443), -1);
        assert_eq!(connect("198.18.0.2", 5432), -1, "no name behind it");
        assert_eq!(connect("8.8.8.8", 5432), -1, "raw addresses are not listed");
        assert_eq!(udp_open("198.18.0.1", 53), -1);
        assert!(udp_open("198.18.0.1", 123) > 0);
        assert_eq!(connect("169.254.169.254", 80), -1);
    }

    #[test]
    fn a_listed_private_address_is_reachable_and_nothing_else_is() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = listener.accept().unwrap().0.write_all(b"hello");
        });
        arm(&[format!("127.0.0.1:{port}")], None);
        assert_eq!(connect("127.0.0.1", port.wrapping_add(1)), -1);
        assert_eq!(connect("10.0.0.1", port), -1);
        let id = connect("127.0.0.1", port);
        assert_eq!(read_until_closed(id).0, "hello");
    }

    #[test]
    fn a_name_that_resolves_to_an_internal_address_is_reset() {
        arm(&["ip6-localhost:80".into()], None);
        let id = connect("198.18.0.1", 80);
        assert!(id > 0);
        assert!(read_until_closed(id).1, "must be reset, not connected");
    }

    #[test]
    fn plain_http_to_a_bound_host_is_answered_by_nano_with_the_real_secret() {
        // An HTTPS origin that reports the credential's length, not its text.
        let cert = rcgen::generate_simple_self_signed(vec!["api.test".to_string()]).unwrap();
        let root = reqwest::Certificate::from_der(cert.cert.der()).unwrap();
        let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(
            cert.key_pair.serialize_der().into(),
        );
        #[allow(deprecated)] // the ring provider is what reqwest uses here
        let tls = tokio_rustls::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let listener = runtime().block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        runtime().spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let Ok(mut s) = acceptor.accept(tcp).await else { continue };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let got = String::from_utf8_lossy(&buf[..n]).to_string();
                let good = got.contains("Bearer real-credential-0123456789");
                let body = format!("authorized={good} {got}");
                let head = format!(
                    "HTTP/1.1 200 OK\r\nLocation: https://api.test:{}/next\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    addr.port(),
                    body.len()
                );
                let _ = s.write_all(format!("{head}{body}").as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });

        let mark = arm(&[], Some(format!("api.test:{}", addr.port())));
        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("api.test", addr)
            .add_root_certificate(root)
            .build()
            .unwrap();
        NET.with(|n| n.borrow_mut().as_mut().unwrap().client = Some(client));

        let ip = lookup("api.test").remove(0);
        let ask = |host: &str| {
            let id = connect(&ip, 80);
            assert!(id > 0);
            let text = format!(
                "GET /v1 HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {mark}\r\nConnection: close\r\n\r\n"
            );
            write(id as u64, text.into_bytes());
            read_until_closed(id).0
        };
        let answer = ask("api.test");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("authorized=true"), "{answer}");
        assert!(!answer.contains("real-credential"), "echo must be scrubbed: {answer}");
        assert!(answer.contains("location: http://api.test/next"), "{answer}");
        assert!(ask("other.test").starts_with("HTTP/1.1 421"));
    }
}
