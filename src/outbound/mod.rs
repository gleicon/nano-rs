//! Outbound access for isolates: one allow list, and credentials that never
//! enter the isolate.
//!
//! ```json
//! "outbound": {
//!   "allow": ["api.github.com", "db.example.com:5432"],
//!   "secrets": {
//!     "GITHUB_TOKEN": { "host": "api.github.com", "env": "NANO_GITHUB_TOKEN" }
//!   }
//! }
//! ```
//!
//! - An `allow` entry is `host[:port]`; no port means 443. `udp://host:port` is
//!   for wasm-vm guests. `"*"` allows any public host. A literal IP is the only
//!   way to reach a private address, and link-local is always refused.
//! - A secret belongs to one host, which it also allows. Tenant code sees a
//!   random placeholder in `Nano.env.GITHUB_TOKEN` and uses it like the real
//!   token. nano swaps in the real value while sending, in headers only, over
//!   HTTPS, to that host only. A placeholder headed anywhere else is refused and
//!   logged: it means something tried to leak a credential.

pub mod addr;
mod send;

pub(crate) use send::resolve_public;
pub use send::{client, send, OutboundRequest, OutboundResponse, RedirectMode, BODY_BYTES_MAX};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::IpAddr;
use zeroize::Zeroizing;

const HTTPS_PORT: u16 = 443;
/// Shorter values would match ordinary text when responses are scrubbed.
const SECRET_LEN_MIN: usize = 8;
const PLACEHOLDER_PREFIX: &str = "nano-secret-";

/// The `outbound` section of an app's configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutboundConfig {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub secrets: BTreeMap<String, SecretConfig>,
}

/// Where a secret lives and the one host it may be sent to. The value itself
/// cannot be written in the config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretConfig {
    /// `host[:port]`.
    pub host: String,
    /// Environment variable of the nano process that holds the value.
    #[serde(default)]
    pub env: Option<String>,
    /// File that holds the value; a trailing newline is ignored.
    #[serde(default)]
    pub file: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    Any,
    Name(String),
    Ip(IpAddr),
}

/// One allowed destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub proto: Proto,
    pub host: Host,
    /// Ignored for [`Host::Any`].
    pub port: u16,
}

impl Target {
    pub fn parse(text: &str) -> Result<Self> {
        if text == "*" {
            return Ok(Self { proto: Proto::Tcp, host: Host::Any, port: 0 });
        }
        let (proto, rest) = match text.strip_prefix("udp://") {
            Some(rest) => (Proto::Udp, rest),
            None => (Proto::Tcp, text),
        };
        // The URL parser gives the same spelling requests are compared in.
        let parse = |scheme: &str| {
            url::Url::parse(&format!("{scheme}://{rest}"))
                .map_err(|e| anyhow!("'{text}' is not host[:port]: {e}"))
        };
        let url = parse("http")?;
        let plain = !rest.contains(['/', '@', '*', '?', '#', '\\', '%'])
            && !rest.contains(char::is_whitespace);
        if !plain {
            bail!("'{text}' must be a plain host[:port]");
        }
        // A scheme hides its own default port, so ask one that is not http too.
        let port = match url.port().or(parse("ftp")?.port()) {
            Some(port) => port,
            None if proto == Proto::Udp => bail!("'{text}' needs a port"),
            None => HTTPS_PORT,
        };
        let host = match url.host() {
            Some(url::Host::Domain(name)) => Host::Name(canonical(name)),
            Some(url::Host::Ipv4(ip)) => Host::Ip(ip.into()),
            Some(url::Host::Ipv6(ip)) => Host::Ip(ip.into()),
            None => bail!("'{text}' has no host"),
        };
        match &host {
            Host::Name(name) if name.is_empty() || is_internal_name(name) => {
                bail!("'{text}' is an internal name; list its IP address instead")
            }
            Host::Ip(ip) if is_link_local(*ip) => bail!("'{text}' is link-local and never allowed"),
            _ => {}
        }
        Ok(Self { proto, host, port })
    }
}

fn canonical(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn is_internal_name(name: &str) -> bool {
    name == "localhost"
        || [".localhost", ".local", ".internal", ".localdomain"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_link_local(),
            None => (v6.segments()[0] & 0xffc0) == 0xfe80 || v6 == AWS_METADATA_V6,
        },
    }
}

/// fd00:ec2::254, the IPv6 cloud metadata address.
const AWS_METADATA_V6: std::net::Ipv6Addr =
    std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

/// A credential bound to one host.
pub struct Secret {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub(crate) value: Zeroizing<String>,
    pub(crate) placeholder: String,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret({} -> {}:{})", self.name, self.host, self.port)
    }
}

/// Resolved outbound policy for one app.
#[derive(Debug, Default)]
pub struct Outbound {
    app: String,
    allow: Vec<Target>,
    secrets: Vec<Secret>,
}

impl Outbound {
    /// No outbound access at all.
    pub fn deny_all(app: &str) -> Self {
        Self { app: app.to_string(), ..Self::default() }
    }

    /// Any public host: what JS apps without an `outbound` section get in 2.x.
    pub fn any_public(app: &str) -> Self {
        Self {
            app: app.to_string(),
            allow: vec![Target { proto: Proto::Tcp, host: Host::Any, port: 0 }],
            secrets: Vec::new(),
        }
    }

    /// Policy for a JS app, whose `outbound` section may be missing.
    pub fn for_js_app(app: &str, config: Option<&OutboundConfig>) -> Result<Self> {
        match config {
            Some(config) => config.resolve(app),
            None => {
                tracing::warn!(
                    app,
                    "no `outbound` section: this app can reach any public host. 3.0 will deny by default"
                );
                Ok(Self::any_public(app))
            }
        }
    }

    pub fn app(&self) -> &str {
        &self.app
    }

    pub fn targets(&self) -> &[Target] {
        &self.allow
    }

    pub fn secrets(&self) -> &[Secret] {
        &self.secrets
    }

    /// `(name, placeholder)` pairs to expose to the tenant in place of values.
    pub fn placeholders(&self) -> impl Iterator<Item = (&str, &str)> {
        self.secrets.iter().map(|s| (s.name.as_str(), s.placeholder.as_str()))
    }

    /// Whether an HTTP request to `url` may leave. The error is safe to show to
    /// the tenant.
    pub fn check(&self, url: &url::Url) -> std::result::Result<(), String> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("URL scheme not allowed: {}", url.scheme()));
        }
        let host = url.host().ok_or("URL has no host")?;
        let port = url.port_or_known_default().ok_or("URL has no port")?;
        let (wanted, internal) = match host {
            url::Host::Domain(name) => {
                let name = canonical(name);
                let internal = is_internal_name(&name);
                (Host::Name(name), internal)
            }
            url::Host::Ipv4(ip) => (Host::Ip(ip.into()), addr::is_internal(ip.into())),
            url::Host::Ipv6(ip) => (Host::Ip(ip.into()), addr::is_internal(ip.into())),
        };
        let listed = self.allow.iter().any(|t| {
            t.proto == Proto::Tcp
                && match &t.host {
                    Host::Any => !internal,
                    listed => *listed == wanted && t.port == port,
                }
        });
        if listed {
            return Ok(());
        }
        let shown = url.host_str().unwrap_or_default();
        if internal {
            return Err(format!("SSRF blocked: {shown} is an internal address"));
        }
        Err(format!("outbound to {shown}:{port} is not allowed; add it to outbound.allow"))
    }

    /// Secrets that may be sent to `url`.
    pub(crate) fn secret_allowed(&self, secret: &Secret, url: &url::Url) -> bool {
        url.scheme() == "https"
            && url.port_or_known_default() == Some(secret.port)
            && matches!(url.host(), Some(url::Host::Domain(name)) if canonical(name) == secret.host)
    }

    /// The bound host and port when `name` has a secret, for wasm-vm interception.
    pub fn bound_port(&self, name: &str) -> Option<u16> {
        let name = canonical(name);
        self.secrets.iter().find(|s| s.host == name).map(|s| s.port)
    }
}

impl OutboundConfig {
    /// Problems an operator should see before the app starts.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for entry in &self.allow {
            if let Err(e) = Target::parse(entry) {
                out.push(format!("outbound.allow: {e}"));
            }
        }
        for (name, secret) in &self.secrets {
            if let Err(e) = secret.check(name) {
                out.push(format!("outbound.secrets.{name}: {e}"));
            }
        }
        out
    }

    /// Load the secrets and build the policy. Fails if any secret is missing.
    pub fn resolve(&self, app: &str) -> Result<Outbound> {
        let mut allow = self
            .allow
            .iter()
            .map(|entry| Target::parse(entry))
            .collect::<Result<Vec<_>>>()?;
        let mut secrets = Vec::new();
        for (name, config) in &self.secrets {
            let (host, port) = config.check(name).with_context(|| format!("secret {name}"))?;
            let value = config.load().with_context(|| format!("secret {name}"))?;
            allow.push(Target { proto: Proto::Tcp, host: Host::Name(host.clone()), port });
            secrets.push(Secret {
                name: name.clone(),
                host,
                port,
                value,
                placeholder: new_placeholder()?,
            });
        }
        Ok(Outbound { app: app.to_string(), allow, secrets })
    }
}

impl SecretConfig {
    fn check(&self, name: &str) -> Result<(String, u16)> {
        let mut chars = name.chars();
        let head_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        if !head_ok || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("the name must look like an environment variable");
        }
        if self.env.is_some() == self.file.is_some() {
            bail!("set exactly one of `env` or `file`");
        }
        match Target::parse(&self.host)? {
            Target { proto: Proto::Tcp, host: Host::Name(host), port } => Ok((host, port)),
            _ => bail!("`host` must be one host name"),
        }
    }

    fn load(&self) -> Result<Zeroizing<String>> {
        let raw = Zeroizing::new(match (&self.env, &self.file) {
            (Some(var), _) => std::env::var(var).map_err(|_| anyhow!("${var} is not set"))?,
            (_, Some(path)) => {
                std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?
            }
            _ => bail!("no source"),
        });
        let value = Zeroizing::new(raw.trim_end_matches(['\r', '\n']).to_string());
        if value.len() < SECRET_LEN_MIN {
            bail!("the value is shorter than {SECRET_LEN_MIN} characters");
        }
        if !value.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            bail!("the value has characters that cannot go in an HTTP header");
        }
        Ok(value)
    }
}

fn new_placeholder() -> Result<String> {
    let mut random = [0u8; 16];
    getrandom::getrandom(&mut random).map_err(|e| anyhow!("random source: {e}"))?;
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{PLACEHOLDER_PREFIX}{hex}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    fn policy(allow: &[&str]) -> Outbound {
        OutboundConfig {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
        .resolve("t")
        .unwrap()
    }

    #[test]
    fn a_plain_host_means_https_only() {
        let p = policy(&["API.Example.com."]);
        assert!(p.check(&url("https://api.example.com/x")).is_ok());
        assert!(p.check(&url("https://api.example.com./x")).is_ok());
        for no in [
            "http://api.example.com/",
            "https://api.example.com:8443/",
            "https://example.com/",
            "https://evil-api.example.com/",
            "https://api.example.com.evil.test/",
            "https://api.example.com@evil.test/",
            "ftp://api.example.com/",
        ] {
            assert!(p.check(&url(no)).is_err(), "{no}");
        }
    }

    #[test]
    fn ports_are_exact_including_the_http_default() {
        let p = policy(&["plain.test:80", "odd.test:8443"]);
        assert!(p.check(&url("http://plain.test/")).is_ok());
        assert!(p.check(&url("https://plain.test/")).is_err());
        assert!(p.check(&url("https://odd.test:8443/")).is_ok());
        assert_eq!(Target::parse("a.test:080").unwrap().port, 80);
        assert_eq!(Target::parse("a.test:21").unwrap().port, 21);
    }

    #[test]
    fn star_is_public_only_and_internal_needs_a_literal_ip() {
        let p = policy(&["*"]);
        assert!(p.check(&url("https://anything.test/")).is_ok());
        for no in [
            "http://127.0.0.1/", "http://2130706433/", "http://0x7f.1/", "http://[::1]/",
            "http://[::ffff:10.0.0.1]/", "http://169.254.169.254/", "http://localhost/",
            "http://db.internal/", "http://[64:ff9b::a9fe:a9fe]/",
        ] {
            assert!(p.check(&url(no)).unwrap_err().contains("SSRF blocked"), "{no}");
        }
        let p = policy(&["10.0.3.4:5432"]);
        assert!(p.check(&url("http://10.0.3.4:5432/")).is_ok());
        assert!(p.check(&url("http://10.0.3.4/")).is_err());
        assert!(Target::parse("169.254.169.254:80").is_err());
        assert!(Target::parse("[fd00:ec2::254]:80").is_err());
        assert!(Target::parse("localhost:80").is_err());
    }

    #[test]
    fn entries_that_are_not_a_host_are_rejected() {
        for bad in ["", "https://a.test", "a.test/path", "*.a.test", "u@a.test", "udp://a.test", "a b", "a.test?x", "a.test#x"] {
            assert!(Target::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(Target::parse("udp://ntp.test:123").unwrap().proto, Proto::Udp);
    }

    #[test]
    fn secrets_need_one_source_a_host_and_a_usable_value() {
        let secret = |host: &str, env: Option<&str>, file: Option<&str>| SecretConfig {
            host: host.into(),
            env: env.map(Into::into),
            file: file.map(Into::into),
        };
        assert!(secret("a.test", None, None).check("K").is_err());
        assert!(secret("a.test", Some("X"), Some("/x")).check("K").is_err());
        assert!(secret("*", Some("X"), None).check("K").is_err());
        assert!(secret("10.0.0.1", Some("X"), None).check("K").is_err());
        assert!(secret("a.test", Some("X"), None).check("bad name; rm").is_err());
        assert!(secret("a.test", Some("NANO_TEST_UNSET_VAR"), None).load().is_err());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        std::fs::write(&path, "short\n").unwrap();
        assert!(secret("a.test", None, path.to_str()).load().is_err());
        std::fs::write(&path, "long enough\r\nInjected: 1").unwrap();
        assert!(secret("a.test", None, path.to_str()).load().is_err());
        std::fs::write(&path, "long-enough-value\n").unwrap();
        assert_eq!(*secret("a.test", None, path.to_str()).load().unwrap(), "long-enough-value");
    }

    #[test]
    fn debug_output_never_contains_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        std::fs::write(&path, "super-secret-value").unwrap();
        let config: OutboundConfig = serde_json::from_value(serde_json::json!({
            "secrets": {"K": {"host": "a.test", "file": path}}
        }))
        .unwrap();
        let p = config.resolve("t").unwrap();
        assert!(!format!("{p:?}").contains("super-secret-value"));
        assert!(p.check(&url("https://a.test/")).is_ok(), "a secret allows its host");
    }
}
