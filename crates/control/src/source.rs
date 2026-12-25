use std::net::IpAddr;

/// Loopback, private, CGNAT and link-local ranges accepted by default.
pub const LOCAL_NETWORK_SOURCES: &[&str] = &[
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "169.254.0.0/16",
    "::1/128",
    "fc00::/7",
    "fe80::/10",
];

pub fn local_network_sources() -> Vec<String> {
    LOCAL_NETWORK_SOURCES
        .iter()
        .map(|entry| (*entry).to_owned())
        .collect()
}

/// One `allowed_ips` or `trusted_proxies` entry: `*`, a single address, or a CIDR range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRule {
    Any,
    Net { base: IpAddr, prefix: u8 },
}

impl SourceRule {
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw == "*" {
            return Some(Self::Any);
        }
        let (addr, prefix) = match raw.split_once('/') {
            Some((addr, prefix)) => (addr.parse::<IpAddr>().ok()?, Some(prefix.parse().ok()?)),
            None => (raw.parse::<IpAddr>().ok()?, None),
        };
        let base = addr.to_canonical();
        let mapped_bits = address_width(addr) - address_width(base);
        let prefix = prefix
            .unwrap_or(address_width(addr))
            .checked_sub(mapped_bits)?;
        (prefix <= address_width(base)).then_some(Self::Net { base, prefix })
    }

    pub fn matches(self, ip: IpAddr) -> bool {
        match self {
            Self::Any => true,
            Self::Net { base, prefix } => same_network(base, ip.to_canonical(), prefix),
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, Self::Any | Self::Net { prefix: 0, .. })
    }
}

pub fn is_source_allowed(ip: IpAddr, entries: &[String]) -> bool {
    entries
        .iter()
        .filter_map(|entry| SourceRule::parse(entry))
        .any(|rule| rule.matches(ip))
}

pub fn allows_any_source(entries: &[String]) -> bool {
    entries
        .iter()
        .filter_map(|entry| SourceRule::parse(entry))
        .any(SourceRule::is_open)
}

pub fn validate_sources(field: &str, entries: &[String]) -> Result<(), String> {
    match entries
        .iter()
        .find(|entry| SourceRule::parse(entry).is_none())
    {
        Some(bad) => Err(format!("{field} entry '{bad}' is not an address or CIDR")),
        None => Ok(()),
    }
}

fn address_width(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

fn same_network(base: IpAddr, ip: IpAddr, prefix: u8) -> bool {
    match (base, ip) {
        (IpAddr::V4(b), IpAddr::V4(i)) => {
            network_bits(u32::from(b).into(), 32, prefix)
                == network_bits(u32::from(i).into(), 32, prefix)
        }
        (IpAddr::V6(b), IpAddr::V6(i)) => {
            network_bits(b.into(), 128, prefix) == network_bits(i.into(), 128, prefix)
        }
        _ => false,
    }
}

fn network_bits(bits: u128, width: u8, prefix: u8) -> u128 {
    bits.checked_shr(u32::from(width - prefix)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(raw: &str) -> IpAddr {
        raw.parse().expect("test address")
    }

    #[test]
    fn local_defaults_accept_private_ranges_only() {
        let local = local_network_sources();
        for allowed in [
            "127.0.0.1",
            "10.1.2.3",
            "172.31.255.1",
            "192.168.1.20",
            "100.100.1.1",
            "169.254.0.5",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.1.20",
        ] {
            assert!(is_source_allowed(ip(allowed), &local), "{allowed}");
        }
        for denied in [
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "2001:db8::1",
            "::ffff:1.1.1.1",
        ] {
            assert!(!is_source_allowed(ip(denied), &local), "{denied}");
        }
    }

    #[test]
    fn parses_addresses_cidrs_and_wildcards() {
        let entries = vec!["203.0.113.7".to_owned(), "2001:db8::/32".to_owned()];
        assert!(is_source_allowed(ip("203.0.113.7"), &entries));
        assert!(!is_source_allowed(ip("203.0.113.8"), &entries));
        assert!(is_source_allowed(ip("2001:db8:1::9"), &entries));
        assert!(!is_source_allowed(ip("1.2.3.4"), &[]));
        assert!(is_source_allowed(ip("1.2.3.4"), &["*".to_owned()]));
        assert!(is_source_allowed(ip("1.2.3.4"), &["0.0.0.0/0".to_owned()]));
    }

    #[test]
    fn ipv4_mapped_entries_match_plain_ipv4_peers() {
        let entries = vec![
            "::ffff:127.0.0.1".to_owned(),
            "::ffff:10.0.0.0/104".to_owned(),
        ];
        assert!(is_source_allowed(ip("127.0.0.1"), &entries));
        assert!(is_source_allowed(ip("10.9.9.9"), &entries));
        assert!(!is_source_allowed(ip("127.0.0.2"), &entries));
        assert!(!is_source_allowed(ip("11.0.0.1"), &entries));
        assert_eq!(SourceRule::parse("::ffff:10.0.0.0/8"), None);
    }

    #[test]
    fn flags_open_lists_and_rejects_malformed_entries() {
        assert!(allows_any_source(&["*".to_owned()]));
        assert!(allows_any_source(&["::/0".to_owned()]));
        assert!(!allows_any_source(&local_network_sources()));
        assert!(validate_sources("webui.allowed_ips", &local_network_sources()).is_ok());
        for bad in ["10.0.0.0/33", "lan", "10.0.0.1/", "::/129"] {
            assert!(validate_sources("x", &[bad.to_owned()]).is_err(), "{bad}");
        }
    }
}
