use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_SESSIONS: usize = 64;
const MAX_LOGIN_FAILURES: usize = 10;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED_IPS: usize = 1024;

/// Server-side store for opaque random console session tokens with TTL expiration.
#[derive(Debug, Clone, Default)]
pub struct SessionStore {
    tokens: Arc<Mutex<HashMap<String, Instant>>>,
}

impl SessionStore {
    pub fn issue(&self) -> Result<String, std::io::Error> {
        let tok = generate_token()?;
        if let Ok(mut guard) = self.tokens.lock() {
            let now = Instant::now();
            guard.retain(|_, exp| *exp > now);
            if guard.len() >= MAX_SESSIONS
                && let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, exp)| *exp)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
            guard.insert(tok.clone(), now + SESSION_TTL);
        }
        Ok(tok)
    }

    pub fn revoke(&self, token: &str) {
        if let Ok(mut guard) = self.tokens.lock() {
            guard.remove(token);
        }
    }

    pub fn contains(&self, candidate: &str) -> bool {
        let Ok(mut guard) = self.tokens.lock() else {
            return false;
        };
        let now = Instant::now();
        guard.retain(|_, exp| *exp > now);
        guard
            .keys()
            .any(|tok| constant_time_eq(tok.as_bytes(), candidate.as_bytes()))
    }
}

/// Per-IP sliding-window failure tracker limiting console password brute-forcing.
#[derive(Debug, Clone, Default)]
pub struct LoginRateLimiter {
    attempts: Arc<Mutex<HashMap<IpAddr, (usize, Instant)>>>,
}

impl LoginRateLimiter {
    pub fn is_allowed(&self, ip: IpAddr) -> bool {
        let key = ip.to_canonical();
        let Ok(mut guard) = self.attempts.lock() else {
            return false;
        };
        let now = Instant::now();
        let Some(&(count, since)) = guard.get(&key) else {
            return true;
        };
        if now.duration_since(since) >= LOGIN_WINDOW {
            guard.remove(&key);
            return true;
        }
        count < MAX_LOGIN_FAILURES
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let key = ip.to_canonical();
        let Ok(mut guard) = self.attempts.lock() else {
            return;
        };
        let now = Instant::now();
        if guard.len() >= MAX_TRACKED_IPS {
            guard.retain(|_, (_, since)| now.duration_since(*since) < LOGIN_WINDOW);
        }
        if guard.len() >= MAX_TRACKED_IPS
            && !guard.contains_key(&key)
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (count, since))| (*count, *since))
                .map(|(ip, _)| *ip)
        {
            guard.remove(&oldest);
        }
        match guard.get_mut(&key) {
            Some((count, since)) if now.duration_since(*since) < LOGIN_WINDOW => {
                *count += 1;
            }
            _ => {
                guard.insert(key, (1, now));
            }
        }
    }

    pub fn clear(&self, ip: IpAddr) {
        if let Ok(mut guard) = self.attempts.lock() {
            guard.remove(&ip.to_canonical());
        }
    }
}

/// Returns true when a reverse proxy forwards an external HTTPS request.
pub fn is_https_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
}

/// Validates bearer password or issued session cookie using constant-time comparison.
pub fn is_authenticated(
    expected_password: &str,
    sessions: &SessionStore,
    headers: &HeaderMap,
) -> bool {
    if expected_password.is_empty() {
        return true;
    }
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok())
        && let Some(tok) = auth.strip_prefix("Bearer ")
        && constant_time_eq(tok.as_bytes(), expected_password.as_bytes())
    {
        return true;
    }
    headers
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(extract_session_cookie)
        .is_some_and(|tok| sessions.contains(tok))
}

/// Resolves the real client through `X-Forwarded-For` when the peer is a trusted proxy.
pub fn client_ip(peer: IpAddr, headers: &HeaderMap, trusted_proxies: &[String]) -> IpAddr {
    let is_trusted = |ip: IpAddr| {
        let canonical = ip.to_canonical().to_string();
        trusted_proxies.iter().any(|t| t == &canonical)
    };
    if !is_trusted(peer) {
        return peer;
    }
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .collect::<Vec<_>>();
    for hop in forwarded.iter().rev() {
        let Ok(ip) = hop.trim().parse::<IpAddr>() else {
            return IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
        };
        if !is_trusted(ip) {
            return ip;
        }
    }
    peer
}

/// Blocks DNS rebinding: a password-less console answers loopback Host names only.
pub fn is_trusted_host(expected_password: &str, headers: &HeaderMap) -> bool {
    if !expected_password.is_empty() {
        return true;
    }
    let Some(host) = headers.get("host") else {
        return true;
    };
    host.to_str().is_ok_and(control::is_loopback_host)
}

/// Detects a browser subresource fetch started by another origin, same-site neighbours included.
pub fn is_foreign_fetch(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(control::is_foreign_fetch_site)
}

/// Extracts the `cym_session` cookie token from a Cookie header value.
pub fn extract_session_cookie(cookie_header: &str) -> Option<&str> {
    cookie_header
        .split(';')
        .find_map(|part| part.trim().strip_prefix("cym_session="))
}

/// Enforces mandatory same-origin header matching on state-changing POST requests.
pub fn is_valid_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    !authority.contains('/') && authority.eq_ignore_ascii_case(host)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_token() -> Result<String, std::io::Error> {
    let mut buf = [0u8; 24];
    let mut f = fs::File::open("/dev/urandom")?;
    f.read_exact(&mut buf)?;
    Ok(hex::encode(buf))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn enforces_canonical_ip_allowlist_and_strict_origin_csrf() {
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mapped = IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001));
        let remote = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
        let allow = vec!["127.0.0.1".into()];
        assert!(control::is_source_allowed(local, &allow));
        assert!(control::is_source_allowed(mapped, &allow));
        assert!(!control::is_source_allowed(remote, &allow));

        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("127.0.0.1:3000"));
        assert!(!is_valid_origin(&headers));
        headers.insert("origin", HeaderValue::from_static("http://127.0.0.1:3000"));
        assert!(is_valid_origin(&headers));
    }

    #[test]
    fn evicts_only_oldest_session_and_rate_limits_failed_logins() {
        let store = SessionStore::default();
        let first = store.issue().expect("first");
        let second = store.issue().expect("second");
        for _ in 0..MAX_SESSIONS - 1 {
            let _ = store.issue().expect("fill");
        }
        assert!(!store.contains(&first));
        assert!(store.contains(&second));

        let limiter = LoginRateLimiter::default();
        let ip: IpAddr = "127.0.0.1".parse().expect("ip");
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(limiter.is_allowed(ip));
            limiter.record_failure(ip);
        }
        assert!(!limiter.is_allowed(ip));
        limiter.clear(ip);
        assert!(limiter.is_allowed(ip));
    }

    #[test]
    fn full_table_evicts_the_least_active_ip_instead_of_resetting() {
        let limiter = LoginRateLimiter::default();
        let attacker: IpAddr = "203.0.113.9".parse().expect("ip");
        for _ in 0..MAX_LOGIN_FAILURES {
            limiter.record_failure(attacker);
        }
        for n in 0..MAX_TRACKED_IPS {
            let bits = u32::try_from(n).expect("small");
            limiter.record_failure(IpAddr::V4(Ipv4Addr::from(0x0a00_0000 | bits)));
        }
        assert!(!limiter.is_allowed(attacker));
        assert_eq!(
            limiter.attempts.lock().expect("lock").len(),
            MAX_TRACKED_IPS
        );
    }

    #[test]
    fn foreign_fetch_metadata_is_detected() {
        let mut headers = HeaderMap::new();
        assert!(!is_foreign_fetch(&headers));
        for (site, foreign) in [
            ("same-origin", false),
            ("none", false),
            ("same-site", true),
            ("cross-site", true),
        ] {
            headers.insert("sec-fetch-site", HeaderValue::from_static(site));
            assert_eq!(is_foreign_fetch(&headers), foreign, "{site}");
        }
    }

    #[test]
    fn passwordless_console_only_answers_loopback_hosts() {
        let mut headers = HeaderMap::new();
        assert!(is_trusted_host("", &headers));
        for ok in [
            "127.0.0.1:3000",
            "localhost:3000",
            "[::1]:3000",
            "localhost",
        ] {
            headers.insert("host", HeaderValue::from_static(ok));
            assert!(is_trusted_host("", &headers), "{ok}");
        }
        headers.insert("host", HeaderValue::from_static("rebind.example:3000"));
        assert!(!is_trusted_host("", &headers));
        assert!(is_trusted_host("secret", &headers));
    }

    #[test]
    fn resolves_client_ip_only_through_trusted_proxies() {
        let proxy: IpAddr = "127.0.0.1".parse().expect("ip");
        let trusted = vec!["127.0.0.1".to_string()];
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("127.0.0.1, 203.0.113.7"),
        );
        let real: IpAddr = "203.0.113.7".parse().expect("ip");
        assert_eq!(client_ip(proxy, &headers, &trusted), real);
        assert_eq!(client_ip(proxy, &headers, &[]), proxy);
        let other: IpAddr = "10.0.0.2".parse().expect("ip");
        assert_eq!(client_ip(other, &headers, &trusted), other);
        headers.insert("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
        assert_eq!(
            client_ip(proxy, &headers, &trusted),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
    }
}
