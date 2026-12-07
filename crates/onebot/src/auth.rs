use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    Missing,
    Mismatch,
}

/// Validates Bearer or query access token when a non-empty token is configured.
pub fn verify_access_token(
    expected: &str,
    auth_header: Option<&str>,
    query_token: Option<&str>,
) -> Result<(), AuthFailure> {
    if expected.is_empty() {
        return Ok(());
    }
    let provided = auth_header
        .and_then(strip_bearer)
        .or(query_token)
        .filter(|s| !s.is_empty())
        .ok_or(AuthFailure::Missing)?;

    if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(AuthFailure::Mismatch)
    }
}

/// Computes the OneBot v11 `X-Signature` HMAC-SHA1 header value.
pub fn compute_post_signature(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha1::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(body);
    format!("sha1={}", hex::encode(mac.finalize().into_bytes()))
}

fn strip_bearer(header: &str) -> Option<&str> {
    header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("Token "))
        .map(str::trim)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_missing_and_mismatched_tokens() {
        assert_eq!(verify_access_token("", None, None), Ok(()));
        assert_eq!(
            verify_access_token("secret", None, None),
            Err(AuthFailure::Missing)
        );
        assert_eq!(
            verify_access_token("secret", Some("Bearer wrong"), None),
            Err(AuthFailure::Mismatch)
        );
        assert_eq!(
            verify_access_token("secret", Some("Bearer secret"), None),
            Ok(())
        );
        assert_eq!(verify_access_token("secret", None, Some("secret")), Ok(()));
    }

    #[test]
    fn signs_hmac_sha1_payloads() {
        let sig = compute_post_signature("key", b"The quick brown fox jumps over the lazy dog");
        assert_eq!(sig, "sha1=de7c9b85b8b78aa6bc8a7a36f70a90701c9db4d9");
    }
}
