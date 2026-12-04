//! Live wasm-vm integration tests (exec + resident server).
//!
//! These boot a real ~12 MB unkernel (Linux-in-WASM) guest, which is too large
//! to commit, so the test is *opt-in*: it runs only when both env vars point at a
//! kernel wasm and a loader bundle on disk, and otherwise prints a skip line and
//! passes. This keeps `cargo test --features wasm-vm` green on a machine
//! without the image while still giving a one-command end-to-end check.
//!
//! Build the bundle with `scripts/build-tab-bundle.sh`, then run:
//!
//! ```text
//! NANO_WASM_VM_KERNEL=/path/to/dist/unkernel.wasm \
//! NANO_WASM_VM_BUNDLE=/path/to/unkernel.bundle.fetch.js \
//!   cargo test --features wasm-vm --test tab_worker_live -- --nocapture
//! ```
//!
//! The whole file compiles to nothing without the `wasm-vm` feature.
#![cfg(feature = "wasm-vm")]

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
