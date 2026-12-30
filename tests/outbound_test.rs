//! Outbound policy and credential swap, against real local servers.

use nano::outbound::{send, Outbound, OutboundConfig, OutboundRequest, RedirectMode};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const REAL: &str = "real-credential-0123456789";

type Seen = Arc<Mutex<Vec<String>>>;

/// Read one HTTP request, headers and body, as text.
async fn read_request(stream: &mut (impl AsyncReadExt + Unpin)) -> String {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        data.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&data).to_string();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            if n == 0 {
                return text;
            }
            continue;
        };
        let want = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length: ")?
                    .parse()
                    .ok()
            })
            .unwrap_or(0);
        if n == 0 || body.len() >= want {
            return text;
        }
    }
}

/// Serve every request with `reply(request)`, recording what arrived.
async fn serve(
    tls: Option<tokio_rustls::TlsAcceptor>,
    reply: fn(&str) -> String,
) -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Seen::default();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let (tls, log) = (tls.clone(), log.clone());
            tokio::spawn(async move {
                match tls {
                    Some(tls) => {
                        let Ok(mut s) = tls.accept(tcp).await else {
                            return;
                        };
                        let request = read_request(&mut s).await;
                        log.lock().unwrap().push(request.clone());
                        let _ = s.write_all(reply(&request).as_bytes()).await;
                        let _ = s.shutdown().await;
                    }
                    None => {
                        let request = read_request(&mut tcp).await;
                        log.lock().unwrap().push(request.clone());
                        let _ = tcp.write_all(reply(&request).as_bytes()).await;
                    }
                }
            });
        }
    });
    (addr, seen)
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect(status: u16, to: &str) -> String {
    format!("HTTP/1.1 {status} Moved\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

fn tls(names: &[&str]) -> (tokio_rustls::TlsAcceptor, reqwest::Certificate) {
    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    let cert = rcgen::generate_simple_self_signed(names).unwrap();
    let key =
        tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into());
    #[allow(deprecated)] // the ring provider is what reqwest uses here
    let config = tokio_rustls::rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)
        .unwrap();
    (
        Arc::new(config).into(),
        reqwest::Certificate::from_der(cert.cert.der()).unwrap(),
    )
}

/// `api.test` holds the secret; `other.test` is merely allowed.
fn policy(port: u16, other_port: u16) -> Outbound {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("secret");
    std::fs::write(&file, serde_json::json!({"app": "tenant.test", "secrets": {"API_KEY": {"host": format!("api.test:{port}"), "value": REAL}}}).to_string()).unwrap();
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let config: OutboundConfig = serde_json::from_value(serde_json::json!({
        "allow": [format!("other.test:{other_port}")],
        "vault": file
    }))
    .unwrap();
    config.resolve("tenant.test").unwrap()
}

fn placeholder(policy: &Outbound) -> String {
    policy.placeholders().next().unwrap().1.to_string()
}

fn client(cert: Option<reqwest::Certificate>, hosts: &[(&str, SocketAddr)]) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    for (name, addr) in hosts {
        b = b.resolve(name, *addr);
    }
    if let Some(cert) = cert {
        b = b.add_root_certificate(cert);
    }
    b.build().unwrap()
}

fn request(url: &str, headers: &[(&str, &str)]) -> OutboundRequest {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        map.append(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    OutboundRequest {
        method: reqwest::Method::GET,
        url: url::Url::parse(url).unwrap(),
        headers: map,
        body: bytes::Bytes::new(),
        redirect: RedirectMode::Follow,
    }
}

struct Fixture {
    api: SocketAddr,
    api_seen: Seen,
    other: SocketAddr,
    other_seen: Seen,
    policy: Outbound,
    client: reqwest::Client,
}

async fn fixture(api_reply: fn(&str) -> String) -> Fixture {
    let (acceptor, cert) = tls(&["api.test", "other.test"]);
    let (api, api_seen) = serve(Some(acceptor.clone()), api_reply).await;
    let (other, other_seen) = serve(Some(acceptor), |_| ok("other")).await;
    Fixture {
        api,
        api_seen,
        other,
        other_seen,
        policy: policy(api.port(), other.port()),
        client: client(Some(cert), &[("api.test", api), ("other.test", other)]),
    }
}

#[tokio::test]
async fn the_bound_host_receives_the_real_secret_and_the_tenant_never_holds_it() {
    let f = fixture(|_| ok("fine")).await;
    let mark = placeholder(&f.policy);
    assert!(!mark.contains(REAL));
    let url = format!("https://api.test:{}/v1", f.api.port());
    let r = send(
        &f.client,
        &f.policy,
        request(&url, &[("authorization", &format!("Bearer {mark}"))]),
    )
    .await
    .unwrap();
    assert_eq!((r.status, r.body.as_slice()), (200, &b"fine"[..]));
    let seen = f.api_seen.lock().unwrap()[0].clone();
    assert!(
        seen.contains(&format!("authorization: Bearer {REAL}")),
        "{seen}"
    );
    assert!(!seen.contains(&mark));
}

#[tokio::test]
async fn basic_credentials_and_custom_headers_are_swapped_too() {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let f = fixture(|_| ok("fine")).await;
    let mark = placeholder(&f.policy);
    let url = format!("https://api.test:{}/", f.api.port());
    let basic = format!("Basic {}", b64.encode(format!("user:{mark}")));
    send(
        &f.client,
        &f.policy,
        request(&url, &[("authorization", &basic), ("x-api-key", &mark)]),
    )
    .await
    .unwrap();
    let seen = f.api_seen.lock().unwrap()[0].clone();
    assert!(seen.contains(&b64.encode(format!("user:{REAL}"))), "{seen}");
    assert!(seen.contains(&format!("x-api-key: {REAL}")), "{seen}");
}

#[tokio::test]
async fn a_placeholder_headed_anywhere_else_is_refused_before_sending() {
    let f = fixture(|_| ok("fine")).await;
    let mark = placeholder(&f.policy);
    let bearer = format!("Bearer {mark}");
    let other = format!("https://other.test:{}/", f.other.port());
    let e = send(
        &f.client,
        &f.policy,
        request(&other, &[("authorization", &bearer)]),
    )
    .await
    .unwrap_err();
    assert!(e.contains("belongs to another host"), "{e}");

    let api = format!("https://api.test:{}/", f.api.port());
    let in_url = send(
        &f.client,
        &f.policy,
        request(&format!("{api}?k={mark}"), &[]),
    )
    .await;
    assert!(in_url
        .unwrap_err()
        .contains("only be used in request headers"));
    let mut in_body = request(&api, &[]);
    in_body.method = reqwest::Method::POST;
    in_body.body = format!("client_secret={mark}").into();
    assert!(send(&f.client, &f.policy, in_body).await.is_err());

    assert!(f.other_seen.lock().unwrap().is_empty());
    assert!(f.api_seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_secret_never_travels_over_plain_http() {
    let (plain, seen) = serve(None, |_| ok("plain")).await;
    let p = policy(plain.port(), 1);
    let c = client(None, &[("api.test", plain)]);
    let url = format!("http://api.test:{}/", plain.port());
    assert!(
        send(&c, &p, request(&url, &[("x-api-key", &placeholder(&p))]))
            .await
            .is_err()
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_echoing_host_cannot_hand_the_secret_back() {
    fn echo(request: &str) -> String {
        let auth = request
            .lines()
            .find(|l| l.starts_with("authorization"))
            .unwrap_or("")
            .to_string();
        let body = format!(
            "you sent {auth}; {}",
            request.contains("accept-encoding: identity")
        );
        format!(
            "HTTP/1.1 200 OK\r\nX-Echo: {auth}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let f = fixture(echo).await;
    let mark = placeholder(&f.policy);
    let url = format!("https://api.test:{}/", f.api.port());
    for auth in [
        format!("Bearer {mark}"),
        format!("Basic {}", b64.encode(format!("u:{mark}"))),
    ] {
        let headers = [
            ("authorization", auth.as_str()),
            ("accept-encoding", "gzip"),
        ];
        let r = send(&f.client, &f.policy, request(&url, &headers))
            .await
            .unwrap();
        let shown = format!("{:?} {}", r.headers, String::from_utf8_lossy(&r.body));
        assert!(
            !shown.contains(REAL) && !shown.contains(&b64.encode(format!("u:{REAL}"))),
            "{shown}"
        );
        assert!(
            shown.contains(&auth),
            "the tenant sees what it wrote: {shown}"
        );
        assert!(
            shown.ends_with("true"),
            "compression must be off so the scrub can see the body"
        );
    }
}

#[tokio::test]
async fn a_redirect_to_another_host_leaves_the_secret_behind() {
    static OTHER: Mutex<String> = Mutex::new(String::new());
    let f = fixture(|_| redirect(302, &OTHER.lock().unwrap())).await;
    *OTHER.lock().unwrap() = format!("https://other.test:{}/", f.other.port());
    let mark = placeholder(&f.policy);
    let url = format!("https://api.test:{}/", f.api.port());
    let headers = [
        ("authorization", format!("Bearer {mark}")),
        ("x-api-key", mark.clone()),
        ("x-keep", "1".into()),
    ];
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let r = send(&f.client, &f.policy, request(&url, &headers))
        .await
        .unwrap();
    assert_eq!(r.body, b"other");
    let seen = f.other_seen.lock().unwrap()[0].clone();
    assert!(
        !seen.contains(REAL) && !seen.contains(&mark) && !seen.contains("authorization"),
        "{seen}"
    );
    assert!(seen.contains("x-keep: 1"));
}

/// The original finding: only the first URL used to be checked.
#[tokio::test]
async fn a_redirect_to_an_internal_address_is_refused() {
    static TARGET: Mutex<String> = Mutex::new(String::new());
    let (internal, internal_seen) = serve(None, |_| ok("INTERNAL")).await;
    let (public, _) = serve(None, |_| redirect(302, &TARGET.lock().unwrap())).await;
    let c = client(None, &[("public.test", public)]);
    let p = Outbound::any_public("t");
    for target in [
        format!("http://127.0.0.1:{}/", internal.port()),
        format!("http://2130706433:{}/", internal.port()),
        format!("http://[::ffff:127.0.0.1]:{}/", internal.port()),
        format!("http://localhost:{}/", internal.port()),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://10.0.0.1/".to_string(),
        "file:///etc/passwd".to_string(),
    ] {
        *TARGET.lock().unwrap() = target.clone();
        let url = format!("http://public.test:{}/", public.port());
        let r = send(&c, &p, request(&url, &[])).await;
        assert!(r.is_err(), "{target} was followed: {r:?}");
    }
    assert!(internal_seen.lock().unwrap().is_empty());
}

/// The real client: a public name whose DNS answer is internal.
#[tokio::test]
async fn names_that_resolve_to_internal_addresses_are_refused() {
    let (internal, seen) = serve(None, |_| ok("INTERNAL")).await;
    let c = nano::outbound::client(true).unwrap();
    let url = format!("http://ip6-localhost:{}/", internal.port());
    let r = send(&c, &Outbound::any_public("t"), request(&url, &[])).await;
    assert!(r.is_err());
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn redirect_loops_end_and_modes_are_honoured() {
    let (looping, seen) = serve(None, |_| redirect(302, "/again")).await;
    let c = client(None, &[("loop.test", looping)]);
    let p = Outbound::any_public("t");
    let url = format!("http://loop.test:{}/", looping.port());
    assert!(send(&c, &p, request(&url, &[]))
        .await
        .unwrap_err()
        .contains("redirects"));
    assert_eq!(seen.lock().unwrap().len(), 11);
    let mut manual = request(&url, &[]);
    manual.redirect = RedirectMode::Manual;
    assert_eq!(send(&c, &p, manual).await.unwrap().status, 302);
    let mut error = request(&url, &[]);
    error.redirect = RedirectMode::Error;
    assert!(send(&c, &p, error).await.is_err());
}

#[tokio::test]
async fn a_tenant_cannot_choose_the_host_header() {
    let (server, seen) = serve(None, |_| ok("")).await;
    let c = client(None, &[("site.test", server)]);
    let url = format!("http://site.test:{}/", server.port());
    let headers = [
        ("host", "victim.test"),
        ("transfer-encoding", "chunked"),
        ("connection", "x"),
    ];
    send(&c, &Outbound::any_public("t"), request(&url, &headers))
        .await
        .unwrap();
    let got = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(
        got.contains(&format!("host: site.test:{}", server.port())),
        "{got}"
    );
    assert!(
        !got.contains("victim.test") && !got.contains("transfer-encoding"),
        "{got}"
    );
}

#[tokio::test]
async fn an_endless_body_is_cut_off() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        read_request(&mut s).await;
        let _ = s
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .await;
        let block = vec![b'x'; 1 << 20];
        while s.write_all(&block).await.is_ok() {}
    });
    let c = client(None, &[("big.test", addr)]);
    let url = format!("http://big.test:{}/", addr.port());
    let e = send(&c, &Outbound::any_public("t"), request(&url, &[]))
        .await
        .unwrap_err();
    assert!(e.contains("larger than"), "{e}");
}
