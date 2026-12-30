//! Near-heap-limit guard shared by the JS and wasm-vm workers.
//!
//! When an isolate reaches its heap ceiling V8 asks the embedder for more room.
//! Answering with the same limit makes V8 abort the whole process, which in a
//! shared process means every tenant. This guard terminates the offending
//! isolate's JavaScript, grants a little slack so the termination can unwind,
//! and latches `tripped` so the worker recycles that isolate.
//!
//! V8 calls back on the thread that owns the isolate, so the state lives in a
//! thread-local table and V8 only holds an opaque id: no pointer to keep alive.
//!
//! Typed arrays and WebAssembly memory live outside the heap V8 limits, so
//! [`HeapGuard::limit_external`] also checks the total after each collection.
//! V8 collects more often as that memory grows, which bounds the overshoot.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Room granted per callback while inside the bounded overshoot.
const SLACK_BYTES: usize = 16 * 1024 * 1024;
/// Overshoot past the limit before grants shrink to [`SMALL_STEP_BYTES`].
const MAX_OVERSHOOT_BYTES: usize = 64 * 1024 * 1024;
const SMALL_STEP_BYTES: usize = 1024 * 1024;

struct State {
    handle: v8::IsolateHandle,
    limit_bytes: usize,
    tripped: Rc<Cell<bool>>,
}

#[derive(Default)]
struct Table {
    next_id: usize,
    states: HashMap<usize, State>,
}

thread_local! {
    static TABLE: RefCell<Table> = RefCell::new(Table::default());
}

/// Active guard for one isolate. Keep it for the isolate's lifetime.
#[derive(Debug)]
pub struct HeapGuard {
    id: usize,
    tripped: Rc<Cell<bool>>,
}

impl HeapGuard {
    /// Install the guard on `isolate`. Call once per isolate.
    pub fn install(isolate: &mut v8::Isolate, limit_bytes: usize) -> Self {
        let tripped = Rc::new(Cell::new(false));
        let id = TABLE.with(|t| {
            let mut t = t.borrow_mut();
            t.next_id += 1;
            let id = t.next_id;
            t.states.insert(
                id,
                State {
                    handle: isolate.thread_safe_handle(),
                    limit_bytes,
                    tripped: tripped.clone(),
                },
            );
            id
        });
        // The "pointer" is only an id; the callback never dereferences it.
        isolate.add_near_heap_limit_callback(near_heap_limit, std::ptr::without_provenance_mut(id));
        Self { id, tripped }
    }

    /// Also count memory outside the V8 heap towards the limit. For JS workers;
    /// a wasm-vm guest's RAM is one large external block by design.
    pub fn limit_external(&self, isolate: &mut v8::Isolate) {
        isolate.add_gc_epilogue_callback(
            after_collection,
            std::ptr::without_provenance_mut(self.id),
            v8::GCType::kGCTypeAll,
        );
    }

    /// True once the isolate has hit its heap ceiling. Latched: such an isolate
    /// must be discarded even if the request appeared to finish.
    pub fn tripped(&self) -> bool {
        self.tripped.get()
    }

    /// A flag that can be read while the isolate itself is mutably borrowed.
    pub fn flag(&self) -> Rc<Cell<bool>> {
        self.tripped.clone()
    }
}

impl Drop for HeapGuard {
    fn drop(&mut self) {
        let _ = TABLE.try_with(|t| {
            if let Ok(mut t) = t.try_borrow_mut() {
                t.states.remove(&self.id);
            }
        });
    }
}

extern "C" fn after_collection(
    mut isolate: v8::UnsafeRawIsolatePtr,
    _kind: v8::GCType,
    _flags: v8::GCCallbackFlags,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: V8 passes the live isolate this thread owns, for the duration of
    // the call. Only statistics are read; nothing is allocated on its heap.
    #[allow(unsafe_code)]
    let stats =
        unsafe { v8::Isolate::ref_from_raw_isolate_ptr_mut(&mut isolate) }.get_heap_statistics();
    let total = stats
        .used_heap_size()
        .saturating_add(stats.external_memory());
    let _ = TABLE.try_with(|t| {
        let Ok(t) = t.try_borrow() else { return };
        let Some(state) = t.states.get(&data.addr()) else {
            return;
        };
        if total > state.limit_bytes && !state.tripped.replace(true) {
            state.handle.terminate_execution();
            crate::metrics::METRICS.record_heap_limit_hit();
        }
    });
}

extern "C" fn near_heap_limit(
    data: *mut std::ffi::c_void,
    current: usize,
    _initial: usize,
) -> usize {
    let limit = TABLE.try_with(|t| {
        let t = t.try_borrow().ok()?;
        let state = t.states.get(&data.addr())?;
        state.tripped.set(true);
        state.handle.terminate_execution();
        Some(state.limit_bytes)
    });
    crate::metrics::METRICS.record_heap_limit_hit();
    let limit = limit.ok().flatten().unwrap_or(current);
    // Always strictly greater than `current`: anything else aborts the process.
    if current < limit.saturating_add(MAX_OVERSHOOT_BYTES) {
        current.saturating_add(SLACK_BYTES)
    } else {
        current.saturating_add(SMALL_STEP_BYTES)
    }
}
