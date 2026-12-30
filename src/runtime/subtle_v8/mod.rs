//! SubtleCrypto V8 callback functions — extracted from apis.rs.
//!
//! Split by operation family; shared key/buffer extraction helpers live here.

mod cipher;
mod derive;
mod digest;
mod key_store;
mod keys;
mod signing;

pub(crate) use cipher::{subtle_decrypt, subtle_encrypt};
pub(crate) use derive::subtle_derive_bits;
pub(crate) use digest::subtle_digest;
pub(crate) use key_store::extract_crypto_key;
pub(crate) use keys::{subtle_export_key, subtle_generate_key, subtle_import_key};
pub(crate) use signing::{subtle_sign, subtle_verify};

/// Extract bytes from an ArrayBufferView (Uint8Array, etc.)
pub(crate) fn extract_array_buffer_view(
    _scope: &mut v8::PinnedRef<v8::HandleScope>,
    value: v8::Local<v8::Value>,
) -> Option<Vec<u8>> {
    crate::v8::bytes::bytes_of(value)
}
