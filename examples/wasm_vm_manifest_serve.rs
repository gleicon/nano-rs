//! Exercises the wasm-vm chain directly, bypassing the router/registry:
//!   WasmVmManifest -> load_image -> WasmVmPool -> HTTP 200
//!
//! The server's router dispatches to the same `WasmVmPool` in production; this
//! runs it in isolation. Built with `--features wasm-vm`.
//!
//! Run:
//!   UNKERNEL_BUNDLE=/abs/unkernel.bundle.js UNKERNEL_WASM=/abs/package/dist/unkernel.wasm \
//!     cargo run --example wasm_vm_manifest_serve --features wasm-vm

use nano::config::WasmVmManifest;
use nano::http::{NanoHeaders, NanoRequest, NanoUrl};
use nano::worker::r#trait::WorkerPool as WorkerPoolTrait;
use nano::worker::wasm_vm::{WasmVmPool, WASM_VM_HEAP_LIMIT_BYTES_DEFAULT};
use nano::worker::HandlerTask;

fn main() {
    let bundle_path = std::env::var("UNKERNEL_BUNDLE").expect("set UNKERNEL_BUNDLE");
    let wasm_path = std::env::var("UNKERNEL_WASM").expect("set UNKERNEL_WASM");

    // The manifest is what a nano.json `tab` block deserializes into; here we
    // build it directly (JSON parsing of it is covered by the lib unit tests)
    // and point it at absolute artifact paths.
    let manifest = WasmVmManifest {
        kernel: wasm_path,
        bundle: bundle_path,
        command: "echo served-by-manifest; uname -m".to_string(),
        ..Default::default()
    };

    // Absolute paths → no base needed. This reads both files into a WasmVmImage.
    let image = manifest.load_image(None).expect("load_image");
    eprintln!(
        "[driver] loaded image: kernel={} bytes, bundle={} bytes",
        image.kernel_wasm.len(),
        image.bundle_js.len()
    );

    let pool = WasmVmPool::new(
        "tab.local".to_string(),
        1,
        image,
        WASM_VM_HEAP_LIMIT_BYTES_DEFAULT,
    );

    let url = NanoUrl::parse("http://tab.local/").expect("url");
    let request = NanoRequest::new("GET".to_string(), url, NanoHeaders::new(), None);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = HandlerTask::new("/unused".to_string(), request, tx);

    pool.dispatch(task).expect("dispatch");
    let response = rx.blocking_recv().expect("recv").expect("handler result");

    let body = response
        .body()
        .map(|b| String::from_utf8_lossy(b).to_string())
        .unwrap_or_default();
    eprintln!("\n==== TAB MANIFEST SERVE ====");
    eprintln!("status={}", response.status());
    eprintln!("body:\n{body}");

    let ok = response.status() == 200
        && body.contains("served-by-manifest")
        && body.contains("aarch64");
    eprintln!(
        "VERDICT: {}",
        if ok {
            "GO — manifest -> load_image -> WasmVmPool -> HTTP 200, no shared-path edits"
        } else {
            "NOT YET"
        }
    );

    pool.shutdown().expect("shutdown");
    if !ok {
        std::process::exit(1);
    }
}
