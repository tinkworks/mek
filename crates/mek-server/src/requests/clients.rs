//! Limits per client, in memory only, in a map of at most a fixed number of keys, so one stranger can't
//! spend what every other stranger shares or fill a repository alone.
//!
//! A client has two keys: its own (IPv4 whole, IPv6 by its /64, what one subscriber is given) and its
//! network's (IPv4 /24, IPv6 /48), so rotating addresses within one network meets the network's looser
//! limits. Each key has a token bucket and, per repository, the times of the requests it had kept in the
//! last [`SHARE_FOR_MS`](super::SHARE_FOR_MS), capped. No address is written anywhere: the map is lost at a
//! restart, and so are the counts.

use super::shared_since;
use mek_core::clock::{SharedClock, lock};
use mek_settings::store::Scope;
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

/// One key of the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    V4([u8; 4]),
    /// An IPv4 /24.
    V4Net([u8; 3]),
    /// An IPv6 /64.
    V6([u8; 8]),
    /// An IPv6 /48.
    V6Net([u8; 6]),
    /// No address: every such request shares one key.
    Unknown,
}

/// Who sent a request, as far as the limiter tells them apart: its own key and its network's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Client {
    own: Key,
    net: Option<Key>,
}

impl Client {
    pub(crate) fn of(ip: Option<IpAddr>) -> Client {
        let v4 = |o: [u8; 4]| Client { own: Key::V4(o), net: Some(Key::V4Net([o[0], o[1], o[2]])) };
        match ip {
            Some(IpAddr::V4(addr)) => v4(addr.octets()),
            Some(IpAddr::V6(addr)) => {
                if let Some(mapped) = addr.to_ipv4_mapped() {
                    return v4(mapped.octets());
                }
                let o = addr.octets();
                let (mut own, mut net) = ([0; 8], [0; 6]);
                own.copy_from_slice(&o[..8]);
                net.copy_from_slice(&o[..6]);
                Client { own: Key::V6(own), net: Some(Key::V6Net(net)) }
            }
            None => Client { own: Key::Unknown, net: None },
        }
    }

    fn keys(self) -> Vec<Key> {
        std::iter::once(self.own).chain(self.net).collect()
    }
}

/// The limits of one tier: a bucket refilling `rate` a second up to `burst`, and at most `keep`
/// requests kept per repository in [`SHARE_FOR_MS`](super::SHARE_FOR_MS).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tier {
    pub(crate) rate: f64,
    pub(crate) burst: u32,
    pub(crate) keep: usize,
}

struct Entry {
    tokens: f64,
    at: Instant,
    /// Per repository, when each of its kept requests came (`at_ms`), oldest first.
    kept: BTreeMap<Scope, Vec<u64>>,
}

/// The limits per [`Key`], for at most `max` keys: `own` for a client's own key, `net` for its network's.
pub(crate) struct Clients {
    own: Tier,
    net: Tier,
    max: usize,
    clock: SharedClock,
    entries: Mutex<HashMap<Key, Entry>>,
}

impl Clients {
    pub(crate) fn new(own: Tier, net: Tier, max: usize, clock: SharedClock) -> Self {
        Clients { own, net, max: max.max(2), clock, entries: Mutex::new(HashMap::new()) }
    }

    fn tier(&self, key: Key) -> Tier {
        match key {
            Key::V4Net(_) | Key::V6Net(_) => self.net,
            Key::V4(_) | Key::V6(_) | Key::Unknown => self.own,
        }
    }

    fn refilled(&self, key: Key, entry: &Entry, now: Instant) -> f64 {
        let tier = self.tier(key);
        (entry.tokens + now.saturating_duration_since(entry.at).as_secs_f64() * tier.rate).min(f64::from(tier.burst))
    }

    /// `key`'s entry, made room for if new. When the map is full, the keys whose bucket has refilled and
    /// that hold no kept request go first (forgetting them changes nothing), then the one seen longest
    /// ago, which forgets its counts too. `hold` names keys never to forget now.
    fn entry<'m>(&self, entries: &'m mut HashMap<Key, Entry>, key: Key, hold: &[Key], now: Instant) -> &'m mut Entry {
        if !entries.contains_key(&key) && entries.len() >= self.max {
            entries.retain(|k, e| hold.contains(k) || !e.kept.is_empty() || self.refilled(*k, e, now) < f64::from(self.tier(*k).burst));
            if entries.len() >= self.max
                && let Some(oldest) = entries.iter().filter(|(k, _)| !hold.contains(k)).min_by_key(|(_, e)| e.at).map(|(k, _)| *k)
            {
                entries.remove(&oldest);
            }
        }
        let burst = f64::from(self.tier(key).burst);
        entries.entry(key).or_insert_with(|| Entry { tokens: burst, at: now, kept: BTreeMap::new() })
    }

    /// Takes a token from each of `client`'s keys if each has one; otherwise takes none.
    pub(crate) fn allow(&self, client: Client) -> bool {
        let now = self.clock.now();
        let keys = client.keys();
        let mut entries = lock(&self.entries);
        let mut allowed = true;
        for &key in &keys {
            let entry = self.entry(&mut entries, key, &keys, now);
            let tokens = self.refilled(key, entry, now);
            (entry.tokens, entry.at) = (tokens, now);
            allowed &= tokens >= 1.0;
        }
        if allowed {
            for key in &keys {
                if let Some(entry) = entries.get_mut(key) {
                    entry.tokens -= 1.0;
                }
            }
        }
        allowed
    }

    /// Counts `client`'s request to `scope` at `at_ms` as kept, unless one of its keys has its tier's
    /// `keep` there already: then it counts nothing and answers false.
    pub(crate) fn keep(&self, client: Client, scope: &Scope, at_ms: u64) -> bool {
        let now = self.clock.now();
        let keys = client.keys();
        let since = shared_since(at_ms);
        let mut entries = lock(&self.entries);
        for &key in &keys {
            let cap = self.tier(key).keep;
            let entry = self.entry(&mut entries, key, &keys, now);
            let kept = entry.kept.entry(scope.clone()).or_default();
            kept.retain(|&at| at >= since);
            let full = kept.len() >= cap;
            if kept.is_empty() {
                entry.kept.remove(scope);
            }
            if full {
                return false;
            }
        }
        for &key in &keys {
            self.entry(&mut entries, key, &keys, now).kept.entry(scope.clone()).or_default().push(at_ms);
        }
        true
    }

    /// Takes back what [`Clients::keep`] counted, when the store didn't keep the request after all.
    pub(crate) fn unkeep(&self, client: Client, scope: &Scope, at_ms: u64) {
        let mut entries = lock(&self.entries);
        for key in client.keys() {
            let Some(entry) = entries.get_mut(&key) else { continue };
            let Some(kept) = entry.kept.get_mut(scope) else { continue };
            if let Some(i) = kept.iter().rposition(|&at| at == at_ms) {
                kept.remove(i);
            }
            if kept.is_empty() {
                entry.kept.remove(scope);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        lock(&self.entries).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_core::clock::Fake;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::Arc;
    use std::time::Duration;

    const LOOSE: Tier = Tier { rate: 0.0, burst: 1000, keep: 1000 };

    fn v4(n: u32) -> Client {
        Client::of(Some(IpAddr::V4(Ipv4Addr::from(n))))
    }

    fn v6(text: &str) -> Client {
        Client::of(Some(IpAddr::V6(text.parse::<Ipv6Addr>().expect("v6"))))
    }

    fn widgets() -> Scope {
        Scope::repository("acme", "widgets").expect("scope")
    }

    fn clients(own: Tier, net: Tier, max: usize) -> (Clients, Arc<Fake>) {
        let clock = Arc::new(Fake::at_unix(0));
        (Clients::new(own, net, max, clock.clone()), clock)
    }

    #[test]
    fn a_client_is_limited_alone_and_refills() {
        let (clients, clock) = clients(Tier { rate: 0.5, burst: 2, keep: 10 }, LOOSE, 16);
        assert!(clients.allow(v4(1)) && clients.allow(v4(1)));
        assert!(!clients.allow(v4(1)), "its burst is spent");
        assert!(clients.allow(v4(2)), "another client has its own");
        clock.advance(Duration::from_secs(2));
        assert!(clients.allow(v4(1)), "one token back after 2 s");
        assert!(!clients.allow(v4(1)));
    }

    #[test]
    fn an_ipv6_client_is_its_64_in_its_48_and_a_mapped_ipv4_is_the_ipv4() {
        let (a, b, c, d) = (v6("2001:db8:1:2::1"), v6("2001:db8:1:2:ffff::9"), v6("2001:db8:1:3::1"), v6("2001:db8:2:2::1"));
        assert_eq!(a, b);
        assert_ne!(a.own, c.own);
        assert_eq!(a.net, c.net, "one /48");
        assert_ne!(a.net, d.net);
        let mapped = Client::of(Some(Ipv4Addr::new(192, 0, 2, 7).to_ipv6_mapped().into()));
        assert_eq!(mapped, Client::of(Some(Ipv4Addr::new(192, 0, 2, 7).into())));
        assert_eq!(v4(0xc000_0207).net, v4(0xc000_02ff).net, "one /24");
    }

    #[test]
    fn many_64s_in_one_48_are_limited_together() {
        let (clients, _) = clients(Tier { rate: 0.0, burst: 5, keep: 10 }, Tier { rate: 0.0, burst: 15, keep: 10 }, 4096);
        let allowed = (0..100).filter(|n| clients.allow(v6(&format!("2001:db8:7:{n:x}::1")))).count();
        assert_eq!(allowed, 15, "the /48's burst, not 5 for each /64");
        assert!(clients.allow(v6("2001:db8:8::1")), "another /48 isn't limited");
    }

    #[test]
    fn a_refused_request_takes_no_token_from_its_other_key() {
        let (clients, _) = clients(Tier { rate: 0.0, burst: 1, keep: 10 }, Tier { rate: 0.0, burst: 2, keep: 10 }, 64);
        assert!(clients.allow(v4(0x0a00_0001)));
        assert!(!clients.allow(v4(0x0a00_0001)), "its own bucket is empty");
        assert!(clients.allow(v4(0x0a00_0002)), "so its network's still has one");
    }

    #[test]
    fn one_client_stops_at_its_cap_while_another_is_still_kept() {
        let (clients, _) = clients(Tier { rate: 0.0, burst: 100, keep: 3 }, Tier { rate: 0.0, burst: 100, keep: 5 }, 64);
        for at in 0..3 {
            assert!(clients.keep(v4(0x0a00_0001), &widgets(), at));
        }
        assert!(!clients.keep(v4(0x0a00_0001), &widgets(), 3), "its own cap");
        assert!(clients.keep(v4(0x0a00_0001), &Scope::repository("acme", "gadgets").expect("scope"), 3), "per repository");
        assert!(clients.keep(v4(0x0a01_0001), &widgets(), 3), "another client, in another /24");
        assert!(clients.keep(v4(0x0a00_0002), &widgets(), 3) && clients.keep(v4(0x0a00_0003), &widgets(), 3));
        assert!(!clients.keep(v4(0x0a00_0004), &widgets(), 3), "the /24's cap");
        clients.unkeep(v4(0x0a00_0003), &widgets(), 3);
        assert!(clients.keep(v4(0x0a00_0004), &widgets(), 3), "taken back");
        let later = super::super::SHARE_FOR_MS.saturating_add(3);
        assert!(clients.keep(v4(0x0a00_0001), &widgets(), later), "its first ones no longer count");
    }

    #[test]
    fn the_map_stays_bounded_and_forgets_the_oldest() {
        let (clients, clock) = clients(Tier { rate: 0.0, burst: 1, keep: 10 }, LOOSE, 4);
        for n in 0..1000u32 {
            assert!(clients.allow(v4(n << 8)), "a new client starts full: {n}");
            assert!(clients.len() <= 4, "{}", clients.len());
            clock.advance(Duration::from_millis(1));
        }
        assert!(!clients.allow(v4(999 << 8)), "the newest is still held");
        assert!(clients.allow(v4(0)), "the oldest was forgotten");
    }

    #[test]
    fn refilled_keys_holding_nothing_are_forgotten_before_counts() {
        let tier = Tier { rate: 1.0, burst: 1, keep: 1 };
        let (clients, clock) = clients(tier, tier, 6);
        let (counted, idle) = (v4(0x0100_0000), v4(0x0200_0000));
        assert!(clients.allow(counted) && clients.keep(counted, &widgets(), 0));
        assert!(clients.allow(idle));
        clock.advance(Duration::from_secs(5));
        assert!(clients.allow(v4(0x0300_0000)) && clients.allow(v4(0x0400_0000)), "two new clients make room");
        assert!(clients.len() <= 6);
        assert!(!clients.keep(counted, &widgets(), 1), "the counted client is still at its cap");
    }
}
