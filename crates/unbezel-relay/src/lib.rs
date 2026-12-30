//! One bounded relay worker. Only the trusted bootstrap can install routes.
//! Packets never create state, extend a lease, or nominate a destination.
#![forbid(unsafe_code)]

mod dynamic;
mod dynamic_worker;
mod server;
mod worker;
pub use dynamic::{
    AccountQuota, CompactAddr, DynamicConfig, DynamicGrant, DynamicPeer, DynamicRouter,
    DynamicStats, MAX_DYNAMIC_CIRCUITS,
};
pub use dynamic_worker::{DynamicWorker, WorkerCmd, WorkerHandle};
pub use server::{
    NodeStats, ParsedHttpHead, ProbeResponse, RelayServer, RendezvousRequest, RendezvousResponse,
    ServerConfig, TlsMode, TokenFile, WorkerStatsView, extract_query_param, load_token_file,
    parse_http_request_head, parse_token_file_str,
};
pub use worker::Worker;

use std::{
    collections::hash_map::RandomState,
    fmt,
    hash::{BuildHasher, Hasher},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use unbezel_relay_proto::{Circuit, Key, MTU, Packet};

pub const MAX_GRANTS: usize = 4096;

pub(crate) const EMPTY_SLOT: u16 = u16::MAX;
pub(crate) const SECOND: u64 = 1_000_000_000;

/// Loopback fixtures are passed on a private pipe. Never log the ticket material.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub account: u64,
    pub fingerprint: [u8; 32],
    pub addr: SocketAddr,
    pub secret: [u8; 32],
}

impl fmt::Debug for Binding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Binding").finish_non_exhaustive()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub id: u64,
    pub generation: u32,
    pub peers: [Binding; 2],
}

impl Grant {
    pub fn circuit(&self) -> Circuit {
        Circuit {
            id: self.id,
            generation: self.generation,
        }
    }
}

/// Limits apply independently to each account, across all its directions and circuits.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub ttl_secs: u32,
    pub packets_per_second: u32,
    pub bytes_per_second: u32,
    pub allowance_bytes: u64,
    pub grants: Vec<Grant>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Stats {
    pub forwarded: u64,
    pub bytes: u64,
    pub malformed: u64,
    pub denied: u64,
    pub replayed: u64,
    pub limited: u64,
    pub send_errors: u64,
    /// Microseconds, from batch receipt through successful submission to the OS.
    /// Sampled once per 31 deliveries. The last bucket is an overflow indicator.
    pub dispatch_p99_us: Option<u64>,
    pub receive_pool_bytes: usize,
    pub socket_receive_bytes: Option<usize>,
    pub socket_send_bytes: Option<usize>,
}

/// A verified, replay-checked, rate-limited datagram ready to transmit.
///
/// The caller must report each transmission outcome via [`Router::record_send_result`]
/// (or [`Router::record_send_ok`] / [`Router::record_send_err`]) so delivery stats
/// and send-failure allowance refunds remain exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Forwarded<'a> {
    pub dest: SocketAddr,
    pub payload: &'a [u8],
    pub budget_idx: usize,
}

/// Compact 6-byte IPv4 + port representation; rejects IPv6 addresses explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompactAddrV4 {
    ip: [u8; 4],
    port: u16,
}

impl CompactAddrV4 {
    #[inline]
    fn from_v4(addr: SocketAddrV4) -> Self {
        Self {
            ip: addr.ip().octets(),
            port: addr.port(),
        }
    }

    #[inline]
    fn matches_v4(self, ip: [u8; 4], port: u16) -> bool {
        self.port == port && self.ip == ip
    }

    #[inline]
    fn to_socket_addr(self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(self.ip), self.port))
    }
}

/// 128-bit sliding replay window packed to 24 bytes (8-byte aligned, no padding).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Window {
    highest: u64,
    seen: [u64; 2],
}

impl Window {
    #[inline]
    pub(crate) fn accept(&mut self, seq: u64) -> bool {
        let mut seen = u128::from(self.seen[0]) | (u128::from(self.seen[1]) << 64);
        if seq > self.highest {
            let gap = seq - self.highest;
            seen = if gap >= 128 { 1 } else { (seen << gap) | 1 };
            self.highest = seq;
            self.seen = [seen as u64, (seen >> 64) as u64];
            return true;
        }
        let age = self.highest - seq;
        if age >= 128 || ((seen >> age) & 1) != 0 {
            return false;
        }
        seen |= 1_u128 << age;
        self.seen = [seen as u64, (seen >> 64) as u64];
        true
    }
}

/// Compact per-circuit routing entry. Hot lookup/address/replay metadata sits at
/// the front so denied/replayed packets avoid touching the HMAC key cache lines.
#[derive(Debug)]
struct Route {
    id: u64,
    generation: u32,
    budget: u16,
    sources: [CompactAddrV4; 2],
    replays: [Window; 2],
    keys: [Key; 2],
}

/// Fixed-point tokens, one second maximum burst. Relative nanosecond clock avoids
/// per-packet `Instant` arithmetic and skips refill on same-timestamp batches.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Budget {
    pub(crate) last_ns: u64,
    pub(crate) bytes: u64,
    pub(crate) packets: u64,
    pub(crate) remaining: u64,
}

impl Budget {
    #[inline]
    pub(crate) fn consume_ns(
        &mut self,
        now_ns: u64,
        len: u64,
        rate_bytes: u64,
        rate_packets: u64,
        max_bytes: u64,
        max_packets: u64,
    ) -> bool {
        if now_ns > self.last_ns {
            let delta = (now_ns - self.last_ns).min(SECOND);
            self.last_ns = now_ns;
            self.bytes = (self.bytes + delta * rate_bytes).min(max_bytes);
            self.packets = (self.packets + delta * rate_packets).min(max_packets);
        }
        let byte_cost = len * SECOND;
        if self.remaining < len || self.packets < SECOND || self.bytes < byte_cost {
            return false;
        }
        self.packets -= SECOND;
        self.bytes -= byte_cost;
        self.remaining -= len;
        true
    }
}

#[derive(Debug)]
pub struct Router {
    routes: Box<[Route]>,
    slots: Box<[u16]>,
    /// Non-zero power-of-two mask in hashed mode; `0` in direct-indexed mode.
    slot_mask: usize,
    /// Right-shift (`64 - log2(slots.len())`) for top-bit multiply-shift hashing.
    hash_shift: u32,
    /// Minimum circuit id in direct-indexed mode; unused in hashed mode.
    direct_base: u64,
    /// Per-router OS-seeded hash keys (2-step avalanche; anti-HashDoS across all 64 bits).
    hash_seed: u64,
    hash_seed2: u64,
    hash_xor: u64,
    budgets: Box<[Budget]>,
    rate_bytes: u64,
    rate_packets: u64,
    max_bytes: u64,
    max_packets: u64,
    start: Instant,
    ttl_ns: u64,
    expires: Instant,
    stats: Stats,
}

fn validate_grants(grants: &[Grant]) -> Result<(u64, u64, Vec<u16>, usize), &'static str> {
    let channels = grants.len();
    // Validate device pairs, loopback addresses (stack bitset = 0 heap allocs),
    // non-zero secrets, and collect min/max circuit ids.
    let mut used_ports = [0_u64; 1024];
    let mut min_id = u64::MAX;
    let mut max_id = 0_u64;
    for grant in grants {
        let [a, b] = &grant.peers;
        if a.account != b.account || a.fingerprint == b.fingerprint || grant.generation == 0 {
            return Err("invalid device pair");
        }
        for peer in &grant.peers {
            let SocketAddr::V4(v4) = peer.addr else {
                return Err("invalid, conflicting or non-loopback binding");
            };
            let port = v4.port();
            if *v4.ip() != Ipv4Addr::LOCALHOST || port == 0 || peer.secret == [0; 32] {
                return Err("invalid, conflicting or non-loopback binding");
            }
            let word = usize::from(port >> 6);
            let bit = 1_u64 << (port & 63);
            if used_ports[word] & bit != 0 {
                return Err("invalid, conflicting or non-loopback binding");
            }
            used_ports[word] |= bit;
        }
        min_id = min_id.min(grant.id);
        max_id = max_id.max(grant.id);
    }

    // Verify all direction secrets are globally unique via compact sorted pointers.
    let mut secrets = Vec::with_capacity(2 * channels);
    for grant in grants {
        secrets.push(&grant.peers[0].secret);
        secrets.push(&grant.peers[1].secret);
    }
    secrets.sort_unstable();
    if secrets.windows(2).any(|w| w[0] == w[1]) {
        return Err("invalid, conflicting or non-loopback binding");
    }
    drop(secrets);

    // Verify each device fingerprint belongs to at most one account.
    let mut owners = Vec::with_capacity(2 * channels);
    for grant in grants {
        owners.push((&grant.peers[0].fingerprint, grant.peers[0].account));
        owners.push((&grant.peers[1].fingerprint, grant.peers[1].account));
    }
    owners.sort_unstable_by_key(|&(fp, _)| fp);
    if owners
        .windows(2)
        .any(|w| w[0].0 == w[1].0 && w[0].1 != w[1].1)
    {
        return Err("invalid, conflicting or non-loopback binding");
    }
    drop(owners);

    // Assign dense account budget indices without a HashMap.
    let mut account_grants = Vec::with_capacity(channels);
    for (idx, grant) in grants.iter().enumerate() {
        account_grants.push((grant.peers[0].account, idx as u16));
    }
    account_grants.sort_unstable_by_key(|&(acc, _)| acc);
    let mut grant_budgets = vec![0_u16; channels];
    let mut num_accounts = 0_usize;
    let mut prev = None;
    for (acc, grant_idx) in account_grants {
        if prev != Some(acc) {
            num_accounts += 1;
            prev = Some(acc);
        }
        grant_budgets[usize::from(grant_idx)] = (num_accounts - 1) as u16;
    }
    Ok((min_id, max_id, grant_budgets, num_accounts))
}

impl Router {
    pub fn new(config: Config, now: Instant) -> Result<Self, &'static str> {
        let channels = config.grants.len();
        if !(1..=MAX_GRANTS).contains(&channels)
            || !(1..=3600).contains(&config.ttl_secs)
            || config.packets_per_second == 0
            || config.bytes_per_second < MTU as u32
            || config.allowance_bytes == 0
        {
            return Err("invalid relay capacity or lifetime");
        }
        let rate_bytes = u64::from(config.bytes_per_second);
        let rate_packets = u64::from(config.packets_per_second);
        let max_bytes = rate_bytes * SECOND;
        let max_packets = rate_packets * SECOND;

        let (min_id, max_id, grant_budgets, num_accounts) = validate_grants(&config.grants)?;

        let budgets = vec![
            Budget {
                last_ns: 0,
                bytes: max_bytes,
                packets: max_packets,
                remaining: config.allowance_bytes,
            };
            num_accounts
        ]
        .into_boxed_slice();

        // Generate per-router OS-seeded hash parameters for open-addressed table.
        let rs = RandomState::new();
        let mut h1 = rs.build_hasher();
        h1.write_u64(0x9E37_79B9_7F4A_7C15);
        let hash_seed = h1.finish() | 1;
        let mut h2 = rs.build_hasher();
        h2.write_u64(0xBF58_476D_1CE4_E5B9);
        let hash_seed2 = h2.finish() | 1;
        let mut h3 = rs.build_hasher();
        h3.write_u64(0x94D0_49BB_1331_11EB);
        let hash_xor = h3.finish();

        // Use direct-index table when circuit ids span a compact range; otherwise
        // use a flat power-of-two open-addressed index table (load factor <= 0.5).
        let span = max_id.saturating_sub(min_id);
        let direct_limit = (channels * 2).clamp(16, MAX_GRANTS * 2) as u64;
        let use_direct = span < direct_limit;
        let (mut slots, slot_mask, hash_shift, direct_base) = if use_direct {
            (vec![EMPTY_SLOT; (span + 1) as usize], 0, 0, min_id)
        } else {
            let cap = (channels * 2).next_power_of_two().max(8);
            (vec![EMPTY_SLOT; cap], cap - 1, 64 - cap.trailing_zeros(), 0)
        };

        let mut routes: Vec<Route> = Vec::with_capacity(channels);
        for (idx, grant) in config.grants.into_iter().enumerate() {
            let idx_u16 = idx as u16;
            let id = grant.id;
            if use_direct {
                let slot = &mut slots[(id - direct_base) as usize];
                if *slot != EMPTY_SLOT {
                    return Err("duplicate channel");
                }
                *slot = idx_u16;
            } else {
                let mut pos = Self::hash_raw(id, hash_xor, hash_seed, hash_seed2, hash_shift);
                loop {
                    let cur = slots[pos];
                    if cur == EMPTY_SLOT {
                        slots[pos] = idx_u16;
                        break;
                    }
                    if routes[usize::from(cur)].id == id {
                        return Err("duplicate channel");
                    }
                    pos = (pos + 1) & slot_mask;
                }
            }
            let [p0, p1] = grant.peers;
            let (SocketAddr::V4(v0), SocketAddr::V4(v1)) = (p0.addr, p1.addr) else {
                return Err("invalid, conflicting or non-loopback binding");
            };
            routes.push(Route {
                id,
                generation: grant.generation,
                budget: grant_budgets[idx],
                sources: [CompactAddrV4::from_v4(v0), CompactAddrV4::from_v4(v1)],
                replays: [Window::default(); 2],
                keys: [Key::new(&p0.secret), Key::new(&p1.secret)],
            });
        }

        let ttl_ns = u64::from(config.ttl_secs) * SECOND;
        Ok(Self {
            routes: routes.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            slot_mask,
            hash_shift,
            direct_base,
            hash_seed,
            hash_seed2,
            hash_xor,
            budgets,
            rate_bytes,
            rate_packets,
            max_bytes,
            max_packets,
            start: now,
            ttl_ns,
            expires: now + Duration::from_secs(config.ttl_secs.into()),
            stats: Stats::default(),
        })
    }

    /// 2-step keyed multiply-shift avalanche mixing all 64 input bits (including
    /// bits `45..63`) into the top `log2(cap)` bucket bits.
    #[inline]
    fn hash_raw(id: u64, hash_xor: u64, hash_seed: u64, hash_seed2: u64, shift: u32) -> usize {
        let mut x = (id ^ hash_xor).wrapping_mul(hash_seed);
        x ^= x >> 33;
        x = x.wrapping_mul(hash_seed2);
        (x >> shift) as usize
    }

    #[inline]
    fn lookup_index(&self, id: u64) -> Option<usize> {
        if self.slot_mask == 0 {
            let off = usize::try_from(id.checked_sub(self.direct_base)?).ok()?;
            let idx = *self.slots.get(off)?;
            return (idx != EMPTY_SLOT).then_some(usize::from(idx));
        }
        let mut pos = Self::hash_raw(
            id,
            self.hash_xor,
            self.hash_seed,
            self.hash_seed2,
            self.hash_shift,
        );
        loop {
            let idx = self.slots[pos];
            if idx == EMPTY_SLOT {
                return None;
            }
            let idx_usize = usize::from(idx);
            if self.routes[idx_usize].id == id {
                return Some(idx_usize);
            }
            pos = (pos + 1) & self.slot_mask;
        }
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub const fn route_bytes() -> usize {
        size_of::<Route>()
    }

    /// Expiry deadline matching this router's configured TTL.
    #[inline]
    pub fn expires(&self) -> Instant {
        self.expires
    }

    /// Converts a monotonic `Instant` to relative nanoseconds since router creation.
    /// Call once per RX batch and reuse across [`Router::prepare_forward_ns`] or
    /// [`Router::forward_at`].
    #[inline]
    pub fn now_ns(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.start)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }

    /// Returns `true` once `now_ns` has reached or passed the router's TTL.
    #[inline]
    pub fn is_expired_ns(&self, now_ns: u64) -> bool {
        now_ns >= self.ttl_ns
    }

    /// Parses, looks up, checks source binding & expiry, verifies the cryptographic
    /// MAC in constant time, advances the 128-bit replay window (only after auth),
    /// and deducts account rate/allowance budgets.
    #[inline]
    pub fn prepare_forward_ns<'a>(
        &mut self,
        now_ns: u64,
        source: SocketAddr,
        bytes: &'a [u8],
    ) -> Option<Forwarded<'a>> {
        let Some(packet) = Packet::parse(bytes) else {
            self.stats.malformed += 1;
            return None;
        };
        if now_ns >= self.ttl_ns {
            self.stats.denied += 1;
            return None;
        }
        let SocketAddr::V4(src_v4) = source else {
            self.stats.denied += 1;
            return None;
        };
        let circuit = packet.circuit();
        let Some(route_idx) = self.lookup_index(circuit.id) else {
            self.stats.denied += 1;
            return None;
        };
        let route = &mut self.routes[route_idx];
        if route.generation != circuit.generation {
            self.stats.denied += 1;
            return None;
        }
        let src_ip = src_v4.ip().octets();
        let src_port = src_v4.port();
        let dir = if route.sources[0].matches_v4(src_ip, src_port) {
            0
        } else if route.sources[1].matches_v4(src_ip, src_port) {
            1
        } else {
            self.stats.denied += 1;
            return None;
        };
        let expected_circuit = Circuit {
            id: route.id,
            generation: route.generation,
        };
        let Some((seq, body)) = packet.verify_with_key(expected_circuit, &route.keys[dir]) else {
            self.stats.denied += 1;
            return None;
        };
        if !route.replays[dir].accept(seq) {
            self.stats.replayed += 1;
            return None;
        }
        let budget_idx = usize::from(route.budget);
        let dest = route.sources[1 - dir];
        let len = body.len() as u64;
        if !self.budgets[budget_idx].consume_ns(
            now_ns,
            len,
            self.rate_bytes,
            self.rate_packets,
            self.max_bytes,
            self.max_packets,
        ) {
            self.stats.limited += 1;
            return None;
        }
        Some(Forwarded {
            dest: dest.to_socket_addr(),
            payload: body,
            budget_idx,
        })
    }

    /// Records a successful transmission prepared by [`Router::prepare_forward_ns`].
    #[inline]
    pub fn record_send_ok(&mut self, payload_len: usize) {
        self.stats.forwarded += 1;
        self.stats.bytes += payload_len as u64;
    }

    /// Records a failed transmission prepared by [`Router::prepare_forward_ns`],
    /// refunding the account's total allowance bytes while keeping rate tokens spent.
    #[inline]
    pub fn record_send_err(&mut self, budget_idx: usize, payload_len: usize) {
        if let Some(budget) = self.budgets.get_mut(budget_idx) {
            budget.remaining = budget.remaining.saturating_add(payload_len as u64);
        }
        self.stats.send_errors += 1;
    }

    /// Records the outcome of transmitting a datagram prepared by [`Router::prepare_forward_ns`].
    #[inline]
    pub fn record_send_result(&mut self, budget_idx: usize, payload_len: usize, ok: bool) {
        if ok {
            self.record_send_ok(payload_len);
        } else {
            self.record_send_err(budget_idx, payload_len);
        }
    }

    /// Forward directly using precomputed relative nanoseconds from [`Router::now_ns`].
    #[inline]
    pub fn forward_at(
        &mut self,
        now_ns: u64,
        source: SocketAddr,
        bytes: &[u8],
        send: impl FnOnce(SocketAddr, &[u8]) -> bool,
    ) {
        if let Some(fwd) = self.prepare_forward_ns(now_ns, source, bytes) {
            let ok = send(fwd.dest, fwd.payload);
            self.record_send_result(fwd.budget_idx, fwd.payload.len(), ok);
        }
    }

    /// Forward directly from the receive buffer. The destination only receives
    /// the inner datagram and authenticates it with the existing end-to-end protocol.
    #[inline]
    pub fn forward(
        &mut self,
        now: Instant,
        source: SocketAddr,
        bytes: &[u8],
        send: impl FnOnce(SocketAddr, &[u8]) -> bool,
    ) {
        let now_ns = self.now_ns(now);
        self.forward_at(now_ns, source, bytes, send);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upper_bit_varying_ids_disperse_across_hash_table() {
        let now = Instant::now();
        let n = 1024_usize;
        let grants: Vec<Grant> = (0..n as u64)
            .map(|k| {
                let id = (k << 45) | 1;
                Grant {
                    id,
                    generation: 1,
                    peers: [2 * k + 1, 2 * k + 2].map(|idx| {
                        let mut fp = [0_u8; 32];
                        fp[..8].copy_from_slice(&idx.to_be_bytes());
                        let mut secret = fp;
                        secret[31] = 1;
                        Binding {
                            account: k + 1,
                            fingerprint: fp,
                            secret,
                            addr: (Ipv4Addr::LOCALHOST, 20000 + idx as u16).into(),
                        }
                    }),
                }
            })
            .collect();
        let router = Router::new(
            Config {
                ttl_secs: 60,
                packets_per_second: 100_000,
                bytes_per_second: 100_000_000,
                allowance_bytes: 1_000_000_000,
                grants,
            },
            now,
        )
        .unwrap();
        assert_ne!(router.slot_mask, 0, "expected open-addressed hashed table");
        let mut buckets = vec![false; router.slots.len()];
        let mut max_probe = 0_usize;
        for k in 0..n as u64 {
            let id = (k << 45) | 1;
            let start = Router::hash_raw(
                id,
                router.hash_xor,
                router.hash_seed,
                router.hash_seed2,
                router.hash_shift,
            );
            buckets[start] = true;
            let mut pos = start;
            let mut probes = 1_usize;
            loop {
                let idx = router.slots[pos];
                assert_ne!(idx, EMPTY_SLOT);
                if router.routes[usize::from(idx)].id == id {
                    break;
                }
                pos = (pos + 1) & router.slot_mask;
                probes += 1;
            }
            max_probe = max_probe.max(probes);
            assert_eq!(router.lookup_index(id), Some(k as usize));
        }
        let distinct = buckets.into_iter().filter(|&b| b).count();
        // With 1024 keys in 2048 slots, expected distinct initial buckets is ~806 (vs 1 on blind spot).
        assert!(distinct >= 500, "poor upper-bit dispersion: {distinct}");
        assert!(max_probe <= 64, "excessive probe length: {max_probe}");
    }
}
