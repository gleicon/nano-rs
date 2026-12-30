//! Which addresses an isolate may never reach. One list for both worker kinds.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// True when `ip` is not a public unicast address: loopback, private, link-local
/// (cloud metadata), carrier NAT, multicast, reserved, or an IPv6 form that
/// embeds one of those.
pub fn is_internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_internal_v4(v4),
        IpAddr::V6(v6) => is_internal_v6(v6),
    }
}

pub fn is_internal_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0                                    // "this network"
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()                 // includes 169.254.169.254
        || (a == 100 && (64..=127).contains(&b)) // carrier NAT
        || (a == 192 && b == 0 && (c == 0 || c == 2)) // protocol assignments, docs
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || (a == 198 && b == 51 && c == 100)  // docs
        || (a == 203 && b == 0 && c == 113)   // docs
        || a >= 224 // multicast, reserved, broadcast
}

fn is_internal_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let tail = || Ipv4Addr::from(((s[6] as u32) << 16) | s[7] as u32);
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_internal_v4(v4);
    }
    // NAT64 and 6to4 carry an IPv4 destination inside the address.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_internal_v4(tail());
    }
    if s[0] == 0x2002 {
        return is_internal_v4(Ipv4Addr::from(((s[1] as u32) << 16) | s[2] as u32));
    }
    // Everything routable on the public internet today is in 2000::/3.
    (s[0] & 0xe000) != 0x2000
        || (s[0] == 0x2001 && s[1] == 0x0db8) // docs
        || (s[0] == 0x2001 && s[1] == 0) // Teredo
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_addresses_are_recognised_in_every_form() {
        for ip in [
            "0.1.2.3",
            "10.0.0.5",
            "127.0.0.1",
            "100.64.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.168.1.1",
            "198.18.5.5",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "fc00::1",
            "fd00:ec2::254",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "::127.0.0.1",
        ] {
            assert!(is_internal(ip.parse().unwrap()), "{ip} must be internal");
        }
        for ip in [
            "8.8.8.8",
            "104.20.23.154",
            "2606:4700::1111",
            "64:ff9b::808:808",
        ] {
            assert!(!is_internal(ip.parse().unwrap()), "{ip} must be public");
        }
    }
}
