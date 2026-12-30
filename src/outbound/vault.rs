//! An app's vault: every secret the app owns, in one file only nano reads.
//!
//! ```json
//! {
//!   "app": "agent.example.com",
//!   "secrets": {
//!     "GITHUB_TOKEN": { "host": "api.github.com", "value": "ghp_..." }
//!   }
//! }
//! ```
//!
//! A vault names its app, so pointing another app at it fails. Errors never quote
//! the file's contents.

use super::{Host, Proto, Target};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

/// Shorter values would match ordinary text when responses are scrubbed.
const SECRET_LEN_MIN: usize = 8;
const VAULT_BYTES_MAX: u64 = 1024 * 1024;

// No `Debug`: these hold plain values.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultFile {
    app: String,
    secrets: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    host: String,
    value: String,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

/// A checked secret: name, the one host and port it may go to, and its value.
pub(super) struct Loaded {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub value: Zeroizing<String>,
}

/// Open `app`'s vault at `path`.
pub(super) fn open(path: &Path, app: &str) -> Result<Vec<Loaded>> {
    let meta = std::fs::metadata(path).context("cannot open the vault")?;
    if !meta.is_file() || meta.len() > VAULT_BYTES_MAX {
        bail!("the vault must be a regular file of at most {VAULT_BYTES_MAX} bytes");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o007 != 0 {
            bail!("every user on this machine can access the vault; chmod 600 it");
        }
    }
    let text = Zeroizing::new(std::fs::read_to_string(path).context("cannot read the vault")?);
    // serde quotes what it found, which here could be a secret.
    let vault: VaultFile = serde_json::from_str(&text).map_err(|e| {
        anyhow!(
            "the vault is not valid at line {}, column {}",
            e.line(),
            e.column()
        )
    })?;
    if !vault.app.eq_ignore_ascii_case(app) {
        bail!("this vault belongs to another app");
    }
    vault
        .secrets
        .iter()
        .map(|(name, entry)| {
            // A malformed name may be a value pasted in the wrong place.
            if !is_variable_name(name) {
                bail!("a secret's name does not look like an environment variable");
            }
            check(name, entry).with_context(|| format!("secret {name}"))
        })
        .collect()
}

fn is_variable_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn check(name: &str, entry: &Entry) -> Result<Loaded> {
    let target = Target::parse(&entry.host).map_err(|_| anyhow!("`host` is not a host name"))?;
    let Target {
        proto: Proto::Tcp,
        host: Host::Name(host),
        port,
    } = target
    else {
        bail!("`host` must be one host name");
    };
    let value = &entry.value;
    if value.len() < SECRET_LEN_MIN {
        bail!("the value is shorter than {SECRET_LEN_MIN} characters");
    }
    if !value.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        bail!("the value has characters that cannot go in an HTTP header");
    }
    Ok(Loaded {
        name: name.to_string(),
        host,
        port,
        value: Zeroizing::new(value.clone()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn try_open(content: &str, mode: u32) -> Result<Vec<Loaded>> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.json");
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        open(&path, "a.example")
    }

    fn vault(app: &str, name: &str, host: &str, value: &str) -> String {
        serde_json::json!({"app": app, "secrets": {name: {"host": host, "value": value}}})
            .to_string()
    }

    #[test]
    fn an_app_opens_its_own_vault() {
        let text = vault("A.example", "KEY", "api.test:8443", "long-enough-value");
        let found = try_open(&text, 0o600).unwrap();
        assert_eq!(
            (
                found[0].name.as_str(),
                found[0].host.as_str(),
                found[0].port
            ),
            ("KEY", "api.test", 8443)
        );
        assert_eq!(*found[0].value, "long-enough-value");
        assert!(try_open(&text, 0o440).is_ok());
    }

    #[test]
    fn another_apps_vault_and_open_permissions_are_refused() {
        let other = vault("b.example", "KEY", "api.test", "long-enough-value");
        assert!(try_open(&other, 0o600).is_err());
        let own = vault("a.example", "KEY", "api.test", "long-enough-value");
        assert!(try_open(&own, 0o644).is_err());
    }

    #[test]
    fn bad_entries_fail_without_quoting_the_value() {
        const LEAK: &str = "do-not-print-me";
        for text in [
            vault("a.example", "KEY", "*", LEAK),
            vault("a.example", "KEY", "10.0.0.1", LEAK),
            vault("a.example", "KEY", LEAK.replace('-', "/").as_str(), LEAK),
            vault("a.example", LEAK, "api.test", LEAK),
            vault("a.example", "KEY", "api.test", &format!("{LEAK}\r\nX: 1")),
            vault("a.example", "KEY", "api.test", "short"),
            format!(r#"{{"app":"a.example","secrets":{{"KEY":"{LEAK}"}}}}"#),
            format!(
                r#"{{"app":"a.example","secrets":{{"KEY":{{"host":"api.test","value":"x","{LEAK}":1}}}}}}"#
            ),
        ] {
            let Err(e) = try_open(&text, 0o600) else {
                panic!("accepted {text}")
            };
            let shown = format!("{e:#} {e:?}");
            assert!(
                !shown.contains(LEAK) && !shown.contains("do/not"),
                "{shown}"
            );
        }
    }
}
