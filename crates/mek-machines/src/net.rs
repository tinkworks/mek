//! Network tiers for box runs (#288): what a command may reach besides loopback, chosen per run.
//!
//! `offline` is a pipeline job's: loopback only. `registries` and `source` give the command one way out, an HTTPS
//! proxy (`CONNECT host:443`) that `mek job` serves from outside the command's network namespace, which opens a
//! tunnel only to a host on the tier's list ([`allows`]) and only to a public address ([`public`]). The command has no
//! resolver: a tool sends the name to the proxy, so names off the list are never looked up for it. `full` is the
//! machine's network, never Fly's private one (`mek job`'s policy rules). Each list is data here, one host a line,
//! sorted: adding a host is a mek release.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

/// Hosts that serve packages: Rust, Python, JavaScript, Java and Android, Go, and the SDK hosts mek pins.
pub const REGISTRIES: &[&str] = &[
    "crates.io",
    "dl.google.com",
    "files.pythonhosted.org",
    "index.crates.io",
    "maven.google.com",
    "proxy.golang.org",
    "pypi.org",
    "registry.npmjs.org",
    "repo.maven.apache.org",
    "repo1.maven.org",
    "static.crates.io",
    "static.rust-lang.org",
    "sum.golang.org",
];

/// Hosts that serve source besides [`REGISTRIES`]: git dependencies and clones.
pub const SOURCE: &[&str] =
    &["codeload.github.com", "github.com", "gitlab.com", "objects.githubusercontent.com", "raw.githubusercontent.com"];

/// The only port a listed tier opens.
pub const HTTPS: u16 = 443;

/// What a box run's command may reach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// Loopback only.
    Offline,
    /// HTTPS to [`REGISTRIES`] through mek's proxy.
    Registries,
    /// HTTPS to [`REGISTRIES`] and [`SOURCE`] through mek's proxy.
    Source,
    /// The machine's network, without Fly's private one: the owner's default for boxes (#279).
    #[default]
    Full,
}

impl Tier {
    /// Every tier, strictest first, with the name `--net` takes.
    pub const ALL: &'static [(&'static str, Tier)] =
        &[("offline", Tier::Offline), ("registries", Tier::Registries), ("source", Tier::Source), ("full", Tier::Full)];

    /// The tier `name` names.
    #[must_use]
    pub fn named(name: &str) -> Option<Tier> {
        Tier::ALL.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
    }

    /// Whether the command reaches out through mek's proxy.
    #[must_use]
    pub fn proxied(self) -> bool {
        matches!(self, Tier::Registries | Tier::Source)
    }
}

/// Whether `tier`'s proxy opens a tunnel to `host` on `port`: HTTPS only, to a listed host exactly. A name is
/// compared without case and without one trailing dot; a subdomain of a listed host isn't listed.
#[must_use]
pub fn allows(tier: Tier, host: &str, port: u16) -> bool {
    if port != HTTPS {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    let listed = |list: &[&str]| list.iter().any(|h| h.eq_ignore_ascii_case(host));
    match tier {
        Tier::Registries => listed(REGISTRIES),
        Tier::Source => listed(REGISTRIES) || listed(SOURCE),
        Tier::Offline | Tier::Full => false,
    }
}

/// Whether `ip` is on the public internet: not loopback, private, link-local, shared, documentation, multicast,
/// unspecified or reserved, and not Fly's private network (`fdaa::/16`, inside `fc00::/7`). An IPv4 address mapped
/// into IPv6 is judged as IPv4. The proxy connects only to these, so a listed name that resolves inward is refused.
#[must_use]
pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => public_v4(v4),
            None => public_v6(v6),
        },
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        // 100.64.0.0/10, shared address space.
        || (a == 100 && (64..128).contains(&b))
        // 192.0.0.0/24, protocol assignments.
        || (a == 192 && b == 0 && c == 0)
        // 198.18.0.0/15, benchmarking.
        || (a == 198 && (b == 18 || b == 19)))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    // Global unicast is 2000::/3; within it, documentation (2001:db8::/32) isn't reachable.
    let global = first & 0xe000 == 0x2000;
    let documentation = first == 0x2001 && ip.segments()[1] == 0x0db8;
    global && !documentation
}

/// A `CONNECT` request's target, `host:port` or `[v6]:port`: the host and the port, or `None` for anything else.
#[must_use]
pub fn connect_target(head: &str) -> Option<(String, u16)> {
    let line = head.lines().next()?;
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if method != "CONNECT" || !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    let (host, port) = target.rsplit_once(':')?;
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    let fits = !host.is_empty() && host.len() <= 253 && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:".contains(&b));
    fits.then(|| Some((host.to_ascii_lowercase(), port.parse().ok()?)))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lists_are_sorted_lowercase_and_apart() {
        for list in [REGISTRIES, SOURCE] {
            assert!(list.windows(2).all(|w| w[0] < w[1]), "{list:?}");
            assert!(list.iter().all(|h| h.bytes().all(|b| b.is_ascii_lowercase() || b == b'.' || b.is_ascii_digit() || b == b'-')));
        }
        assert!(SOURCE.iter().all(|h| !REGISTRIES.contains(h)));
    }

    #[test]
    fn a_tier_opens_only_its_hosts_on_443() {
        assert!(allows(Tier::Registries, "index.crates.io", 443));
        assert!(allows(Tier::Registries, "Index.Crates.IO.", 443));
        assert!(!allows(Tier::Registries, "index.crates.io", 80));
        assert!(!allows(Tier::Registries, "github.com", 443));
        assert!(allows(Tier::Source, "github.com", 443));
        assert!(allows(Tier::Source, "static.crates.io", 443));
        for sneaky in ["crates.io.example.com", "evilcrates.io", "x.crates.io", "crates.io..", ".crates.io", "example.com"] {
            assert!(!allows(Tier::Source, sneaky, 443), "{sneaky}");
        }
        for tier in [Tier::Offline, Tier::Full] {
            assert!(!allows(tier, "crates.io", 443), "{tier:?} has no proxy");
        }
    }

    #[test]
    fn only_public_addresses_are_reached() {
        for inward in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "198.18.0.1",
            "192.0.0.8",
            "::1",
            "::",
            "fdaa:0:1::3",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!public(inward.parse().expect("an address")), "{inward}");
        }
        for outward in ["1.1.1.1", "151.101.1.137", "2606:4700::1111", "::ffff:8.8.8.8", "2a04:4e42::1"] {
            assert!(public(outward.parse().expect("an address")), "{outward}");
        }
    }

    #[test]
    fn a_connect_line_names_its_target_or_nothing() {
        assert_eq!(connect_target("CONNECT index.crates.io:443 HTTP/1.1\r\nHost: x\r\n\r\n"), Some(("index.crates.io".to_owned(), 443)));
        assert_eq!(connect_target("CONNECT [2606:4700::1]:443 HTTP/1.1\r\n"), Some(("2606:4700::1".to_owned(), 443)));
        assert_eq!(connect_target("CONNECT GitHub.com:443 HTTP/1.0\r\n"), Some(("github.com".to_owned(), 443)));
        for bad in [
            "GET http://crates.io/ HTTP/1.1\r\n",
            "CONNECT crates.io HTTP/1.1\r\n",
            "CONNECT crates.io:99999 HTTP/1.1\r\n",
            "CONNECT crates.io:443 HTTP/2\r\n",
            "CONNECT crates.io:443 HTTP/1.1 extra\r\n",
            "CONNECT a/b:443 HTTP/1.1\r\n",
            "CONNECT :443 HTTP/1.1\r\n",
            "",
        ] {
            assert_eq!(connect_target(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn each_tier_has_one_name_and_full_is_the_default() {
        assert_eq!(Tier::default(), Tier::Full);
        for (name, tier) in Tier::ALL {
            assert_eq!(Tier::named(name), Some(*tier));
        }
        assert_eq!(Tier::named("services"), None);
    }

    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// A host the proxy opens is one of the tier's list, whatever is put around it; a listed host with any
        /// prefix or suffix of other letters is never opened.
        #[test]
        fn only_a_listed_host_is_opened_whatever_surrounds_it() {
            let hosts = (
                gens::usize_range(0..=REGISTRIES.len() + SOURCE.len() - 1),
                gens::string().max_len(12),
                gens::string().max_len(12),
                gens::u32_range(0..=70_000),
            );
            property(hosts, |_cx, (i, before, after, port): (usize, String, String, u32)| -> Result<(), String> {
                let listed = REGISTRIES.iter().chain(SOURCE).nth(i).expect("in range");
                let host = format!("{before}{listed}{after}");
                let Ok(port) = u16::try_from(port) else { return Ok(()) };
                let opened = allows(Tier::Source, &host, port);
                let bare = host.strip_suffix('.').unwrap_or(&host);
                let is_listed = REGISTRIES.iter().chain(SOURCE).any(|h| h.eq_ignore_ascii_case(bare));
                prop_assert_eq!(opened, is_listed && port == HTTPS, "{host}:{port}");
                prop_assert!(!allows(Tier::Registries, &host, port) || REGISTRIES.iter().any(|h| h.eq_ignore_ascii_case(bare)));
                Ok(())
            })
            .check();
        }

        /// Whatever bytes come as a CONNECT line, a target it names fits a host name and is lowercase.
        #[test]
        fn a_connect_target_is_always_a_plain_lowercase_name() {
            property(gens::string().max_len(80), |_cx, text: String| -> Result<(), String> {
                if let Some((host, _)) = connect_target(&format!("CONNECT {text} HTTP/1.1\r\n")) {
                    prop_assert!(!host.is_empty() && host.len() <= 253, "{host:?}");
                    prop_assert!(host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.:".contains(&b)), "{host:?}");
                }
                Ok(())
            })
            .check();
        }
    }
}
