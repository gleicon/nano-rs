//! The one path an isolate's HTTP request takes to the network: check, swap
//! credentials, send, re-check every redirect, scrub, cap.

use super::{addr, Outbound, Secret};
use base64::Engine;
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Method;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Largest response body handed to an isolate.
pub const BODY_BYTES_MAX: usize = 32 * 1024 * 1024;
const REDIRECTS_MAX: usize = 10;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Headers the connection owns. `host` matters most: a tenant that could set it
/// would reach other sites behind an allowed CDN.
const CONNECTION_HEADERS: [&str; 11] = [
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "keep-alive",
    "expect",
    "proxy-authorization",
    "proxy-connection",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RedirectMode {
    #[default]
    Follow,
    Manual,
    Error,
}

#[derive(Debug, Clone)]
pub struct OutboundRequest {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub redirect: RedirectMode,
}

#[derive(Debug)]
pub struct OutboundResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    pub url: Url,
}

/// DNS resolver that drops internal addresses, so a public name cannot be
/// pointed at the host's own network.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let found = resolve_public(&host, 0).await?;
            Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Resolve `host`, keeping only public addresses. Empty is an error.
pub(crate) async fn resolve_public(
    host: &str,
    port: u16,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
    let found: Vec<_> = tokio::net::lookup_host((host, port))
        .await?
        .filter(|a| !addr::is_internal(a.ip()))
        .collect();
    if found.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("SSRF blocked: '{host}' resolved only to internal addresses"),
        ));
    }
    Ok(found)
}

/// HTTP client configured for [`send`]. Redirects are off because `send` checks
/// each hop itself, and proxies from the environment are ignored because a proxy
/// would resolve names out of our sight.
pub fn client(public_only: bool) -> reqwest::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_max_idle_per_host(10);
    if public_only {
        builder = builder.dns_resolver(Arc::new(PublicOnlyResolver));
    }
    builder.build()
}

/// Send `request` under `policy`. Errors are safe to show to the tenant.
pub async fn send(
    client: &reqwest::Client,
    policy: &Outbound,
    request: OutboundRequest,
) -> Result<OutboundResponse, String> {
    let OutboundRequest {
        mut method,
        mut url,
        mut headers,
        mut body,
        redirect,
    } = request;
    for name in CONNECTION_HEADERS {
        headers.remove(name);
    }
    for hop in 0..=REDIRECTS_MAX {
        if let Err(reason) = policy.check(&url) {
            tracing::warn!(
                app = policy.app(),
                host = url.host_str(),
                hop,
                "outbound denied"
            );
            return Err(reason);
        }
        let swapped = swap(policy, &url, &headers, &body)?;
        let used = swapped.used;
        let sent = client
            .request(method.clone(), url.clone())
            .headers(swapped.headers)
            .body(body.clone())
            .send()
            .await
            // The error text would otherwise carry the URL and resolver detail.
            .map_err(|e| describe(e, url.host_str().unwrap_or_default()))?;
        tracing::info!(
            app = policy.app(),
            host = url.host_str(),
            method = %method,
            status = sent.status().as_u16(),
            secret = used.iter().map(|u| u.secret.name.as_str()).next(),
            "outbound"
        );

        let next = match redirect {
            RedirectMode::Manual => None,
            _ => redirect_target(&url, &sent)?,
        };
        let Some(next) = next else {
            return finish(sent, url, &used).await;
        };
        if redirect == RedirectMode::Error {
            return Err("the server redirected and redirect is 'error'".into());
        }
        if next.origin() != url.origin() {
            leave_origin(policy, &mut headers);
        }
        let status = sent.status().as_u16();
        if status == 303 && method != Method::HEAD
            || matches!(status, 301 | 302) && method == Method::POST
        {
            method = Method::GET;
            body = Bytes::new();
            for name in [
                "content-type",
                "content-encoding",
                "content-language",
                "content-location",
            ] {
                headers.remove(name);
            }
        }
        url = next;
    }
    Err(format!("more than {REDIRECTS_MAX} redirects"))
}

fn describe(e: reqwest::Error, host: &str) -> String {
    let mut source = std::error::Error::source(&e);
    while let Some(inner) = source {
        let text = inner.to_string();
        if text.starts_with("SSRF blocked") {
            return text;
        }
        source = inner.source();
    }
    let what = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else {
        "failed"
    };
    format!("request to {host} {what}")
}

/// A secret that went out on this hop, and every spelling of it that did.
struct Used<'a> {
    secret: &'a Secret,
    spellings: Vec<(String, String)>,
}

struct Swapped<'a> {
    headers: HeaderMap,
    used: Vec<Used<'a>>,
}

/// Replace placeholders in header values with the secrets they stand for. A
/// placeholder in any other position, or bound for any other host, is refused.
fn swap<'a>(
    policy: &'a Outbound,
    url: &Url,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Swapped<'a>, String> {
    let mut out = headers.clone();
    let mut used: Vec<Used<'a>> = Vec::new();
    for secret in policy.secrets() {
        let mark = secret.placeholder.as_bytes();
        if contains(url.as_str().as_bytes(), mark) || contains(body, mark) {
            return Err(refuse(
                policy,
                secret,
                url,
                "secrets can only be used in request headers",
            ));
        }
        let mut spellings = Vec::new();
        for (name, value) in out.iter_mut() {
            let Some((real, shown)) = swap_value(name, value.as_bytes(), secret) else {
                continue;
            };
            if !policy.secret_allowed(secret, url) {
                return Err(refuse(
                    policy,
                    secret,
                    url,
                    "the secret belongs to another host",
                ));
            }
            let mut replaced = HeaderValue::from_bytes(&real.sent)
                .map_err(|_| "secret does not fit in a header".to_string())?;
            replaced.set_sensitive(true);
            *value = replaced;
            spellings.push((secret.value.to_string(), secret.placeholder.clone()));
            if let Some(encoded) = real.encoded {
                spellings.push((encoded, shown));
            }
        }
        if !spellings.is_empty() {
            used.push(Used { secret, spellings });
        }
    }
    if !used.is_empty() {
        // Keep the response in a form that can be scrubbed.
        out.insert("accept-encoding", HeaderValue::from_static("identity"));
        out.remove("range");
    }
    Ok(Swapped { headers: out, used })
}

struct RealValue {
    sent: Vec<u8>,
    /// The base64 blob, when the secret travels inside HTTP Basic credentials.
    encoded: Option<String>,
}

/// The header value with the secret in place, or `None` if it has no placeholder.
fn swap_value(name: &HeaderName, value: &[u8], secret: &Secret) -> Option<(RealValue, String)> {
    let mark = secret.placeholder.as_bytes();
    if contains(value, mark) {
        let sent = replace(value, mark, secret.value.as_bytes());
        return Some((
            RealValue {
                sent,
                encoded: None,
            },
            String::new(),
        ));
    }
    if name != reqwest::header::AUTHORIZATION {
        return None;
    }
    let text = std::str::from_utf8(value).ok()?;
    let (scheme, encoded) = text.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let encoded = encoded.trim();
    let plain = BASE64.decode(encoded).ok()?;
    if !contains(&plain, mark) {
        return None;
    }
    let real = BASE64.encode(replace(&plain, mark, secret.value.as_bytes()));
    let sent = format!("Basic {real}").into_bytes();
    Some((
        RealValue {
            sent,
            encoded: Some(real),
        },
        encoded.to_string(),
    ))
}

fn refuse(policy: &Outbound, secret: &Secret, url: &Url, why: &str) -> String {
    tracing::warn!(
        app = policy.app(),
        secret = secret.name,
        host = url.host_str(),
        "secret misuse blocked: {why}"
    );
    format!(
        "{} was not sent to {}: {why}",
        secret.name,
        url.host_str().unwrap_or_default()
    )
}

/// Drop what must not follow a redirect to another origin.
fn leave_origin(policy: &Outbound, headers: &mut HeaderMap) {
    let drop: Vec<HeaderName> = headers
        .iter()
        .filter(|(name, value)| {
            matches!(name.as_str(), "authorization" | "cookie")
                || policy
                    .secrets()
                    .iter()
                    .any(|s| contains(value.as_bytes(), s.placeholder.as_bytes()))
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in drop {
        headers.remove(name);
    }
}

fn redirect_target(from: &Url, response: &reqwest::Response) -> Result<Option<Url>, String> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let Some(location) = response.headers().get("location") else {
        return Ok(None);
    };
    let location = std::str::from_utf8(location.as_bytes()).map_err(|_| "bad redirect location")?;
    let mut next = from.join(location).map_err(|_| "bad redirect location")?;
    if next.fragment().is_none() {
        next.set_fragment(from.fragment());
    }
    Ok(Some(next))
}

async fn finish(
    mut response: reqwest::Response,
    url: Url,
    used: &[Used<'_>],
) -> Result<OutboundResponse, String> {
    let status = response.status().as_u16();
    let mut headers = response.headers().clone();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| describe(e, url.host_str().unwrap_or_default()))?
    {
        if body.len() + chunk.len() > BODY_BYTES_MAX {
            return Err(format!("response is larger than {BODY_BYTES_MAX} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    // A host that echoes the request would hand the credential back.
    for (real, shown) in used.iter().flat_map(|u| &u.spellings) {
        let (real, shown) = (real.as_bytes(), shown.as_bytes());
        if contains(&body, real) {
            body = replace(&body, real, shown);
        }
        for value in headers.values_mut() {
            if contains(value.as_bytes(), real) {
                *value = HeaderValue::from_bytes(&replace(value.as_bytes(), real, shown))
                    .unwrap_or(HeaderValue::from_static(""));
            }
        }
    }
    Ok(OutboundResponse {
        status,
        headers,
        body,
        url,
    })
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

fn replace(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut rest = 0;
    for at in memchr::memmem::find_iter(haystack, from) {
        out.extend_from_slice(&haystack[rest..at]);
        out.extend_from_slice(to);
        rest = at + from.len();
    }
    out.extend_from_slice(&haystack[rest..]);
    out
}
