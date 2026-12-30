//! `fetch()` and the body methods of `Response`.
//!
//! This file only converts between JavaScript and Rust. What may be reached, how
//! redirects are handled and where credentials are swapped in is decided in
//! [`crate::outbound`].

use crate::outbound::{self, Outbound, OutboundRequest, OutboundResponse, RedirectMode};
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Refuse public names that resolve to internal addresses. Default: on.
static DNS_REBINDING_PROTECTION: AtomicBool = AtomicBool::new(true);

/// Set DNS rebinding protection. Call once before worker threads are created.
pub fn set_dns_rebinding_protection(enabled: bool) {
    DNS_REBINDING_PROTECTION.store(enabled, Ordering::Relaxed);
}

/// Per-isolate fetch state
///
/// Each isolate has its own reqwest client and abort registry.
/// This ensures isolation between different apps/tenants.
pub struct FetchState {
    /// HTTP client for this isolate
    client: reqwest::Client,
    /// Map of abort signal IDs to cancellation status
    abort_signals: RefCell<HashMap<u64, bool>>,
    /// Next abort signal ID
    next_abort_id: RefCell<u64>,
}

impl FetchState {
    /// Create new fetch state for an isolate
    pub fn new() -> anyhow::Result<Self> {
        let client = crate::outbound::client(DNS_REBINDING_PROTECTION.load(Ordering::Relaxed))?;

        Ok(Self {
            client,
            abort_signals: RefCell::new(HashMap::new()),
            next_abort_id: RefCell::new(1),
        })
    }

    /// Register a new abort signal
    pub fn register_abort_signal(&self) -> u64 {
        let id = *self.next_abort_id.borrow();
        *self.next_abort_id.borrow_mut() += 1;
        self.abort_signals.borrow_mut().insert(id, false);
        id
    }

    /// Mark an abort signal as aborted
    pub fn abort(&self, id: u64) {
        if let Some(status) = self.abort_signals.borrow_mut().get_mut(&id) {
            *status = true;
        }
    }

    /// Check if a signal has been aborted
    pub fn is_aborted(&self, id: u64) -> bool {
        self.abort_signals
            .borrow()
            .get(&id)
            .copied()
            .unwrap_or(true)
    }

    /// Get reference to HTTP client
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

// Thread-local storage for fetch state
// Each worker thread has its own FetchState instance.
/// Install the outbound policy for this worker thread. Call before `bind_all`.
pub fn set_current_outbound(policy: Arc<Outbound>) {
    OUTBOUND.with(|cell| *cell.borrow_mut() = Some(policy));
}

thread_local! {
    static FETCH_STATE: RefCell<Option<FetchState>> = RefCell::new(None);
    /// Outbound policy of the app this thread serves. Unset means no access, so
    /// a worker that forgets to install one fails closed.
    static OUTBOUND: RefCell<Option<Arc<Outbound>>> = const { RefCell::new(None) };
}

/// Initialize fetch state for the current thread
pub fn init_fetch_state() -> anyhow::Result<()> {
    FETCH_STATE.with(|state| {
        let mut state_ref = state.borrow_mut();
        if state_ref.is_none() {
            *state_ref = Some(FetchState::new()?);
        }
        Ok(())
    })
}

/// Bind fetch() to the global scope
///
/// This creates the global fetch() function that JavaScript can call.
pub fn bind_fetch(scope: &mut v8::PinnedRef<v8::HandleScope<()>>, context: v8::Local<v8::Context>) {
    // Initialize fetch state for this thread
    if let Err(e) = init_fetch_state() {
        tracing::error!("Failed to initialize fetch state: {}", e);
        return;
    }
    tracing::info!("Fetch state initialized successfully");

    let global = context.global(scope);

    // Enter context scope for V8 APIs that require HandleScope<Context>
    let mut ctx_scope = v8::ContextScope::new(scope, context);

    let key = v8::String::new(&mut ctx_scope, "fetch").unwrap();

    // Create fetch function
    if let Some(fetch_fn) = v8::Function::new(&mut ctx_scope, fetch_callback) {
        global.set(&mut ctx_scope, key.into(), fetch_fn.into());
    }
}

/// V8 callback for `fetch()`. Returns a promise, rejected on any failure.
fn fetch_callback(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        return;
    };
    retval.set(resolver.get_promise(scope).into());
    let outcome = read_request(scope, &args)
        .and_then(perform)
        .and_then(|r| response_object(scope, r).ok_or_else(|| "could not build Response".into()));
    match outcome {
        Ok(response) => {
            resolver.resolve(scope, response.into());
        }
        Err(message) => {
            if let Some(text) = v8::String::new(scope, &message) {
                let error = v8::Exception::type_error(scope, text);
                resolver.reject(scope, error);
            }
        }
    }
}

fn get<'s>(
    scope: &v8::PinScope<'s, '_>,
    object: v8::Local<v8::Object>,
    name: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let key = v8::String::new(scope, name)?;
    object.get(scope, key.into()).filter(|v| !v.is_null_or_undefined())
}

fn text(scope: &v8::PinScope<'_, '_>, value: v8::Local<v8::Value>) -> Option<String> {
    Some(value.to_string(scope)?.to_rust_string_lossy(scope))
}

/// Read `fetch(url | request, options)` into a request.
fn read_request(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: &v8::FunctionCallbackArguments,
) -> Result<OutboundRequest, String> {
    if args.length() == 0 {
        return Err("fetch() requires at least 1 argument".into());
    }
    let input = args.get(0);
    // A Request carries its own url and options; explicit options win.
    let request = v8::Local::<v8::Object>::try_from(input)
        .ok()
        .filter(|o| get(scope, *o, "url").is_some());
    let url = match request.and_then(|r| get(scope, r, "url")) {
        Some(url) => url,
        None => input,
    };
    let url = text(scope, url).ok_or("URL must be a string")?;
    let url = url::Url::parse(&url).map_err(|e| format!("Invalid URL: {e}"))?;

    let options = args.get(1).to_object(scope).filter(|_| args.get(1).is_object());
    let sources = [options, request];
    let option = |scope: &v8::PinScope<'_, '_>, name: &str| -> Option<String> {
        let value = sources.iter().flatten().find_map(|o| get(scope, *o, name))?;
        text(scope, value)
    };

    let method = option(scope, "method").unwrap_or_else(|| "GET".into()).to_ascii_uppercase();
    if matches!(method.as_str(), "CONNECT" | "TRACE" | "TRACK") {
        return Err(format!("method {method} is not allowed"));
    }
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("invalid method {method:?}"))?;
    let redirect = match option(scope, "redirect").as_deref() {
        None | Some("follow") => RedirectMode::Follow,
        Some("manual") => RedirectMode::Manual,
        Some("error") => RedirectMode::Error,
        Some(other) => return Err(format!("invalid redirect mode {other:?}")),
    };
    let headers = match sources.iter().flatten().find_map(|o| get(scope, *o, "headers")) {
        Some(headers) => read_headers(scope, headers)?,
        None => HeaderMap::new(),
    };
    let body = match sources.iter().flatten().find_map(|o| get(scope, *o, "body")) {
        Some(body) => match crate::v8::bytes::bytes_of(body) {
            Some(bytes) => Bytes::from(bytes),
            None => Bytes::from(text(scope, body).ok_or("body is not readable")?),
        },
        None => Bytes::new(),
    };
    if !body.is_empty() && matches!(method, reqwest::Method::GET | reqwest::Method::HEAD) {
        return Err(format!("a {method} request cannot have a body"));
    }
    Ok(OutboundRequest { method, url, headers, body, redirect })
}

/// Headers from a plain object, a `Headers` instance or `[[name, value]]`.
fn read_headers(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    value: v8::Local<v8::Value>,
) -> Result<HeaderMap, String> {
    let mut out = HeaderMap::new();
    let mut add = |name: String, value: String| -> Result<(), String> {
        let bad = || format!("invalid header {name:?}");
        let key = HeaderName::from_bytes(name.as_bytes()).map_err(|_| bad())?;
        let value = HeaderValue::from_bytes(value.trim().as_bytes()).map_err(|_| bad())?;
        out.append(key, value);
        Ok(())
    };
    if let Ok(pairs) = v8::Local::<v8::Array>::try_from(value) {
        for i in 0..pairs.length() {
            let pair = pairs
                .get_index(scope, i)
                .and_then(|p| v8::Local::<v8::Array>::try_from(p).ok())
                .ok_or("headers must be [name, value] pairs")?;
            let name = pair.get_index(scope, 0).and_then(|v| text(scope, v));
            let value = pair.get_index(scope, 1).and_then(|v| text(scope, v));
            let (Some(name), Some(value)) = (name, value) else {
                return Err("headers must be [name, value] pairs".into());
            };
            add(name, value)?;
        }
        return Ok(out);
    }
    let Some(object) = value.to_object(scope) else {
        return Ok(out);
    };
    // A Headers instance keeps its entries on an inner object.
    let object = get(scope, object, "__headers__")
        .and_then(|inner| inner.to_object(scope))
        .unwrap_or(object);
    let Some(names) = object.get_own_property_names(scope, Default::default()) else {
        return Ok(out);
    };
    for i in 0..names.length() {
        let Some(key) = names.get_index(scope, i) else { continue };
        let Some(value) = object.get(scope, key) else { continue };
        if value.is_function() {
            continue;
        }
        if let (Some(name), Some(value)) = (text(scope, key), text(scope, value)) {
            add(name, value)?;
        }
    }
    Ok(out)
}

/// Run the request on the worker's runtime, blocking this isolate's thread.
fn perform(request: OutboundRequest) -> Result<OutboundResponse, String> {
    let policy = OUTBOUND
        .with(|cell| cell.borrow().clone())
        .ok_or("outbound access is not configured for this worker")?;
    let runtime = crate::worker::pool::with_worker_runtime(|rt| rt.clone())
        .ok_or("fetch() must be called from a worker thread")?;
    let client = FETCH_STATE
        .with(|state| state.borrow().as_ref().map(|s| s.client().clone()))
        .ok_or("fetch state not initialized")?;
    // Waiting on the network does not count as CPU time. Resumes on drop.
    let _cpu_wait = crate::data_plane::AsyncWaitGuard::begin();
    runtime.block_on(outbound::send(&client, &policy, request))
}

fn response_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    response: OutboundResponse,
) -> Option<v8::Local<'s, v8::Object>> {
    let object = v8::Object::new(scope);
    let ok = (200..300).contains(&response.status);
    let reason = reqwest::StatusCode::from_u16(response.status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("");
    let headers = v8::Object::new(scope);
    for name in response.headers.keys() {
        let joined = response
            .headers
            .get_all(name)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()))
            .collect::<Vec<_>>()
            .join(", ");
        let key = v8::String::new(scope, name.as_str())?;
        let value = v8::String::new(scope, &joined)?;
        headers.set(scope, key.into(), value.into());
    }
    let status = v8::Integer::new(scope, response.status as i32);
    let ok = v8::Boolean::new(scope, ok);
    let url = v8::String::new(scope, response.url.as_str())?;
    let reason = v8::String::new(scope, reason)?;
    let body = crate::v8::bytes::uint8_array_from(scope, response.body)?;
    let text = v8::Function::new(scope, response_text_callback)?;
    let json = v8::Function::new(scope, response_json_callback)?;
    let array_buffer = v8::Function::new(scope, response_arraybuffer_callback)?;
    let fields: [(&str, v8::Local<v8::Value>); 9] = [
        ("status", status.into()),
        ("ok", ok.into()),
        ("url", url.into()),
        ("statusText", reason.into()),
        ("headers", headers.into()),
        ("body", body.into()),
        ("text", text.into()),
        ("json", json.into()),
        ("arrayBuffer", array_buffer.into()),
    ];
    for (name, value) in fields {
        let key = v8::String::new(scope, name)?;
        object.set(scope, key.into(), value);
    }
    Some(object)
}

/// The bytes of `this.body`: binary bodies as they are, anything else as text.
fn body_bytes(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    this: v8::Local<v8::Object>,
) -> Option<Vec<u8>> {
    let key = v8::String::new(scope, "body")?;
    let body = this.get(scope, key.into())?;
    if body.is_null_or_undefined() {
        return None;
    }
    if let Some(bytes) = crate::v8::bytes::bytes_of(body) {
        return Some(bytes);
    }
    Some(body.to_string(scope)?.to_rust_string_lossy(scope).into_bytes())
}

/// Callback for Response.text()
pub fn response_text_callback(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let bytes = body_bytes(scope, args.this()).unwrap_or_default();
    match v8::String::new(scope, &String::from_utf8_lossy(&bytes)) {
        Some(text) => retval.set(text.into()),
        None => reject_with_error(scope, &mut retval, "Response body is too large for a string"),
    }
}

/// Callback for Response.json()
pub fn response_json_callback(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let Some(bytes) = body_bytes(scope, args.this()) else {
        retval.set_undefined();
        return;
    };
    let parsed = v8::String::new(scope, &String::from_utf8_lossy(&bytes))
        .and_then(|text| v8::json::parse(scope, text));
    match parsed {
        Some(json) => retval.set(json),
        None => reject_with_error(scope, &mut retval, "Invalid JSON"),
    }
}

/// Callback for Response.arrayBuffer()
pub fn response_arraybuffer_callback(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    let bytes = body_bytes(scope, args.this()).unwrap_or_default();
    retval.set(crate::v8::bytes::array_buffer_from(scope, bytes).into());
}

/// Return a TypeError value from a body method
fn reject_with_error(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    retval: &mut v8::ReturnValue,
    message: &str,
) {
    let error_msg = v8::String::new(scope, message).unwrap();
    let error = v8::Exception::type_error(scope, error_msg);
    retval.set(error);
}

/// Static callback for Response.json() - creates a Response from a JSON object
///
/// Usage: Response.json(data, options)
/// - data: any JavaScript value (will be JSON.stringified)
/// - options: optional { status, headers }
pub fn response_json_static_callback(
    scope: &mut v8::PinnedRef<v8::HandleScope>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    // Get data argument (first argument)
    let data = if args.length() > 0 {
        args.get(0)
    } else {
        retval.set_undefined();
        return;
    };

    // Serialize data to JSON string
    let json_string = if let Some(json_str) = v8::json::stringify(scope, data) {
        json_str.to_rust_string_lossy(scope)
    } else {
        "null".to_string()
    };

    // Get options argument (second argument - optional)
    let mut status = 200;
    let mut headers_obj: Option<v8::Local<v8::Object>> = None;

    if args.length() > 1 {
        let options = args.get(1);
        if let Some(opts) = options.to_object(scope) {
            // Extract status
            let status_key = v8::String::new(scope, "status").unwrap();
            if let Some(status_val) = opts.get(scope, status_key.into()) {
                if !status_val.is_null() && !status_val.is_undefined() {
                    if let Some(num) = status_val.to_number(scope) {
                        let val = num.value();
                        if !val.is_nan() && val > 0.0 {
                            status = val as u16;
                        }
                    }
                }
            }

            // Extract headers
            let headers_key = v8::String::new(scope, "headers").unwrap();
            headers_obj = opts
                .get(scope, headers_key.into())
                .and_then(|h| h.to_object(scope));
        }
    }

    // Create a new Response object
    let response_obj = v8::Object::new(scope);

    // Set status property
    let status_key = v8::String::new(scope, "status").unwrap();
    let status_val = v8::Number::new(scope, status as f64);
    response_obj.set(scope, status_key.into(), status_val.into());

    // Create headers object with Content-Type: application/json
    let headers = v8::Object::new(scope);
    let content_type_key = v8::String::new(scope, "Content-Type").unwrap();
    let content_type_val = v8::String::new(scope, "application/json").unwrap();
    headers.set(scope, content_type_key.into(), content_type_val.into());

    // Add any custom headers from options
    if let Some(hdrs) = headers_obj {
        if let Some(names) = hdrs.get_own_property_names(scope, Default::default()) {
            let len = names.length();
            for i in 0..len {
                if let Some(key) = names.get_index(scope, i) {
                    if let Some(key_str) = key.to_string(scope) {
                        let key_name = key_str.to_rust_string_lossy(scope);
                        if key_name != "Content-Type" {
                            // Don't override Content-Type
                            if let Some(value) = hdrs.get(scope, key.into()) {
                                if let Some(value_str) = value.to_string(scope) {
                                    let value_string = value_str.to_rust_string_lossy(scope);
                                    let hkey = v8::String::new(scope, &key_name).unwrap();
                                    let hval = v8::String::new(scope, &value_string).unwrap();
                                    headers.set(scope, hkey.into(), hval.into());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Set headers property
    let headers_key = v8::String::new(scope, "headers").unwrap();
    response_obj.set(scope, headers_key.into(), headers.into());

    // Set body property
    let body_key = v8::String::new(scope, "body").unwrap();
    let body_val = v8::String::new(scope, &json_string).unwrap();
    response_obj.set(scope, body_key.into(), body_val.into());

    // ok = status in 200-299
    let ok_key = v8::String::new(scope, "ok").unwrap();
    let ok_val = v8::Boolean::new(scope, status >= 200 && status <= 299);
    response_obj.set(scope, ok_key.into(), ok_val.into());

    // Attach json() and text() so callers can await r.json() on this plain object
    if let Some(f) = v8::Function::new(scope, response_json_callback) {
        let k = v8::String::new(scope, "json").unwrap();
        response_obj.set(scope, k.into(), f.into());
    }
    if let Some(f) = v8::Function::new(scope, response_text_callback) {
        let k = v8::String::new(scope, "text").unwrap();
        response_obj.set(scope, k.into(), f.into());
    }

    // Return the Response object
    retval.set(response_obj.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8::platform;

    fn init_platform() {
        platform::initialize_platform().expect("Failed to initialize V8 platform");
    }

    #[test]
    fn test_fetch_state_creation() {
        init_platform();
        let state = FetchState::new();
        assert!(state.is_ok());
    }

    #[test]
    fn test_abort_signal() {
        init_platform();
        let state = FetchState::new().unwrap();

        let id = state.register_abort_signal();
        assert!(!state.is_aborted(id));

        state.abort(id);
        assert!(state.is_aborted(id));
    }

    #[test]
    fn test_abort_signal_unknown_id() {
        init_platform();
        let state = FetchState::new().unwrap();

        // Unknown ID should return true (treat as aborted for safety)
        assert!(state.is_aborted(99999));
    }
}
