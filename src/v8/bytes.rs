//! Moving bytes between Rust and V8 without raw pointers.

/// A new `ArrayBuffer` that takes ownership of `bytes`.
pub(crate) fn array_buffer_from<'s>(
    scope: &v8::PinScope<'s, '_>,
    bytes: Vec<u8>,
) -> v8::Local<'s, v8::ArrayBuffer> {
    let store = v8::ArrayBuffer::new_backing_store_from_vec(bytes).make_shared();
    v8::ArrayBuffer::with_backing_store(scope, &store)
}

/// A new `ArrayBuffer` holding a copy of `bytes`.
pub(crate) fn array_buffer_copy<'s>(
    scope: &v8::PinScope<'s, '_>,
    bytes: &[u8],
) -> v8::Local<'s, v8::ArrayBuffer> {
    array_buffer_from(scope, bytes.to_vec())
}

/// Largest buffer a tenant can ask a host function for.
pub(crate) const BUFFER_BYTES_MAX: usize = 256 * 1024 * 1024;

/// A `Uint8Array` of `len` copies of `fill`, where `len` came from tenant code.
/// Throws a `RangeError` and returns `None` when it is too large: V8 treats a
/// buffer it cannot allocate here as fatal for the whole process.
pub(crate) fn filled_array<'s>(
    scope: &v8::PinScope<'s, '_>,
    len: f64,
    fill: u8,
) -> Option<v8::Local<'s, v8::Uint8Array>> {
    // NaN and negative sizes become 0, as they always have here.
    let len = if len > 0.0 { len } else { 0.0 };
    if len > BUFFER_BYTES_MAX as f64 {
        if let Some(text) = v8::String::new(scope, "Invalid buffer length") {
            let error = v8::Exception::range_error(scope, text);
            scope.throw_exception(error);
        }
        return None;
    }
    uint8_array_from(scope, vec![fill; len as usize])
}

/// A new `Uint8Array` over a buffer that takes ownership of `bytes`.
pub(crate) fn uint8_array_from<'s>(
    scope: &v8::PinScope<'s, '_>,
    bytes: Vec<u8>,
) -> Option<v8::Local<'s, v8::Uint8Array>> {
    let len = bytes.len();
    let buffer = array_buffer_from(scope, bytes);
    v8::Uint8Array::new(scope, buffer, 0, len)
}

/// Overwrite the start of `view` with `bytes`. Returns false if it does not fit.
pub(crate) fn write_view(
    scope: &v8::PinScope<'_, '_>,
    view: &v8::ArrayBufferView,
    bytes: &[u8],
) -> bool {
    if bytes.len() > view.byte_length() {
        return false;
    }
    let Some(buffer) = view.buffer(scope) else {
        return false;
    };
    let store = buffer.get_backing_store();
    let start = view.byte_offset();
    let Some(cells) = store.get(start..start + bytes.len()) else {
        return false;
    };
    for (cell, byte) in cells.iter().zip(bytes) {
        cell.set(*byte);
    }
    true
}

/// Copy the bytes of an `ArrayBuffer` or any view over one.
pub(crate) fn bytes_of(value: v8::Local<v8::Value>) -> Option<Vec<u8>> {
    if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(value) {
        let mut out = vec![0u8; view.byte_length()];
        let copied = view.copy_contents(&mut out);
        out.truncate(copied);
        return Some(out);
    }
    if let Ok(buffer) = v8::Local::<v8::ArrayBuffer>::try_from(value) {
        let store = buffer.get_backing_store();
        return Some(store.iter().map(|c| c.get()).collect());
    }
    None
}

/// Longest JS array converted to bytes; each item costs a native call.
const ARRAY_ITEMS_MAX: u32 = 16 * 1024 * 1024;

/// The items of a JS array as bytes, or `None` (with an exception pending) when
/// it is too long or an item cannot be converted.
pub(crate) fn bytes_from_items(
    scope: &mut v8::PinScope<'_, '_>,
    array: v8::Local<v8::Array>,
) -> Option<Vec<u8>> {
    let len = array.length();
    if len > ARRAY_ITEMS_MAX {
        filled_array(scope, f64::INFINITY, 0);
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    for i in 0..len {
        // A scope per item, or the handles outweigh the data.
        let item = std::pin::pin!(v8::HandleScope::new(&mut *scope));
        let item = &item.init();
        let number = array.get_index(item, i)?.number_value(item)?;
        bytes.push(number as i64 as u8);
    }
    Some(bytes)
}
