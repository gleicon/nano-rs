//! Credential swap for wasm-vm guests.
//!
//! nano cannot see inside a guest's TLS, so a guest talks plain HTTP to port 80
//! of a host that has a secret. The connection never leaves the process: this
//! module answers it, and [`crate::outbound::send`] repeats each request over
//! HTTPS with the placeholder swapped for the real credential.

use crate::outbound::{self, Outbound, OutboundRequest, RedirectMode, BODY_BYTES_MAX};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, HOST, LOCATION};
use hyper::{Request, Response, StatusCode};
use std::convert::Infallible;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

/// Answer HTTP/1.1 on `stream` as if it were `host`, until the guest closes it.
pub(super) async fn serve<S>(
    stream: S,
    client: reqwest::Client,
    policy: Arc<Outbound>,
    host: String,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = hyper::service::service_fn(move |request| {
        let (client, policy, host) = (client.clone(), policy.clone(), host.clone());
        async move {
            let answer = forward(&client, &policy, &host, request).await;
            Ok::<_, Infallible>(answer.unwrap_or_else(|(status, why)| {
                let mut response = Response::new(Full::new(Bytes::from(format!("nano: {why}\n"))));
                *response.status_mut() = status;
                response
            }))
        }
    });
    let io = hyper_util::rt::TokioIo::new(stream);
    if let Err(e) = hyper::server::conn::http1::Builder::new()
        .serve_connection(io, service)
        .await
    {
        tracing::debug!("wasm-vm intercepted connection ended: {e}");
    }
}

type Refusal = (StatusCode, String);

async fn forward(
    client: &reqwest::Client,
    policy: &Outbound,
    host: &str,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Refusal> {
    let bad = |why: &str| (StatusCode::BAD_REQUEST, why.to_string());
    let port = policy
        .bound_port(host)
        .ok_or_else(|| bad("no secret for this host"))?;
    let (parts, body) = request.into_parts();
    // A guest holding a stale address for another name must not end up here.
    let asked = parts
        .headers
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.strip_suffix(":80").unwrap_or(h).trim_end_matches('.'));
    if !asked.is_some_and(|asked| asked.eq_ignore_ascii_case(host)) {
        return Err((
            StatusCode::MISDIRECTED_REQUEST,
            format!("this address is {host}"),
        ));
    }
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    if !path.starts_with('/') {
        return Err(bad("bad request target"));
    }
    let url = url::Url::parse(&format!("https://{host}:{port}{path}"))
        .map_err(|_| bad("bad request target"))?;
    let body = Limited::new(body, BODY_BYTES_MAX)
        .collect()
        .await
        .map_err(|_| {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body too large or cut short".into(),
            )
        })?
        .to_bytes();
    let request = OutboundRequest {
        method: parts.method,
        url,
        headers: parts.headers,
        body,
        // The guest's own HTTP client decides what to do with a redirect.
        redirect: RedirectMode::Manual,
    };
    let answer = outbound::send(client, policy, request)
        .await
        .map_err(|why| (StatusCode::BAD_GATEWAY, why))?;

    let mut response = Response::new(Full::new(Bytes::from(answer.body)));
    *response.status_mut() = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (name, value) in &answer.headers {
        if !matches!(
            name.as_str(),
            "connection"
                | "content-length"
                | "transfer-encoding"
                | "keep-alive"
                | "upgrade"
                | "trailer"
        ) {
            response.headers_mut().append(name, value.clone());
        }
    }
    // Keep same-host redirects on the intercepted port.
    let secure = if port == 443 {
        format!("https://{host}/")
    } else {
        format!("https://{host}:{port}/")
    };
    let relocated = response
        .headers()
        .get(LOCATION)
        .and_then(|l| l.to_str().ok())
        .and_then(|l| l.strip_prefix(&secure))
        .and_then(|rest| HeaderValue::from_str(&format!("http://{host}/{rest}")).ok());
    if let Some(location) = relocated {
        response.headers_mut().insert(LOCATION, location);
    }
    Ok(response)
}
