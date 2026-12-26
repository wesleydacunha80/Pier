//! The kernel's byte counter of a machine's main network interface.
//!
//! Compiled into both `pier-core` and `pier-agent` (which includes this very
//! file by path): the agent reports the reading of its machine in `/metrics`,
//! next to CPU and memory, and the core adds the readings up. It therefore
//! uses nothing but `std` and `serde`.
//!
//! Only the interface of the default route is read. Whatever a container, a
//! bridge or the WireGuard mesh exchanges with the outside also crosses it, so
//! adding those interfaces would count the same bytes twice.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// One reading of the counter, which starts at zero when the machine boots.
#[derive(Serialize, Deserialize)]
pub struct Reading {
    pub iface: String,
    /// Changes with every boot of the machine.
    pub boot_id: String,
    /// Unix time of the reading and of the boot, by the machine's own clock.
    pub at: i64,
    pub booted_at: i64,
    /// Bytes received and sent.
    pub rx: i64,
    pub tx: i64,
}

/// Whether the server's own interface can be seen from here. A container on a
/// Docker network has only its end of a virtual cable, which carries the
/// traffic of Pier itself and nothing else; one on the host's network sees it all.
pub fn supported() -> bool {
    if !Path::new("/proc/net/dev").exists() {
        return false;
    }
    let in_container =
        Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
    !in_container || main_interface().is_some_and(|iface| !is_virtual_cable(&iface))
}

/// One end of a veth pair names the other end, not itself, as its link.
fn is_virtual_cable(iface: &str) -> bool {
    let index = |file: &str| std::fs::read_to_string(format!("/sys/class/net/{iface}/{file}")).ok();
    match (index("ifindex"), index("iflink")) {
        (Some(own), Some(link)) => own.trim() != link.trim(),
        _ => true,
    }
}

/// The counter now; `None` where it cannot be seen or there is no route out.
pub fn read() -> Option<Reading> {
    if !supported() {
        return None;
    }
    let iface = main_interface()?;
    let dev = std::fs::read_to_string("/proc/net/dev").ok()?;
    let (rx, tx) = counters(&dev, &iface)?;
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let uptime: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let at = i64::try_from(now.as_secs()).ok()?;
    Some(Reading {
        iface,
        boot_id: boot_id.trim().to_string(),
        at,
        booted_at: at - uptime as i64,
        rx,
        tx,
    })
}

/// The interface of the default route: IPv4, or IPv6 on a host without it.
fn main_interface() -> Option<String> {
    let table = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    default_route_v4(&table("/proc/net/route"))
        .or_else(|| default_route_v6(&table("/proc/net/ipv6_route")))
}

/// Of several default routes, Linux uses the one with the lowest metric.
fn default_route_v4(table: &str) -> Option<String> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            // Iface Destination Gateway Flags RefCnt Use Metric Mask ...
            let f: Vec<&str> = line.split_whitespace().collect();
            let default = *f.get(1)? == "00000000" && *f.get(7)? == "00000000";
            let metric: u32 = f.get(6)?.parse().ok()?;
            (default && f[0] != "lo").then(|| (metric, f[0].to_string()))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, iface)| iface)
}

fn default_route_v6(table: &str) -> Option<String> {
    table
        .lines()
        .filter_map(|line| {
            // dest len src len next-hop metric refcnt use flags iface
            let f: Vec<&str> = line.split_whitespace().collect();
            let iface = *f.get(9)?;
            let default = f[1] == "00" && f[0].bytes().all(|b| b == b'0');
            let metric = u32::from_str_radix(f[5], 16).ok()?;
            // The kernel lists its "unreachable" default route on `lo`.
            (default && iface != "lo").then(|| (metric, iface.to_string()))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, iface)| iface)
}

/// Bytes received and sent by `iface`, from the text of `/proc/net/dev`.
fn counters(dev: &str, iface: &str) -> Option<(i64, i64)> {
    dev.lines().find_map(|line| {
        let (name, values) = line.split_once(':')?;
        if name.trim() != iface {
            return None;
        }
        let mut values = values.split_whitespace();
        let rx = values.next()?.parse().ok()?;
        // Eight receive columns, then the sent bytes.
        let tx = values.nth(7)?.parse().ok()?;
        Some((rx, tx))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_interface_of_the_default_route() {
        let v4 =
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                  docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
                  eth1\t00000000\t0101A8C0\t0003\t0\t0\t200\t00000000\t0\t0\t0\n\
                  ens3\t00000000\t0100000A\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";
        assert_eq!(default_route_v4(v4).as_deref(), Some("ens3"));
        assert_eq!(default_route_v4("Iface\tDestination\n"), None);

        let zero = "0".repeat(32);
        let v6 = format!(
            "{zero} 00 {zero} 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 ens3\n\
             {zero} 00 {zero} 00 {zero} ffffffff 00000001 00000000 00200200 lo\n"
        );
        assert_eq!(default_route_v6(&v6).as_deref(), Some("ens3"));
    }

    #[test]
    fn reads_the_bytes_of_one_interface() {
        let dev = "Inter-|   Receive                                                |  Transmit\n \
                   face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    \
                   lo:     100       1    0    0    0     0          0         0      100       1    0    0    0     0       0          0\n  \
                   ens3: 5000000000 20 0 0 0 0 0 0 7000000000 30 0 0 0 0 0 0\n";
        assert_eq!(counters(dev, "ens3"), Some((5_000_000_000, 7_000_000_000)));
        assert_eq!(counters(dev, "eth0"), None);
    }
}
