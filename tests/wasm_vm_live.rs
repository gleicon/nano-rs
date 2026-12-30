//! Live wasm-vm integration tests (exec + resident server).
//!
//! These boot a real ~12 MB unkernel (Linux-in-WASM) guest, which is too large
//! to commit, so the test is *opt-in*: it runs only when both env vars point at a
//! kernel wasm and a loader bundle on disk, and otherwise prints a skip line and
//! passes. This keeps `cargo test` green on a machine without the image while
//! still giving a one-command end-to-end check.
//!
//! Build the bundle with `scripts/build-wasm-vm-bundle.sh`, then run:
//!
//! ```text
//! NANO_WASM_VM_KERNEL=/path/to/dist/unkernel.wasm \
//! NANO_WASM_VM_BUNDLE=/path/to/unkernel.bundle.fetch.js \
//!   cargo test --test wasm_vm_live -- --nocapture
//! ```

use nano::worker::wasm_vm::{run_wasm_vm, ResidentGuest, WasmVmConfig};

/// Read the image paths from the environment, or return `None` with a skip line.
fn image_paths() -> Option<(Vec<u8>, String)> {
    let wasm_path = std::env::var("NANO_WASM_VM_KERNEL").ok()?;
    let bundle_path = std::env::var("NANO_WASM_VM_BUNDLE").ok()?;
    if wasm_path.is_empty() || bundle_path.is_empty() {
        return None;
    }
    let wasm = std::fs::read(&wasm_path)
        .unwrap_or_else(|e| panic!("read NANO_WASM_VM_KERNEL {wasm_path}: {e}"));
    let bundle = std::fs::read_to_string(&bundle_path)
        .unwrap_or_else(|e| panic!("read NANO_WASM_VM_BUNDLE {bundle_path}: {e}"));
    assert!(!wasm.is_empty(), "kernel wasm is empty");
    assert!(!bundle.is_empty(), "loader bundle is empty");
    Some((wasm, bundle))
}

/// A generous per-run budget: a cold boot of a Linux guest is seconds.
fn live_config() -> WasmVmConfig {
    WasmVmConfig {
        boot_timeout_ms: 60_000,
        ..WasmVmConfig::default()
    }
}

#[test]
fn exec_runs_command_to_completion() {
    let Some((wasm, bundle)) = image_paths() else {
        eprintln!("SKIP exec_runs_command_to_completion: set NANO_WASM_VM_KERNEL + NANO_WASM_VM_BUNDLE");
        return;
    };
    let config = WasmVmConfig {
        command: "echo NANO_LIVE_OK; uname -s".to_string(),
        ..live_config()
    };
    let outcome = run_wasm_vm(&wasm, &bundle, None, &config).expect("exec boot");
    assert!(
        outcome.is_success(),
        "exec did not succeed: completed={} err={:?} result={:?}",
        outcome.completed,
        outcome.error,
        outcome.exit_result_json
    );
    assert!(
        outcome.guest_output.contains("NANO_LIVE_OK"),
        "guest output missing marker: {:?}",
        outcome.guest_output
    );
    assert!(
        outcome.guest_output.contains("Linux"),
        "guest uname -s not Linux: {:?}",
        outcome.guest_output
    );
}

#[test]
fn server_resident_fetch_and_multivalue_set_cookie() {
    let Some((wasm, bundle)) = image_paths() else {
        eprintln!("SKIP server_resident_fetch_and_multivalue_set_cookie: set NANO_WASM_VM_KERNEL + NANO_WASM_VM_BUNDLE");
        return;
    };
    // A busybox responder that answers one request with a 200, a body, and two
    // distinct Set-Cookie headers — the multi-value header case. `nc -l` serves a
    // single connection, so the responder loops to survive the warm-up probes the
    // resident boot issues before this fetch.
    let body = "hello-live-resident";
    let server_command = format!(
        "while true; do {{ printf 'HTTP/1.1 200 OK\\r\\nContent-Type: text/plain\\r\\nSet-Cookie: a=1\\r\\nSet-Cookie: b=2\\r\\nContent-Length: {len}\\r\\nConnection: close\\r\\n\\r\\n{body}'; }} | nc -l -p 8080; done &",
        len = body.len(),
    );

    let config = WasmVmConfig {
        command: server_command.clone(),
        ..live_config()
    };
    let mut guest = ResidentGuest::boot(&wasm, &bundle, &server_command, None, &config)
        .expect("resident boot");

    let outcome = guest.fetch("GET", "http://localhost:8080/live", &[], None);
    assert!(
        outcome.completed,
        "resident fetch did not complete: err={:?}",
        outcome.error
    );
    assert_eq!(outcome.status, 200, "unexpected status; err={:?}", outcome.error);
    assert_eq!(
        String::from_utf8_lossy(&outcome.body),
        body,
        "unexpected body"
    );

    // Multi-value header proof: the two Set-Cookie headers must each survive as
    // their own pair, not be collapsed into one comma-joined value. This is the
    // end-to-end check of the response-header pipeline (guest -> bundle Headers ->
    // __reqHeaders JSON -> Rust pairs).
    let set_cookies: Vec<&str> = outcome
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, value)| value.as_str())
        .collect();
    eprintln!("set-cookie pairs seen: {set_cookies:?}");
    assert!(
        set_cookies.iter().any(|v| v.contains("a=1")),
        "missing first cookie; headers={:?}",
        outcome.headers
    );
    assert!(
        set_cookies.iter().any(|v| v.contains("b=2")),
        "missing second cookie; headers={:?}",
        outcome.headers
    );
    assert_eq!(
        set_cookies.len(),
        2,
        "Set-Cookie values were not preserved as two separate headers: {set_cookies:?}"
    );

    guest.poweroff(200);
}

/// Snapshot a warmed resident guest, restore it into a fresh isolate, and prove
/// the restored guest still serves — without re-running the server command. Boots
/// the base shell (no distro), so it needs only the wasm + bundle env vars.
/// Requires unkernel >= 0.3.0-261208 (snapshot API surfaced in the bundle entry).
#[test]
fn server_snapshot_restore_roundtrip() {
    let Some((wasm, bundle)) = image_paths() else {
        eprintln!("SKIP server_snapshot_restore_roundtrip: set NANO_WASM_VM_KERNEL + NANO_WASM_VM_BUNDLE");
        return;
    };
    let body = "snap-restore-ok";
    let server_command = format!(
        "BODY='{body}'; while true; do printf \"HTTP/1.1 200 OK\\r\\nContent-Length: ${{#BODY}}\\r\\nConnection: close\\r\\n\\r\\n$BODY\" | nc -l -p 8080; done &",
    );
    let config = WasmVmConfig {
        command: server_command.clone(),
        ..live_config()
    };

    // Boot and warm: one fetch proves the server is up and in the guest's memory.
    let mut guest =
        ResidentGuest::boot(&wasm, &bundle, &server_command, None, &config).expect("resident boot");
    let warm = guest.fetch("GET", "http://localhost:8080/", &[], None);
    assert_eq!(warm.status, 200, "pre-snapshot fetch failed: err={:?}", warm.error);

    // Snapshot (stops the guest) and drop it.
    let snap = guest.snapshot(true).expect("snapshot");
    assert!(!snap.is_empty(), "snapshot is empty");
    eprintln!("snapshot encoded size: {} bytes", snap.len());
    drop(guest);

    // Restore into a fresh isolate. `true` as the command: the server is already
    // captured in the snapshot, so restore alone must bring it back.
    let restore_start = std::time::Instant::now();
    let mut restored = ResidentGuest::boot_with_restore(&wasm, &bundle, "true", None, &snap, &config)
        .expect("restore boot");
    let restore_ms = restore_start.elapsed().as_millis();
    eprintln!("restore boot: {restore_ms} ms");

    let after = restored.fetch("GET", "http://localhost:8080/", &[], None);
    assert_eq!(after.status, 200, "post-restore fetch failed: err={:?}", after.error);
    assert_eq!(String::from_utf8_lossy(&after.body), body, "restored body mismatch");
    restored.poweroff(200);
}

/// Boot a real distro (OCI/container rootfs as erofs) on a resident guest and
/// serve HTTP from inside it. Opt-in via NANO_WASM_VM_DISTRO in addition to the wasm
/// + bundle; skips otherwise. Proves the bytes-backed BlockDevice distro path.
#[test]
fn server_distro_boots_and_serves() {
    let Some((wasm, bundle)) = image_paths() else {
        eprintln!("SKIP server_distro_boots_and_serves: set NANO_WASM_VM_KERNEL + NANO_WASM_VM_BUNDLE");
        return;
    };
    let Ok(distro_path) = std::env::var("NANO_WASM_VM_DISTRO") else {
        eprintln!("SKIP server_distro_boots_and_serves: set NANO_WASM_VM_DISTRO to an erofs image");
        return;
    };
    let distro = std::fs::read(&distro_path)
        .unwrap_or_else(|e| panic!("read NANO_WASM_VM_DISTRO {distro_path}: {e}"));
    assert!(!distro.is_empty(), "distro image is empty");

    // `/` is a read-only overlay in the distro; serve from a writable path. The
    // responder uses busybox `nc`, present in the base Alpine image, so it needs
    // no network or package install.
    let body = "hello-from-distro-container";
    let server_command = format!(
        "BODY='{body}'; while true; do printf \"HTTP/1.1 200 OK\\r\\nContent-Length: ${{#BODY}}\\r\\nConnection: close\\r\\n\\r\\n$BODY\" | nc -l -p 8080; done &",
    );
    let config = WasmVmConfig {
        command: server_command.clone(),
        ..live_config()
    };
    let mut guest = ResidentGuest::boot(&wasm, &bundle, &server_command, Some(&distro), &config)
        .expect("resident distro boot");

    let outcome = guest.fetch("GET", "http://localhost:8080/", &[], None);
    assert!(outcome.completed, "distro fetch did not complete: err={:?}", outcome.error);
    assert_eq!(outcome.status, 200, "unexpected status; err={:?}", outcome.error);
    assert_eq!(String::from_utf8_lossy(&outcome.body), body, "unexpected body");
    guest.poweroff(200);
}

/// A real guest program, over the guest's own network stack: it gets a
/// placeholder, talks plain HTTP to the bound host, and cannot reach others.
/// The bound host does not exist here, so nano's own answers are what is checked;
/// the TLS leg is covered by the `net_runtime` tests.
#[test]
fn guest_outbound_policy_and_interception() {
    let Some((wasm, bundle)) = image_paths() else {
        eprintln!("SKIP guest_outbound_policy_and_interception");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("s");
    std::fs::write(&file, serde_json::json!({"app": "guest.test", "secrets": {"API_KEY": {"host": "api.nano-test.invalid", "value": "real-credential-0123456789"}}}).to_string()).unwrap();
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let config: nano::outbound::OutboundConfig = serde_json::from_value(serde_json::json!({
        "vault": file
    }))
    .unwrap();
    let outbound = std::sync::Arc::new(config.resolve("guest.test").unwrap());
    let mark = outbound.placeholders().next().unwrap().1.to_string();
    nano::worker::wasm_vm::net_runtime::init_worker(
        nano::worker::wasm_vm::net_policy::NetPolicy::from_outbound(outbound),
    );
    let command = format!(
        "export API_KEY={mark}; sleep 1; \
         echo \"key=$API_KEY\"; \
         echo \"bound=$(wget -T 5 -S -O- --header \"Authorization: Bearer $API_KEY\" http://api.nano-test.invalid/ 2>&1 | tr '\\n' ' ')\"; \
         echo \"other=$(wget -T 5 -qO- http://example.com/ 2>&1)\""
    );
    let config = WasmVmConfig { command, ..live_config() };
    let outcome = run_wasm_vm(&wasm, &bundle, None, &config).expect("exec boot");
    let out = outcome.guest_output;
    println!("{out}");
    assert!(out.contains(&format!("key={mark}")));
    assert!(!out.contains("real-credential"));
    assert!(out.contains("502 Bad Gateway"), "nano must answer for the bound host");
    assert!(!out.contains("Example Domain"));
}
