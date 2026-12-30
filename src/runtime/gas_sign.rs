//! Host-side signing of the Google OAuth2 service-account assertion.
//!
//! `nano:gas` used to read `GOOGLE_SERVICE_ACCOUNT_KEY` inside the isolate and sign
//! the JWT in JavaScript, which meant tenant code could read the private key. The
//! key now stays in Rust (see [`crate::runtime::vfs_bindings::current_gas_key`]) and
//! this module builds and signs the assertion, so the isolate only sees the finished
//! token. Errors never include the key material.

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::Sha256;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::RsaPrivateKey;
use serde::Deserialize;

/// The scopes the Apps Script shim needs. Fixed here, not tenant-controlled.
const SCOPE: &str = "https://www.googleapis.com/auth/spreadsheets \
https://www.googleapis.com/auth/documents https://www.googleapis.com/auth/drive";
const AUD: &str = "https://oauth2.googleapis.com/token";
/// Google caps assertion lifetime at one hour.
const EXPIRY_SECS: u64 = 3600;

#[derive(Deserialize)]
struct ServiceAccount {
    client_email: String,
    private_key: String,
}

/// Build the OAuth2 JWT assertion from the service-account JSON and sign it RS256.
/// Returns `header.claim.signature`. The private key never leaves this function.
pub fn sign_google_assertion(key_json: &str) -> Result<String> {
    // A parse error must not echo the key, so discard serde's (value-bearing) message.
    let account: ServiceAccount = serde_json::from_str(key_json)
        .map_err(|_| anyhow!("GOOGLE_SERVICE_ACCOUNT_KEY is not valid service-account JSON"))?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock before epoch")?
        .as_secs();

    let header = r#"{"alg":"RS256","typ":"JWT"}"#;
    let claim = serde_json::json!({
        "iss": account.client_email,
        "scope": SCOPE,
        "aud": AUD,
        "iat": now,
        "exp": now + EXPIRY_SECS,
    })
    .to_string();

    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header),
        URL_SAFE_NO_PAD.encode(claim)
    );

    let private_key = RsaPrivateKey::from_pkcs8_pem(account.private_key.trim())
        .map_err(|_| anyhow!("service-account private_key is not a valid PKCS#8 PEM key"))?;
    let signing_key = SigningKey::<Sha256>::new(private_key);
    let signature = signing_key
        .try_sign(signing_input.as_bytes())
        .map_err(|_| anyhow!("failed to sign the assertion"))?;

    Ok(format!(
        "{}.{}",
        signing_input,
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs8::EncodePrivateKey;

    /// A throwaway service-account JSON with a freshly generated 2048-bit key.
    fn fake_account() -> String {
        let mut rng = rand::thread_rng();
        let key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let pem = key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap().to_string();
        serde_json::json!({
            "client_email": "svc@example.iam.gserviceaccount.com",
            "private_key": pem,
        })
        .to_string()
    }

    #[test]
    fn signs_a_three_part_jwt() {
        let jwt = sign_google_assertion(&fake_account()).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3, "a JWT has three dot-separated parts");
        // Header decodes to the expected RS256 type.
        let header = URL_SAFE_NO_PAD.decode(parts[0]).unwrap();
        assert_eq!(header, br#"{"alg":"RS256","typ":"JWT"}"#);
        // Claim carries the service-account email as issuer.
        let claim = String::from_utf8(URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert!(claim.contains("svc@example.iam.gserviceaccount.com"));
        assert!(claim.contains(AUD));
    }

    #[test]
    fn bad_json_does_not_echo_the_key() {
        let err = sign_google_assertion(r#"{"private_key":"SECRET-DO-NOT-LEAK"}"#)
            .unwrap_err()
            .to_string();
        assert!(!err.contains("SECRET-DO-NOT-LEAK"), "{err}");
    }
}
