//! Behavioral driver for `WasmVmPool` (`nano::worker::wasm_vm::WasmVmPool`).
//!
//! Builds a one-worker WasmVmPool from a real unkernel image, dispatches a single
//! HandlerTask through the shared WorkerPool trait, and prints the HTTP response
//! the pool produced from the guest's output.
//!
//! Run:
//!   UNKERNEL_BUNDLE=/abs/unkernel.bundle.js UNKERNEL_WASM=/abs/package/dist/unkernel.wasm \
//!     cargo run --example wasm_vm_pool_serve

use nano::http::{NanoHeaders, NanoRequest, NanoUrl};
use nano::worker::app_source::WasmVmImage;
use nano::worker::r#trait::WorkerPool as WorkerPoolTrait;
use nano::worker::wasm_vm::{WasmVmPool, WASM_VM_HEAP_LIMIT_BYTES_DEFAULT};
use nano::worker::HandlerTask;
use std::sync::Arc;

fn main() {
    let bundle_path = std::env::var("UNKERNEL_BUNDLE").expect("set UNKERNEL_BUNDLE");
    let wasm_path = std::env::var("UNKERNEL_WASM").expect("set UNKERNEL_WASM");
    let bundle = std::fs::read_to_string(&bundle_path).expect("read bundle");
    let wasm = std::fs::read(&wasm_path).expect("read wasm");

    let image = WasmVmImage {
        kernel_wasm: Arc::new(wasm),
        bundle_js: Arc::new(bundle),
        distro_erofs: None,
        command: "echo served-by-tabpool; uname -m".to_string(),
        mode: nano::worker::WasmVmMode::Exec,
        port: 8080,
        lifetime: nano::worker::WasmVmLifetime::default(),
        console_enabled: false,
        console_allow_write: false,
        eager_boot: false,
        idle_tick_ms: None,
        snapshot_path: None,
        net_policy: Default::default(),
    };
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

    eprintln!("\n==== TABPOOL SERVE ====");
    eprintln!("status={}", response.status());
    let body = response
        .body()
        .map(|b| String::from_utf8_lossy(b).to_string())
        .unwrap_or_default();
    eprintln!("body:\n{body}");

    let ok = response.status() == 200 && body.contains("served-by-tabpool") && body.contains("aarch64");
    eprintln!("VERDICT: {}", if ok { "GO — WasmVmPool served guest output over the worker trait" } else { "NOT YET" });

    pool.shutdown().expect("shutdown");
}
