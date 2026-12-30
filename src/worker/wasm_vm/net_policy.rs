//! Egress policy for wasm-vm guest networking — the "security group".
//!
//! The guest's network backend asks this before every outbound TCP connect / UDP
//! flow: given the resolved destination (IPv4 + port + proto), may it go out? The
//! model is **deny by default**: nothing egresses unless an allow rule matches,
//! with a hard floor that blocks loopback / private / link-local / cloud-metadata
//! addresses even when a `0.0.0.0/0` rule or `allow_all` is set (unless the
//! operator explicitly drops the floor with `allow_private`).
//!
//! The decision lives host-side (here), not in guest-visible JS, so the guest
//! cannot bypass it. An allowed name resolves to a stand-in address that only this
//! worker understands (see `net_runtime`), so a name rule admits that name and not
//! whatever else shares its IP.
//!
//! New configurations use the app-level `outbound` section, compiled here by
//! [`NetPolicy::from_outbound`]. `wasm_vm.network` keeps working until 3.0.

use crate::outbound::{Host, Outbound, Proto};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

/// Transport a rule applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetProto {
    Tcp,
    Udp,
}

/// One allow rule: a transport, an IPv4 CIDR, and a port set (empty = any port).
#[derive(Debug, Clone)]
pub struct NetRule {
    pub proto: NetProto,
    pub cidr: Ipv4Cidr,
    /// Allowed ports; empty means every port.
    pub ports: Vec<u16>,
}

impl NetRule {
    fn matches(&self, proto: NetProto, ip: Ipv4Addr, port: u16) -> bool {
        self.proto == proto
            && self.cidr.contains(ip)
            && (self.ports.is_empty() || self.ports.contains(&port))
    }
}

/// An IPv4 CIDR (`a.b.c.d/len`), stored as a network address + prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Cidr {
    network: u32,
    prefix_len: u8,
}

impl Ipv4Cidr {
    /// Parse `a.b.c.d` (implicit /32) or `a.b.c.d/len`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (addr, len) = match s.split_once('/') {
            Some((a, l)) => {
                let len: u8 = l.parse().map_err(|_| format!("bad prefix in '{s}'"))?;
                if len > 32 {
                    return Err(format!("prefix /{len} > 32 in '{s}'"));
                }
                (a, len)
            }
            None => (s, 32),
        };
        let ip: Ipv4Addr = addr.parse().map_err(|_| format!("bad IPv4 in '{s}'"))?;
        let bits = u32::from(ip);
        let mask = Self::mask(len);
        Ok(Self { network: bits & mask, prefix_len: len })
    }

    fn mask(len: u8) -> u32 {
        if len == 0 {
            0
        } else {
            u32::MAX << (32 - len)
        }
    }

    fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = Self::mask(self.prefix_len);
        (u32::from(ip) & mask) == self.network
    }
}

/// One hostname allow rule: a transport, a hostname, and a port set. The host side
/// resolves the name (via the guest's `lookup`) and admits exactly the IPs it
/// returns — so `to: "api.example.com"` reaches that name's addresses without the
/// operator pinning a CIDR. Matched case-insensitively against the exact name;
/// wildcards/suffixes are not modeled.
#[derive(Debug, Clone)]
pub struct NameRule {
    pub proto: NetProto,
    /// Lowercased, trailing-dot-stripped hostname.
    pub host: String,
    /// Allowed ports; empty means every port.
    pub ports: Vec<u16>,
}

/// Compiled egress policy for one wasm-vm app.
#[derive(Debug, Clone, Default)]
pub struct NetPolicy {
    /// Allow rules; a connect is permitted if any matches (after the floor).
    pub rules: Vec<NetRule>,
    /// Hostname allow rules; the resolved IPs are admitted at `lookup` time.
    pub name_rules: Vec<NameRule>,
    /// Drop the private/loopback/link-local/metadata floor (operator opt-in).
    pub allow_private: bool,
    /// Allow every destination and port (still subject to the floor unless
    /// `allow_private`). The trusted single-tenant escape hatch.
    pub allow_all: bool,
    /// Literal addresses the operator listed one by one; these may be private.
    pub pinned: Vec<(NetProto, Ipv4Addr, u16)>,
    /// Set when the app uses `outbound`: holds the secrets to swap in.
    pub outbound: Option<Arc<Outbound>>,
}

impl NetPolicy {
    /// Compile the app-level `outbound` policy for a guest.
    pub fn from_outbound(outbound: Arc<Outbound>) -> Self {
        let mut policy = Self::default();
        for target in outbound.targets() {
            let proto = match target.proto {
                Proto::Tcp => NetProto::Tcp,
                Proto::Udp => NetProto::Udp,
            };
            match &target.host {
                Host::Any => policy.allow_all = true,
                Host::Name(host) => policy.name_rules.push(NameRule {
                    proto,
                    host: host.clone(),
                    ports: vec![target.port],
                }),
                Host::Ip(IpAddr::V4(ip)) => policy.pinned.push((proto, *ip, target.port)),
                // The guest's network stack is IPv4 only.
                Host::Ip(IpAddr::V6(_)) => {}
            }
        }
        policy.outbound = Some(outbound);
        policy
    }

    /// The outbound policy when `name` has a secret bound to it.
    pub fn secrets_for(&self, name: &str) -> Option<&Arc<Outbound>> {
        self.outbound.as_ref().filter(|o| o.bound_port(name).is_some())
    }

    /// Every name a rule mentions, sorted, without duplicates.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.name_rules.iter().map(|r| r.host.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    /// Decide one outbound destination. `true` = connect, `false` = refuse.
    pub fn allows(&self, proto: NetProto, ip: Ipv4Addr, port: u16) -> bool {
        if self.pinned.contains(&(proto, ip, port)) {
            return true;
        }
        // Hard floor next: it overrides allow_all and any rule unless dropped.
        if !self.allow_private && is_floor_blocked(ip) {
            return false;
        }
        if self.allow_all {
            return true;
        }
        self.rules.iter().any(|r| r.matches(proto, ip, port))
    }

    /// True when the hard floor denies this IP (loopback / RFC1918 / CGNAT /
    /// link-local / cloud-metadata / reserved), unless the operator dropped the
    /// floor with `allow_private`. The caller applies this to name-rule IPs so a
    /// hostname that resolves to a floor address (DNS rebinding) cannot reach it.
    pub fn floor_denied(&self, ip: Ipv4Addr) -> bool {
        !self.allow_private && is_floor_blocked(ip)
    }

    /// True when no rule allows anything and `allow_all` is off — the guest has no
    /// egress at all (the default). Lets the caller skip wiring the backend.
    pub fn is_deny_all(&self) -> bool {
        !self.allow_all
            && self.rules.is_empty()
            && self.name_rules.is_empty()
            && self.pinned.is_empty()
    }

    /// Effects (proto, ports) for every name rule matching `name` (case-insensitive,
    /// exact host). Empty = no rule matched, so the resolved IPs are not admitted.
    pub fn name_effects(&self, name: &str) -> Vec<(NetProto, Vec<u16>)> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        self.name_rules
            .iter()
            .filter(|r| r.host == name)
            .map(|r| (r.proto, r.ports.clone()))
            .collect()
    }

    /// Whether the guest may resolve *any* name: `allow_all`, or a rule that
    /// *explicitly* lists port 53 (the `dns` preset). An any-port rule (empty
    /// `ports`) does NOT grant DNS — DNS to the host resolver must be opted into on
    /// purpose. A name rule grants resolution only for the names it matches (checked
    /// via `name_effects` in `lookup`), not a general resolver channel — so a guest
    /// cannot use the host resolver as an exfil/scan channel for arbitrary names.
    pub fn allows_dns(&self) -> bool {
        self.allow_all || self.rules.iter().any(|r| r.ports.contains(&53))
    }
}

/// Addresses blocked by the hard floor, shared with the JS worker's `fetch()`.
fn is_floor_blocked(ip: Ipv4Addr) -> bool {
    crate::outbound::addr::is_internal_v4(ip)
}

/// Expand a named preset to its standard allow rules. Unknown names return `None`
/// so the config layer can report them.
pub fn preset_rules(name: &str) -> Option<Vec<NetRule>> {
    let any = |proto: NetProto, ports: &[u16]| NetRule {
        proto,
        cidr: Ipv4Cidr { network: 0, prefix_len: 0 }, // 0.0.0.0/0
        ports: ports.to_vec(),
    };
    let rules = match name {
        // Lets a guest send any name to any resolver, which is enough to smuggle
        // data out. Name rules resolve without it.
        "dns" => vec![any(NetProto::Udp, &[53]), any(NetProto::Tcp, &[53])],
        "http" => vec![any(NetProto::Tcp, &[80])],
        "https" => vec![any(NetProto::Tcp, &[443])],
        "web" => vec![any(NetProto::Tcp, &[80, 443])],
        "postgres" => vec![any(NetProto::Tcp, &[5432])],
        "mysql" => vec![any(NetProto::Tcp, &[3306])],
        "redis" => vec![any(NetProto::Tcp, &[6379])],
        "smtp" => vec![any(NetProto::Tcp, &[25, 465, 587])],
        "ntp" => vec![any(NetProto::Udp, &[123])],
        _ => return None,
    };
    Some(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn deny_all_by_default() {
        let p = NetPolicy::default();
        assert!(p.is_deny_all());
        assert!(!p.allows(NetProto::Tcp, ip("104.20.23.154"), 443));
    }

    #[test]
    fn allow_rule_matches_cidr_and_port() {
        let p = NetPolicy {
            rules: vec![NetRule {
                proto: NetProto::Tcp,
                cidr: Ipv4Cidr::parse("104.20.0.0/16").unwrap(),
                ports: vec![443],
            }],
            ..Default::default()
        };
        assert!(p.allows(NetProto::Tcp, ip("104.20.23.154"), 443));
        assert!(!p.allows(NetProto::Tcp, ip("104.20.23.154"), 80)); // wrong port
        assert!(!p.allows(NetProto::Tcp, ip("8.8.8.8"), 443)); // outside cidr
        assert!(!p.allows(NetProto::Udp, ip("104.20.23.154"), 443)); // wrong proto
    }

    #[test]
    fn floor_blocks_private_and_metadata_even_with_allow_all() {
        let p = NetPolicy { allow_all: true, ..Default::default() };
        assert!(p.allows(NetProto::Tcp, ip("8.8.8.8"), 443)); // public: ok
        for blocked in ["127.0.0.1", "10.0.0.5", "192.168.1.1", "172.16.0.1", "169.254.169.254", "100.64.0.1", "0.0.0.0"] {
            assert!(!p.allows(NetProto::Tcp, ip(blocked), 443), "{blocked} must be floor-blocked");
        }
    }

    #[test]
    fn allow_private_drops_the_floor() {
        let p = NetPolicy {
            allow_all: true,
            allow_private: true,
            ..Default::default()
        };
        assert!(p.allows(NetProto::Tcp, ip("10.0.0.5"), 5432)); // now reachable
    }

    #[test]
    fn empty_ports_means_any_port() {
        let p = NetPolicy {
            rules: vec![NetRule {
                proto: NetProto::Tcp,
                cidr: Ipv4Cidr::parse("8.8.8.8").unwrap(),
                ports: vec![],
            }],
            ..Default::default()
        };
        assert!(p.allows(NetProto::Tcp, ip("8.8.8.8"), 22));
        assert!(p.allows(NetProto::Tcp, ip("8.8.8.8"), 9999));
    }

    #[test]
    fn cidr_parse_rejects_garbage() {
        assert!(Ipv4Cidr::parse("not.an.ip").is_err());
        assert!(Ipv4Cidr::parse("1.2.3.4/33").is_err());
        assert!(Ipv4Cidr::parse("1.2.3.4").is_ok());
        assert!(Ipv4Cidr::parse("0.0.0.0/0").is_ok());
    }

    #[test]
    fn floor_blocks_extra_special_ranges() {
        let p = NetPolicy { allow_all: true, ..Default::default() };
        for blocked in ["0.1.2.3", "192.0.0.1", "198.18.5.5", "240.0.0.1", "255.255.255.255"] {
            assert!(!p.allows(NetProto::Tcp, ip(blocked), 443), "{blocked} must be floor-blocked");
        }
    }

    #[test]
    fn dns_gating() {
        assert!(!NetPolicy::default().allows_dns());
        assert!(NetPolicy { allow_all: true, ..Default::default() }.allows_dns());
        let dns = NetPolicy {
            rules: preset_rules("dns").unwrap(),
            ..Default::default()
        };
        assert!(dns.allows_dns());
        let web = NetPolicy {
            rules: preset_rules("web").unwrap(), // 80/443 only, no 53
            ..Default::default()
        };
        assert!(!web.allows_dns());
        // An any-port rule must NOT incidentally grant DNS (policy-differential).
        let anyport = NetPolicy {
            rules: vec![NetRule { proto: NetProto::Tcp, cidr: Ipv4Cidr::parse("1.2.3.4/32").unwrap(), ports: vec![] }],
            ..Default::default()
        };
        assert!(!anyport.allows_dns());
    }

    #[test]
    fn name_effects_match_case_insensitively() {
        let p = NetPolicy {
            name_rules: vec![NameRule {
                proto: NetProto::Tcp,
                host: "api.example.com".to_string(),
                ports: vec![443],
            }],
            ..Default::default()
        };
        // Exact (any case, trailing dot) matches; others do not.
        assert_eq!(p.name_effects("API.Example.com").len(), 1);
        assert_eq!(p.name_effects("api.example.com.").len(), 1);
        assert!(p.name_effects("other.example.com").is_empty());
        // A name rule does NOT open a general resolver (no explicit 53 / allow_all),
        // and grants no direct IP allow.
        assert!(!p.allows_dns());
        assert!(!p.allows(NetProto::Tcp, ip("104.20.23.154"), 443));
        assert!(!p.is_deny_all());
    }

    #[test]
    fn floor_denied_overrides_name_rule_ips() {
        // Default floor: a name rule's resolved IP is still floor-denied (DNS
        // rebinding to loopback/RFC1918/metadata cannot slip through).
        let p = NetPolicy {
            name_rules: vec![NameRule {
                proto: NetProto::Tcp,
                host: "evil.example".to_string(),
                ports: vec![80],
            }],
            ..Default::default()
        };
        for blocked in ["127.0.0.1", "10.0.0.5", "169.254.169.254", "192.168.1.1"] {
            assert!(p.floor_denied(ip(blocked)), "{blocked} must stay floor-denied");
        }
        assert!(!p.floor_denied(ip("8.8.8.8")));
        // Dropping the floor lifts it (operator opt-in).
        let open = NetPolicy { allow_private: true, ..p };
        assert!(!open.floor_denied(ip("169.254.169.254")));
    }

    #[test]
    fn presets_expand() {
        assert!(preset_rules("https").is_some());
        assert!(preset_rules("postgres").is_some());
        assert!(preset_rules("nope").is_none());
    }
}
