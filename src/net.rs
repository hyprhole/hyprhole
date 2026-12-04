//! Which local addresses the daemon listens on (HTTP and WebRTC ICE).
//!
//! Policy: loopback, plus private LAN ranges and the Tailscale interface. Never
//! public addresses, never container bridges.

use std::net::{IpAddr, Ipv4Addr};

fn is_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xc0) == 64
}

fn is_virtual_bridge(name: &str) -> bool {
    ["docker", "br-", "veth", "virbr", "vnet", "lxc", "podman", "cni", "flannel"].iter().any(|p| name.starts_with(p))
}

/// Non-loopback addresses eligible for listening / ICE candidates.
pub fn remote_addrs(interfaces: &[String]) -> Vec<(String, IpAddr)> {
    let Ok(ifs) = if_addrs::get_if_addrs() else { return vec![] };
    let mut out = vec![];
    for i in ifs {
        let IpAddr::V4(v4) = i.ip() else { continue };
        if v4.is_loopback() {
            continue;
        }
        let ok = if interfaces.is_empty() {
            !is_virtual_bridge(&i.name) && (i.name.starts_with("tailscale") || v4.is_private() || is_cgnat(v4))
        } else {
            interfaces.iter().any(|n| n == &i.name)
        };
        if ok {
            out.push((i.name.clone(), IpAddr::V4(v4)));
        }
    }
    out.sort_by_key(|a| a.1);
    out.dedup_by(|a, b| a.1 == b.1);
    out
}

/// All addresses for the HTTP listener: loopback plus [`remote_addrs`].
pub fn listen_addrs(interfaces: &[String]) -> Vec<IpAddr> {
    let mut v = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
    v.extend(remote_addrs(interfaces).into_iter().map(|(_, ip)| ip));
    v
}
