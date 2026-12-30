//! Where `CryptoKey` material lives: in Rust, never behind a JS-visible pointer.
//!
//! A JS key object carries only a numeric handle, under a V8 private symbol that
//! tenant code cannot read, copy or set. The entry is freed when V8 collects the
//! object. Isolates are pinned to a thread, so the table is thread-local.

use crate::runtime::crypto::CryptoKey;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

struct Entry {
    key: Rc<CryptoKey>,
    /// Holding the weak handle keeps its finalizer registered.
    _weak: v8::Weak<v8::Object>,
}

#[derive(Default)]
struct Store {
    next_id: u32,
    entries: HashMap<u32, Entry>,
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(Store::default());
}

fn slot<'s>(scope: &v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Private>> {
    let name = v8::String::new(scope, "nano#cryptoKey")?;
    Some(v8::Private::for_api(scope, Some(name)))
}

/// Attach `key` to `object`.
pub(super) fn attach(
    scope: &mut v8::PinScope<'_, '_>,
    object: v8::Local<v8::Object>,
    key: CryptoKey,
) -> Option<()> {
    let id = STORE.with(|s| {
        let mut s = s.borrow_mut();
        loop {
            s.next_id = s.next_id.wrapping_add(1);
            if !s.entries.contains_key(&s.next_id) {
                return s.next_id;
            }
        }
    });
    let handle = v8::Integer::new_from_unsigned(scope, id);
    let slot = slot(scope)?;
    object.set_private(scope, slot, handle.into())?;
    let weak = v8::Weak::with_guaranteed_finalizer(
        scope,
        object,
        Box::new(move || {
            // Take the entry out first so nothing is dropped under the borrow.
            let entry = STORE.try_with(|s| s.borrow_mut().entries.remove(&id));
            drop(entry);
        }),
    );
    let entry = Entry {
        key: Rc::new(key),
        _weak: weak,
    };
    STORE.with(|s| s.borrow_mut().entries.insert(id, entry));
    Some(())
}

/// The key attached to `object`, or `None` if it is not one of our keys.
pub(crate) fn extract_crypto_key(
    scope: &mut v8::PinScope<'_, '_>,
    object: v8::Local<v8::Object>,
) -> Option<Rc<CryptoKey>> {
    let slot = slot(scope)?;
    let handle = object.get_private(scope, slot)?;
    if !handle.is_uint32() {
        return None;
    }
    let id = handle.uint32_value(scope)?;
    STORE.with(|s| s.borrow().entries.get(&id).map(|e| e.key.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keys used to be leaked for the life of the process.
    #[test]
    fn key_material_is_freed_with_its_isolate() {
        let live = || STORE.with(|s| s.borrow().entries.len());
        crate::v8::initialize_platform().unwrap();
        {
            let mut isolate = v8::Isolate::new(Default::default());
            let scope = std::pin::pin!(v8::HandleScope::new(&mut isolate));
            let mut scope = scope.init();
            let context = v8::Context::new(&scope, Default::default());
            crate::runtime::apis::RuntimeAPIs::bind_all(&mut scope, context);
            let cs = v8::ContextScope::new(&mut scope, context);
            let code = "for (let i = 0; i < 50; i++)
                crypto.subtle.generateKey({name:'AES-GCM',length:256}, true, ['encrypt'])";
            let code = v8::String::new(&cs, code).unwrap();
            v8::Script::compile(&cs, code, None)
                .unwrap()
                .run(&cs)
                .unwrap();
            assert_eq!(live(), 50);
        }
        assert_eq!(live(), 0);
    }
}
