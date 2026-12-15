//! Operator console for resident tab guests.
//!
//! A `server`-mode guest has a serial console (`vm.onOutput`). This module lets
//! an operator watch it live, and — when the tab opts in — feed it input, over a
//! local Unix-domain control socket.
//!
//! The module splits in two:
//!
//! - [`ConsoleHub`] / [`ConsoleRegistry`] are the portable fan-out: plain
//!   channels and maps, compiled on every platform, so a server-mode tab builds
//!   anywhere. A tab on a non-unix host simply has no way to attach.
//! - The `control` submodule is the Unix-domain-socket transport (listener,
//!   per-client handler, and the `nano-rs worker console` attach client). It is
//!   peer-uid authorized and compiled only on unix — gated once, on the module.
//!
//! Trust model: the control socket is a Unix-domain socket with `0600`
//! permissions in a private per-uid `0700` directory, so the OS user that owns
//! the daemon is the only principal that can attach. No TCP, no network, no
//! bearer auth — the filesystem is the gate. Writing guest stdin is
//! root-equivalent and stays behind the tab's explicit `console_allow_write`.
//!
//! Activation is lazy: the per-pool `ConsoleHub` holds no clients until an
//! operator attaches, and the worker only pumps an idle guest while at least one
//! client is attached. A console-enabled tab with nobody watching costs a
//! periodic flag check, nothing more.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// Cap on buffered operator input awaiting delivery to the guest. Bounds memory
/// if the guest is frozen between pumps while an operator types/pastes. Oldest
/// bytes are dropped past this.
const CONSOLE_INPUT_BYTES_MAX: usize = 64 * 1024;

/// Fan-out point for one server pool's console output. Lives in an `Arc`, shared
/// between the pool's worker threads (which broadcast) and the control-socket
/// task (which registers clients). Portable: no OS-socket dependency.
pub struct ConsoleHub {
    clients: Mutex<HashMap<u64, UnboundedSender<Vec<u8>>>>,
    next_id: AtomicU64,
    /// Whether operator input is forwarded to the guest (`vm.write`). Root-equivalent,
    /// so default off; set from the manifest's `console_allow_write`.
    allow_write: bool,
    /// Operator keystrokes awaiting delivery to the guest on the next pump.
    input: Mutex<Vec<u8>>,
}

impl Default for ConsoleHub {
    fn default() -> Self {
        Self::new(false)
    }
}

impl ConsoleHub {
    pub fn new(allow_write: bool) -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            allow_write,
            input: Mutex::new(Vec::new()),
        }
    }

    /// Whether this hub accepts operator input for the guest.
    pub fn allow_write(&self) -> bool {
        self.allow_write
    }

    /// Buffer operator input for the guest. No-op unless `allow_write`. Bounded:
    /// past `CONSOLE_INPUT_BYTES_MAX` the oldest bytes are dropped.
    pub fn push_input(&self, bytes: &[u8]) {
        if !self.allow_write || bytes.is_empty() {
            return;
        }
        let mut buf = self.input.lock().unwrap_or_else(|e| e.into_inner());
        buf.extend_from_slice(bytes);
        if buf.len() > CONSOLE_INPUT_BYTES_MAX {
            let overflow = buf.len() - CONSOLE_INPUT_BYTES_MAX;
            buf.drain(0..overflow);
        }
    }

    /// Take all buffered operator input, clearing the buffer.
    pub fn drain_input(&self) -> Vec<u8> {
        let mut buf = self.input.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *buf)
    }

    /// True while at least one operator is attached. The worker checks this to
    /// decide whether to pump an otherwise-idle guest.
    pub fn is_attached(&self) -> bool {
        !self.lock().is_empty()
    }

    /// Register a client, returning its id and the receiver the control task
    /// drains. The id is passed back to `deregister` on disconnect.
    pub fn register(&self) -> (u64, UnboundedReceiver<Vec<u8>>) {
        let (tx, rx) = unbounded_channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(id, tx);
        (id, rx)
    }

    pub fn deregister(&self, id: u64) {
        self.lock().remove(&id);
    }

    /// Push console bytes to every attached client, dropping any whose receiver
    /// has closed (its operator disconnected).
    pub fn broadcast(&self, bytes: &str) {
        if bytes.is_empty() {
            return;
        }
        let payload = bytes.as_bytes().to_vec();
        self.lock().retain(|_, tx| tx.send(payload.clone()).is_ok());
    }

    /// Lock the client map, recovering the guard if a holder panicked (a poisoned
    /// mutex is not a reason to crash the daemon over a debug console).
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, UnboundedSender<Vec<u8>>>> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Per-worker console hubs keyed by app hostname: `hubs[worker_id]`. Built from
/// the server-mode tab pools that have `console_enabled`, and handed to the
/// control-socket task. A single-worker pool has a one-element vec.
pub type ConsoleRegistry = HashMap<String, Vec<Arc<ConsoleHub>>>;

#[cfg(test)]
mod hub_tests {
    use super::ConsoleHub;
    use std::sync::Arc;
    use std::thread;

    /// Exercise the hub's shared state from many threads at once (the real split:
    /// worker threads broadcast/drain input while the control task registers and
    /// deregisters clients). Asserts it neither deadlocks nor panics and that the
    /// client set is empty once every reader has detached.
    #[test]
    fn concurrent_register_broadcast_input() {
        let hub = Arc::new(ConsoleHub::new(true));
        let iterations: usize = 2_000;
        let mut handles = Vec::new();

        // Readers: register, drain whatever arrived, deregister. Bounded loop.
        for _ in 0..6 {
            let h = hub.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..iterations {
                    let (id, mut rx) = h.register();
                    while rx.try_recv().is_ok() {}
                    h.deregister(id);
                }
            }));
        }
        // Broadcasters + input writers.
        for _ in 0..4 {
            let h = hub.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..iterations {
                    h.broadcast("x");
                    h.push_input(b"abc");
                    let _ = h.drain_input();
                    let _ = h.is_attached();
                }
            }));
        }

        for handle in handles {
            handle.join().expect("worker thread panicked");
        }
        assert!(!hub.is_attached(), "all readers deregistered, hub must be empty");
        assert!(hub.drain_input().len() <= 64 * 1024, "input buffer stays bounded");
    }
}

#[cfg(unix)]
pub use control::{attach_console, default_control_socket, serve_console_control};

/// Unix-domain control socket + attach client. Gated once here; everything inside
/// is unix-only, so no per-item `#[cfg(unix)]` is needed. The portable
/// [`ConsoleHub`] above is reached via `super`.
#[cfg(unix)]
mod control {
    use super::ConsoleRegistry;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tracing::{info, warn};

    /// Max bytes read from a client's attach request line. Bounds a hostile client
    /// that sends an unterminated line.
    const ATTACH_LINE_BYTES_MAX: usize = 1024;

    /// Ctrl-] — detaches an interactive (raw-mode) console. Needed because raw
    /// mode turns off signal generation, so Ctrl-C now reaches the guest instead
    /// of killing this client.
    const DETACH_BYTE: u8 = 0x1d;

    /// Puts stdin into raw input mode for an interactive attach: no canonical line
    /// buffering, no local echo (the guest echoes), no signal generation (so
    /// Ctrl-C reaches the guest), and no CR->NL translation. Output processing is
    /// left on, so the guest's `\n` still maps to `\r\n` and lines don't staircase.
    /// The original terminal settings are restored on drop.
    struct RawTty {
        fd: std::os::unix::io::RawFd,
        saved: libc::termios,
    }

    impl RawTty {
        /// Engage raw mode on stdin, or `None` if stdin is not a TTY.
        fn enable() -> Option<Self> {
            Self::enable_fd(libc::STDIN_FILENO)
        }

        /// Engage raw input mode on `fd`, or `None` if it is not a TTY or termios
        /// fails. Clears canonical mode, echo, signals and CR->NL; leaves output
        /// processing on. `fd`-parameterized so it is testable against a pty.
        fn enable_fd(fd: std::os::unix::io::RawFd) -> Option<Self> {
            // SAFETY: isatty/tcgetattr accept any fd; `saved` is a POD out-param.
            if unsafe { libc::isatty(fd) } != 1 {
                return None;
            }
            let mut saved: libc::termios = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
                return None;
            }
            let mut raw = saved;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
            raw.c_iflag &= !(libc::ICRNL | libc::IXON);
            // SAFETY: `raw` is derived from a valid termios; TCSANOW applies now.
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
                return None;
            }
            Some(Self { fd, saved })
        }
    }

    impl Drop for RawTty {
        fn drop(&mut self) {
            // SAFETY: restore the exact termios captured in `enable`. Best-effort:
            // nothing useful to do if the restore itself fails.
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
            }
        }
    }

    /// Effective uid of this process. The control socket, its directory, and every
    /// peer that connects must match it — the socket carries root-equivalent guest
    /// console access, so only the daemon's own user may touch it.
    fn current_euid() -> u32 {
        // SAFETY: geteuid() is always successful and takes no arguments.
        unsafe { libc::geteuid() }
    }

    fn io_error(message: impl Into<String>) -> std::io::Error {
        std::io::Error::other(message.into())
    }

    /// Return the uid of a connected peer, for authorizing control-socket clients.
    /// Linux carries peer credentials via `SO_PEERCRED`; macOS/BSD via `getpeereid`
    /// (the `libc` crate only declares `getpeereid` for the BSD/macOS targets).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn peer_uid(fd: std::os::unix::io::RawFd) -> std::io::Result<u32> {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: fd is a live connected Unix-socket fd owned by the caller; cred and
        // len are valid out-params sized for SO_PEERCRED's struct ucred.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut libc::ucred as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(cred.uid)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn peer_uid(fd: std::os::unix::io::RawFd) -> std::io::Result<u32> {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: fd is a live connected Unix-socket fd owned by the caller; uid/gid
        // are valid out-params. getpeereid is the macOS/BSD peer-credential call.
        let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(uid)
    }

    /// Require `path` to be owned by the current euid, refusing otherwise. Used on
    /// the socket and its directory so a file planted by another user is never used.
    fn require_owned_by_euid(path: &Path) -> std::io::Result<()> {
        let meta = std::fs::metadata(path)?;
        if meta.uid() != current_euid() {
            return Err(io_error(format!(
                "{} is not owned by the current user (uid {})",
                path.display(),
                current_euid()
            )));
        }
        Ok(())
    }

    /// Default control-socket path. `$NANO_CONTROL_SOCK` wins if set (the operator
    /// then owns its placement). Otherwise the socket lives in a private, per-uid
    /// `0700` directory under `$XDG_RUNTIME_DIR` (or the temp dir) — never directly
    /// in a shared, world-writable `/tmp`, which would allow socket squatting.
    pub fn default_control_socket() -> PathBuf {
        if let Ok(p) = std::env::var("NANO_CONTROL_SOCK") {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join(format!("nano-rs-{}", current_euid()))
            .join("control.sock")
    }

    /// Ensure the socket's parent directory exists, is owned by the current user,
    /// and is accessible to no one else (`0700`). Creating the directory `0700`
    /// closes the squatting window; the owner + mode check refuses a pre-existing
    /// directory another user controls. Fatal — the caller must not serve on failure.
    fn prepare_socket_dir(socket_path: &Path) -> std::io::Result<()> {
        let dir = socket_path
            .parent()
            .ok_or_else(|| io_error(format!("socket path {} has no parent", socket_path.display())))?;
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let meta = std::fs::metadata(dir)?;
        if meta.uid() != current_euid() {
            return Err(io_error(format!(
                "console directory {} is not owned by the current user",
                dir.display()
            )));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io_error(format!(
                "console directory {} is accessible by other users (mode {:o}); must be 0700",
                dir.display(),
                meta.permissions().mode() & 0o777
            )));
        }
        Ok(())
    }

    /// Serve the console control socket until the process exits. Binds `socket_path`
    /// as a `0600` Unix socket and attaches each client to the hub it names.
    pub async fn serve_console_control(
        registry: Arc<ConsoleRegistry>,
        socket_path: PathBuf,
        shutdown: crate::signal::ShutdownState,
    ) -> std::io::Result<()> {
        crate::assert_precondition!(!registry.is_empty(), "console control served with no hubs");
        // Unix socket paths are bounded by sun_path (104 on macOS, 108 on Linux).
        // Fail clearly up front rather than with a cryptic bind error.
        if socket_path.as_os_str().len() >= 100 {
            return Err(io_error(format!(
                "console socket path {} is too long for a Unix socket; set NANO_CONTROL_SOCK to a shorter path",
                socket_path.display()
            )));
        }
        // The socket's directory must be private to this user before we bind, or the
        // 0600 socket could sit in a directory others can rename/replace.
        prepare_socket_dir(&socket_path)?;
        // A stale socket from a previous run would block bind; the directory is ours
        // (checked above), so removing a leftover entry here is safe.
        let _ = tokio::fs::remove_file(&socket_path).await;
        let listener = UnixListener::bind(&socket_path)?;
        // Lock the socket to owner-only. Fatal on failure: an unrestricted control
        // socket is worse than no console, so we refuse to serve.
        if let Err(e) =
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&socket_path);
            return Err(io_error(format!(
                "could not set 0600 on console socket {}: {e}",
                socket_path.display()
            )));
        }
        info!("console control socket listening at {}", socket_path.display());

        // Poll the shutdown flag alongside accept so the task stops with the daemon
        // (ShutdownState exposes a flag, not a signal). 1s latency is fine for a
        // control socket.
        let mut shutdown_tick = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            let (stream, _addr) = tokio::select! {
                accepted = listener.accept() => accepted?,
                _ = shutdown_tick.tick() => {
                    if shutdown.is_shutting_down() {
                        info!("console control socket shutting down");
                        let _ = tokio::fs::remove_file(&socket_path).await;
                        return Ok(());
                    }
                    continue;
                }
            };
            // Authorize the peer by uid: only the daemon's own user may attach, even
            // though the 0700 directory should already prevent anyone else binding in.
            match peer_uid(stream.as_raw_fd()) {
                Ok(uid) if uid == current_euid() => {}
                Ok(uid) => {
                    warn!("rejecting console client with uid {} (expected {})", uid, current_euid());
                    continue;
                }
                Err(e) => {
                    warn!("rejecting console client: cannot read peer uid: {}", e);
                    continue;
                }
            }
            let reg = registry.clone();
            tokio::spawn(async move {
                handle_console_client(stream, reg).await;
            });
        }
    }

    /// Handle one attached operator: read the `ATTACH <host>` line, register with the
    /// named hub, and stream its console bytes until either side closes. If the hub
    /// permits writes, client input after the attach line is forwarded to the guest;
    /// otherwise it is read and discarded (read-only).
    async fn handle_console_client(stream: UnixStream, registry: Arc<ConsoleRegistry>) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let (host, worker) = match read_attach_target(&mut reader).await {
            Some(t) => t,
            None => {
                let _ = write_half
                    .write_all(b"ERR expected 'ATTACH <host> [worker]'\n")
                    .await;
                return;
            }
        };
        let hubs = match registry.get(&host) {
            Some(h) => h,
            None => {
                let _ = write_half
                    .write_all(format!("ERR no console for host '{host}'\n").as_bytes())
                    .await;
                return;
            }
        };
        let hub = match hubs.get(worker) {
            Some(h) => h.clone(),
            None => {
                let _ = write_half
                    .write_all(
                        format!(
                            "ERR host '{host}' has no worker {worker} ({} worker(s))\n",
                            hubs.len()
                        )
                        .as_bytes(),
                    )
                    .await;
                return;
            }
        };

        let (id, mut rx) = hub.register();
        let mode = if hub.allow_write() { "read-write" } else { "read-only" };
        let _ = write_half
            .write_all(format!("OK attached to '{host}' worker {worker} ({mode})\n").as_bytes())
            .await;
        info!("console client {} attached to {} worker {} ({})", id, host, worker, mode);

        let mut input = [0u8; 1024];
        loop {
            tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(bytes) => {
                        if write_half.write_all(&bytes).await.is_err() || write_half.flush().await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                read = reader.read(&mut input) => match read {
                    Ok(0) | Err(_) => break, // client closed
                    Ok(n) => hub.push_input(&input[..n]), // no-op unless allow_write
                },
            }
        }

        hub.deregister(id);
        info!("console client {} detached from {} worker {}", id, host, worker);
    }

    /// Read the first line and parse `ATTACH <host> [worker]`, returning
    /// `(host, worker_id)`. `worker_id` defaults to 0 when omitted (the common
    /// single-worker case). `None` if malformed or it exceeds `ATTACH_LINE_BYTES_MAX`.
    async fn read_attach_target(
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    ) -> Option<(String, usize)> {
        let mut line = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        loop {
            if line.len() >= ATTACH_LINE_BYTES_MAX {
                return None;
            }
            match reader.read(&mut byte).await {
                Ok(0) => return None,
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    line.push(byte[0]);
                }
                Err(_) => return None,
            }
        }
        let text = String::from_utf8(line).ok()?;
        let rest = text.trim().strip_prefix("ATTACH ")?.trim();
        if rest.is_empty() {
            return None;
        }
        let mut parts = rest.split_whitespace();
        let host = parts.next()?.to_string();
        // Optional worker index; absent means the single-worker default.
        let worker = match parts.next() {
            Some(w) => w.parse::<usize>().ok()?,
            None => 0,
        };
        Some((host, worker))
    }

    /// Client side (`nano-rs worker console <host>`): connect to the control socket,
    /// attach to `host`, and copy the guest console to stdout until disconnect.
    ///
    /// The socket and its directory must be owned by the current user (guards against
    /// connecting to one planted by another user). Guest output is untrusted, so by
    /// default control bytes other than tab/newline/carriage-return are stripped to
    /// defeat terminal-escape injection; `raw` passes the bytes through verbatim.
    ///
    /// When `write` is set, stdin is forwarded to the guest. On a TTY this puts
    /// the terminal in raw mode for an interactive session (no local echo,
    /// immediate keys, Ctrl-C to the guest, detach with Ctrl-]); off a TTY it is
    /// a plain byte copy. The daemon still enforces its own `allow_write` gate, so
    /// this only has effect against a tab that permits it.
    pub async fn attach_console(
        socket_path: &Path,
        host: &str,
        worker: usize,
        raw: bool,
        write: bool,
    ) -> anyhow::Result<()> {
        use anyhow::Context;
        crate::assert_precondition!(!host.is_empty(), "console host must not be empty");

        require_owned_by_euid(socket_path).context("verify console socket ownership")?;
        if let Some(parent) = socket_path.parent() {
            require_owned_by_euid(parent).context("verify console socket directory ownership")?;
        }

        let stream = UnixStream::connect(socket_path)
            .await
            .with_context(|| format!("connect console control socket {}", socket_path.display()))?;
        let (mut rd, mut wr) = stream.into_split();
        wr.write_all(format!("ATTACH {host} {worker}\n").as_bytes())
            .await
            .context("send attach request")?;

        let mut stdout = tokio::io::stdout();
        let mut stdin = tokio::io::stdin();
        let mut obuf = [0u8; 4096];
        let mut ibuf = [0u8; 1024];
        let mut sanitizer = ConsoleSanitizer::new();
        let mut clean = String::with_capacity(obuf.len());
        let mut forward = write;
        // On a TTY in write mode, go raw so keystrokes reach the guest at once,
        // the terminal stops echoing (and stops echoing its own replies to the
        // guest's cursor-position queries), and Ctrl-C reaches the guest. Held in
        // a binding so the terminal is restored when this returns (incl. on error
        // or panic). Detach shifts from Ctrl-C to Ctrl-].
        let raw_tty = if forward { RawTty::enable() } else { None };
        if raw_tty.is_some() {
            eprintln!("[console: raw mode — detach with Ctrl-]]");
        }
        loop {
            tokio::select! {
                r = rd.read(&mut obuf) => {
                    let n = r.context("read console stream")?;
                    if n == 0 {
                        break;
                    }
                    let out: &[u8] = if raw {
                        &obuf[..n]
                    } else {
                        clean.clear();
                        sanitizer.push(&obuf[..n], &mut clean);
                        clean.as_bytes()
                    };
                    stdout.write_all(out).await.context("write console to stdout")?;
                    stdout.flush().await.context("flush console stdout")?;
                }
                r = stdin.read(&mut ibuf), if forward => {
                    match r {
                        Ok(0) => forward = false, // stdin closed; keep showing output
                        Ok(n) => {
                            // In raw mode, Ctrl-] detaches: forward anything before
                            // it, then stop. (In cooked mode Ctrl-C still kills the
                            // client via the terminal's own signal handling.)
                            let end = if raw_tty.is_some() {
                                ibuf[..n].iter().position(|&b| b == DETACH_BYTE)
                            } else {
                                None
                            };
                            let send = end.unwrap_or(n);
                            if send > 0 {
                                wr.write_all(&ibuf[..send]).await.context("forward stdin to guest")?;
                                wr.flush().await.context("flush stdin to guest")?;
                            }
                            if end.is_some() {
                                break;
                            }
                        }
                        Err(e) => return Err(anyhow::Error::new(e).context("read stdin")),
                    }
                }
            }
        }
        drop(raw_tty); // restore the terminal before the tail flush below
        if !raw {
            clean.clear();
            sanitizer.finish(&mut clean);
            if !clean.is_empty() {
                stdout.write_all(clean.as_bytes()).await.context("flush console tail")?;
                stdout.flush().await.context("flush console stdout")?;
            }
        }
        Ok(())
    }

    /// Stateful sanitizer for untrusted guest console output. It decodes UTF-8 across
    /// read boundaries, keeps tab/newline/carriage-return and printable code points,
    /// and drops every C0 (0x00–0x1F) and C1 (U+0080–U+009F) control plus DEL — so a
    /// hostile guest cannot drive the operator's terminal with ANSI/OSC/CSI, whether
    /// via ESC or a raw C1 introducer. Invalid UTF-8 becomes U+FFFD.
    struct ConsoleSanitizer {
        /// Incomplete trailing UTF-8 bytes carried to the next chunk (always < 4).
        pending: Vec<u8>,
    }

    impl ConsoleSanitizer {
        fn new() -> Self {
            Self { pending: Vec::new() }
        }

        /// Sanitize `input` (prepended with any carried bytes) into `out`.
        fn push(&mut self, input: &[u8], out: &mut String) {
            let mut buf = std::mem::take(&mut self.pending);
            buf.extend_from_slice(input);
            let mut i = 0;
            while i < buf.len() {
                match std::str::from_utf8(&buf[i..]) {
                    Ok(valid) => {
                        keep_printable(valid, out);
                        return;
                    }
                    Err(e) => {
                        let good = e.valid_up_to();
                        if good > 0 {
                            // SAFETY: valid_up_to() guarantees &buf[i..i+good] is UTF-8.
                            keep_printable(unsafe { std::str::from_utf8_unchecked(&buf[i..i + good]) }, out);
                            i += good;
                        }
                        match e.error_len() {
                            Some(bad) => {
                                out.push('\u{FFFD}');
                                i += bad;
                            }
                            None => {
                                // Genuine incomplete tail (< 4 bytes); carry to next read.
                                self.pending.extend_from_slice(&buf[i..]);
                                crate::assert_invariant!(
                                    self.pending.len() < 4,
                                    "console UTF-8 carry exceeds a single code point"
                                );
                                return;
                            }
                        }
                    }
                }
            }
        }

        /// At end of stream, surface any carried incomplete bytes as one U+FFFD.
        fn finish(&mut self, out: &mut String) {
            if !self.pending.is_empty() {
                out.push('\u{FFFD}');
                self.pending.clear();
            }
        }
    }

    /// Append the printable subset of `s` to `out`, dropping C0/C1 controls and DEL.
    fn keep_printable(s: &str, out: &mut String) {
        for c in s.chars() {
            let is_c1 = ('\u{80}'..='\u{9f}').contains(&c);
            let keep = c == '\t'
                || c == '\n'
                || c == '\r'
                || (c >= '\u{20}' && c != '\u{7f}' && !is_c1);
            if keep {
                out.push(c);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sanitize(chunks: &[&[u8]]) -> String {
            let mut s = ConsoleSanitizer::new();
            let mut out = String::new();
            for c in chunks {
                s.push(c, &mut out);
            }
            s.finish(&mut out);
            out
        }

        #[test]
        fn keeps_text_and_whitespace() {
            assert_eq!(sanitize(&[b"hello\tworld\r\n"]), "hello\tworld\r\n");
        }

        #[test]
        fn drops_esc_and_c0_controls() {
            // ESC [ 3 1 m  (ANSI color) -> ESC dropped, inert tail remains printable.
            let out = sanitize(&[b"\x1b[31mred\x1b[0m"]);
            assert!(!out.contains('\x1b'), "ESC must be stripped");
            assert_eq!(out, "[31mred[0m");
            // Bare C0 (BEL, NUL) dropped.
            assert_eq!(sanitize(&[b"a\x07b\x00c"]), "abc");
        }

        #[test]
        fn drops_c1_controls_even_as_utf8() {
            // U+009B (CSI) encodes as 0xC2 0x9B in UTF-8; must not survive.
            let out = sanitize(&[&[0xC2, 0x9B][..], b"31m"]);
            assert!(!out.contains('\u{9b}'), "C1 CSI must be stripped");
            assert_eq!(out, "31m");
        }

        #[test]
        fn utf8_split_across_chunks_is_preserved() {
            // "é" = 0xC3 0xA9, split between two reads.
            assert_eq!(sanitize(&[&[0xC3][..], &[0xA9][..]]), "é");
        }

        #[test]
        fn invalid_utf8_becomes_replacement() {
            // 0xFF is never valid UTF-8 -> U+FFFD, surrounding text kept.
            assert_eq!(sanitize(&[b"a\xffb"]), "a\u{FFFD}b");
        }

        #[test]
        fn incomplete_tail_at_eof_is_replacement() {
            // Lone lead byte with no continuation, flushed at stream end.
            assert_eq!(sanitize(&[&[0xC3][..]]), "\u{FFFD}");
        }

        // RawTty against a real pty slave: canonical mode, echo, signals and
        // CR->NL must turn off while the guard is held, and the original termios
        // must be restored on drop.
        #[test]
        fn raw_tty_flips_and_restores_termios() {
            let mut master: libc::c_int = 0;
            let mut slave: libc::c_int = 0;
            // SAFETY: valid out-params; null for name/termios/winsize is allowed.
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0, "openpty failed");

            let read_lflag = |fd| {
                let mut t: libc::termios = unsafe { std::mem::zeroed() };
                assert_eq!(unsafe { libc::tcgetattr(fd, &mut t) }, 0);
                (t.c_lflag, t.c_iflag)
            };
            let (before_l, _) = read_lflag(slave);
            assert_ne!(before_l & libc::ICANON, 0, "pty starts in canonical mode");

            {
                let _guard = RawTty::enable_fd(slave).expect("raw mode on pty slave");
                let (dl, di) = read_lflag(slave);
                assert_eq!(dl & (libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN), 0);
                assert_eq!(di & (libc::ICRNL | libc::IXON), 0);
            }

            // Canonical mode + echo must be back on after the guard drops (the
            // pty driver does not report every lflag bit identically across a
            // get/set cycle, so assert the meaningful flags, not bit-equality).
            let (after_l, after_i) = read_lflag(slave);
            assert_ne!(after_l & libc::ICANON, 0, "ICANON restored");
            assert_ne!(after_l & libc::ECHO, 0, "ECHO restored");
            assert_ne!(after_i & libc::ICRNL, 0, "ICRNL restored");
            // SAFETY: both fds are open and owned by this test.
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
        }
    }
}
