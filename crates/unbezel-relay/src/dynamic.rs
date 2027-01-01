//! Dynamic multi-tenant relay router for production public-internet operation.
//!
//! Security and performance properties:
//! - 100% safe Rust (`#![forbid(unsafe_code)]`).
//! - Zero heap allocations on steady-state forwarding and control hot paths.
//! - Stateless 1-RTT return-routability challenge/confirm (`UBRC`, strict 60B 1:1
//!   symmetry) prevents IP spoofing, UDP reflection/amplification, and pending-state `DoS`.
//! - Backward-shift flat open-addressed table with a randomized per-table
//!   hash preserves O(1) lookup without tombstone decay across millions of circuit churns.
//! - Explicit IPv4 / IPv6 canonical separation prevents `[::1]` vs `127.0.0.1` confusion.

use std::{
    collections::{HashMap, hash_map::RandomState},
    fmt,
    hash::BuildHasher,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::Instant,
};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use unbezel_relay_proto::{
    CONTROL_FLAG_PEER_BOUND, CONTROL_PACKET, Circuit, ControlFrame, ControlOp, ControlPacket, Key,
    MTU, Packet, STUN_MAX_RESPONSE_LEN, TAG, ct_eq_16, encode_stun_binding_response_into,
    parse_stun_binding_request,
};

use super::{Budget, EMPTY_SLOT, Forwarded, SECOND, Window};

/// Maximum circuits a single dynamic worker shard may hold (`u16::MAX` reserved as `EMPTY_SLOT`).
pub const MAX_DYNAMIC_CIRCUITS: usize = 65_535;
/// Default stateless challenge time bucket in seconds (accepts current + previous bucket).
const DEFAULT_CHALLENGE_BUCKET_SECS: u64 = 10;
/// Rotate the ephemeral stateless cookie key every 30 seconds while accepting previous key.
const COOKIE_ROTATE_INTERVAL_NS: u64 = 30 * SECOND;
/// Domain separation prefix for stateless return-routability challenge cookies.
const COOKIE_DOMAIN: &[u8] = b"unbezel-ubrc-cookie-v1";
/// Per-worker STUN Binding response rate limit (requests/sec) to prevent UDP reflection abuse.
const STUN_RATE_PER_SEC: u64 = 2_000;
/// Per-worker STUN token bucket burst capacity.
const STUN_BURST: u64 = 512;

/// Canonical 20-byte IPv4 / IPv6 / Unbound endpoint address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactAddr {
    ip: [u8; 16],
    port: u16,
    family: u8, // 0 = unbound, 4 = IPv4, 6 = IPv6
}

impl CompactAddr {
    pub const UNBOUND: Self = Self {
        ip: [0; 16],
        port: 0,
        family: 0,
    };

    #[inline]
    pub const fn is_bound(self) -> bool {
        self.family != 0 && self.port != 0
    }

    #[inline]
    pub fn from_socket_addr(addr: SocketAddr) -> Option<Self> {
        let port = addr.port();
        if port == 0 {
            return None;
        }
        match addr {
            SocketAddr::V4(v4) => {
                let ip_v4 = *v4.ip();
                if ip_v4.is_unspecified() || ip_v4.is_multicast() || ip_v4.is_broadcast() {
                    return None;
                }
                let mut ip = [0u8; 16];
                ip[..4].copy_from_slice(&ip_v4.octets());
                Some(Self {
                    ip,
                    port,
                    family: 4,
                })
            }
            SocketAddr::V6(v6) => {
                let ip_v6 = *v6.ip();
                if ip_v6.is_unspecified() || ip_v6.is_multicast() {
                    return None;
                }
                Some(Self {
                    ip: ip_v6.octets(),
                    port,
                    family: 6,
                })
            }
        }
    }

    #[inline]
    pub fn matches(self, addr: SocketAddr) -> bool {
        if !self.is_bound() || self.port != addr.port() {
            return false;
        }
        match (self.family, addr) {
            (4, SocketAddr::V4(v4)) => self.ip[..4] == v4.ip().octets(),
            (6, SocketAddr::V6(v6)) => self.ip == v6.ip().octets(),
            _ => false,
        }
    }

    #[inline]
    pub fn to_socket_addr(self) -> Option<SocketAddr> {
        match self.family {
            4 => Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(self.ip[0], self.ip[1], self.ip[2], self.ip[3]),
                self.port,
            ))),
            6 => Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(self.ip),
                self.port,
                0,
                0,
            ))),
            _ => None,
        }
    }
}

/// Configuration for one Share-Nothing dynamic worker shard.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DynamicConfig {
    pub max_circuits: usize,
    pub max_accounts: usize,
    pub max_circuits_per_account: u16,
    pub default_packets_per_second: u32,
    pub default_bytes_per_second: u32,
    pub default_allowance_bytes: u64,
}

impl Default for DynamicConfig {
    fn default() -> Self {
        Self {
            max_circuits: 8_192,
            max_accounts: 8_192,
            max_circuits_per_account: 32,
            default_packets_per_second: 100_000,
            default_bytes_per_second: 128_000_000,
            default_allowance_bytes: 100 * 1024 * 1024 * 1024, // 100 GiB default per-account quota
        }
    }
}

/// Per-account quota override supplied when installing a grant.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AccountQuota {
    pub packets_per_second: u32,
    pub bytes_per_second: u32,
    pub allowance_bytes: u64,
}

/// One direction binding inside a [`DynamicGrant`]. Never log the secret.
#[derive(Clone)]
pub struct DynamicPeer {
    pub fingerprint: [u8; 32],
    pub secret: [u8; 32],
    /// Optional pre-validated source address (primarily for tests; production uses `None`
    /// and binds via 1-RTT `UBRC` return-routability handshake).
    pub prebound: Option<SocketAddr>,
}

impl fmt::Debug for DynamicPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicPeer")
            .field("prebound", &self.prebound)
            .finish_non_exhaustive()
    }
}

/// Authorized bidirectional circuit provisioned dynamically by the trusted control plane.
#[derive(Debug, Clone)]
pub struct DynamicGrant {
    pub id: u64,
    pub generation: u32,
    pub account: u64,
    pub ttl_secs: u32,
    pub peers: [DynamicPeer; 2],
    pub quota: Option<AccountQuota>,
}

impl DynamicGrant {
    #[inline]
    pub const fn circuit(&self) -> Circuit {
        Circuit {
            id: self.id,
            generation: self.generation,
        }
    }
}

/// Live telemetry counters for one dynamic worker shard (or aggregated node view).
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct DynamicStats {
    pub active_circuits: u64,
    pub active_accounts: u64,
    pub grants_installed: u64,
    pub circuits_revoked: u64,
    pub circuits_expired: u64,
    pub forwarded: u64,
    pub bytes: u64,
    pub control_handled: u64,
    #[serde(default)]
    pub stun_requests: u64,
    pub bindings_completed: u64,
    pub rebindings: u64,
    pub unpaired: u64,
    pub malformed: u64,
    pub denied: u64,
    pub replayed: u64,
    pub limited: u64,
    pub send_errors: u64,
    pub dispatch_p99_us: Option<u64>,
    pub receive_pool_bytes: usize,
    pub socket_receive_bytes: Option<usize>,
    pub socket_send_bytes: Option<usize>,
}

#[derive(Debug)]
struct DynamicRoute {
    id: u64,
    generation: u32,
    account_slot: u16,
    both_sides_ever_bound: bool,
    expires_ns: u64,
    sources: [CompactAddr; 2],
    replays: [Window; 2],
    control_replays: [Window; 2],
    keys: [Key; 2],
}

#[derive(Debug)]
struct AccountSlot {
    active_circuits: u16,
    rate_bytes: u64,
    rate_packets: u64,
    max_bytes: u64,
    max_packets: u64,
    budget: Budget,
}

/// Open-addressed flat table with a randomized per-table hash and
/// tombstone-free backward-shift deletion.
#[derive(Debug)]
struct IdTable {
    keys: Vec<u64>,
    slots: Vec<u16>,
    mask: usize,
    hash_state: RandomState,
}

impl IdTable {
    fn new(min_entries: usize) -> Self {
        let cap = (min_entries.max(8) * 2).next_power_of_two();
        Self {
            keys: vec![0; cap],
            slots: vec![EMPTY_SLOT; cap],
            mask: cap - 1,
            hash_state: RandomState::new(),
        }
    }

    // Keep linear probing here: backward-shift deletion needs contiguous chains.
    #[inline]
    fn bucket(&self, id: u64) -> usize {
        self.hash_state.hash_one(id) as usize & self.mask
    }

    #[inline]
    fn get(&self, id: u64) -> Option<u16> {
        let mut idx = self.bucket(id);
        loop {
            let slot = self.slots[idx];
            if slot == EMPTY_SLOT {
                return None;
            }
            if self.keys[idx] == id {
                return Some(slot);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn insert(&mut self, id: u64, slot: u16) -> Result<(), &'static str> {
        let mut idx = self.bucket(id);
        loop {
            let cur = self.slots[idx];
            if cur == EMPTY_SLOT {
                self.keys[idx] = id;
                self.slots[idx] = slot;
                return Ok(());
            }
            if self.keys[idx] == id {
                return Err("duplicate circuit id");
            }
            idx = (idx + 1) & self.mask;
        }
    }

    /// Removes `id` and shifts any displaced probe-chain followers backward
    /// so no tombstones accumulate over long uptimes.
    fn remove(&mut self, id: u64) -> Option<u16> {
        let mut idx = self.bucket(id);
        loop {
            let slot = self.slots[idx];
            if slot == EMPTY_SLOT {
                return None;
            }
            if self.keys[idx] == id {
                let mut hole = idx;
                let mut next = (hole + 1) & self.mask;
                while self.slots[next] != EMPTY_SLOT {
                    let home = self.bucket(self.keys[next]);
                    // Move `next` into `hole` iff `hole` lies cyclically in `[home, next)`.
                    let dist_next = next.wrapping_sub(home) & self.mask;
                    let dist_hole = hole.wrapping_sub(home) & self.mask;
                    if dist_hole < dist_next {
                        self.keys[hole] = self.keys[next];
                        self.slots[hole] = self.slots[next];
                        hole = next;
                    }
                    next = (next + 1) & self.mask;
                }
                self.keys[hole] = 0;
                self.slots[hole] = EMPTY_SLOT;
                return Some(slot);
            }
            idx = (idx + 1) & self.mask;
        }
    }
}

/// Single-core, lock-free dynamic routing, return-routability, and quota engine.
#[derive(Debug)]
pub struct DynamicRouter {
    config: DynamicConfig,
    started: Instant,
    table: IdTable,
    routes: Vec<Option<DynamicRoute>>,
    free_slots: Vec<u16>,
    accounts: Vec<AccountSlot>,
    account_index: HashMap<u64, u16>,
    cookie_keys: [Key; 2],
    cookie_rotated_ns: u64,
    gc_cursor: usize,
    stun_last_ns: u64,
    stun_tokens_ns: u64,
    pub(crate) stats: DynamicStats,
}

impl DynamicRouter {
    pub fn new(config: DynamicConfig, now: Instant) -> Result<Self, &'static str> {
        if !(1..=MAX_DYNAMIC_CIRCUITS).contains(&config.max_circuits)
            || !(1..=MAX_DYNAMIC_CIRCUITS).contains(&config.max_accounts)
            || config.max_circuits_per_account == 0
            || config.default_packets_per_second == 0
            || config.default_bytes_per_second < MTU as u32
            || config.default_allowance_bytes == 0
        {
            return Err("invalid dynamic relay configuration");
        }
        let table = IdTable::new(config.max_circuits);
        let mut routes = Vec::with_capacity(config.max_circuits);
        routes.resize_with(config.max_circuits, || None);
        let free_slots: Vec<u16> = (0..config.max_circuits as u16).rev().collect();
        let k0 = random_key()?;
        let k1 = random_key()?;
        Ok(Self {
            config,
            started: now,
            table,
            routes,
            free_slots,
            accounts: Vec::with_capacity(config.max_accounts.min(1024)),
            account_index: HashMap::with_capacity(config.max_accounts.min(1024)),
            cookie_keys: [k0, k1],
            cookie_rotated_ns: 0,
            gc_cursor: 0,
            stun_last_ns: 0,
            stun_tokens_ns: STUN_BURST * SECOND,
            stats: DynamicStats::default(),
        })
    }

    #[inline]
    pub fn now_ns(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }

    #[inline]
    pub fn stats(&self) -> &DynamicStats {
        &self.stats
    }

    /// Installs or replaces a circuit grant. Returns an error if validation or capacity fails.
    pub fn install_grant(&mut self, grant: &DynamicGrant, now_ns: u64) -> Result<(), &'static str> {
        if grant.generation == 0
            || !(1..=86_400).contains(&grant.ttl_secs)
            || grant.peers[0].fingerprint == grant.peers[1].fingerprint
            || grant.peers[0].secret == [0; 32]
            || grant.peers[1].secret == [0; 32]
            || grant.peers[0].secret == grant.peers[1].secret
        {
            return Err("invalid circuit grant parameters");
        }

        let sources = [
            match grant.peers[0].prebound {
                Some(addr) => {
                    CompactAddr::from_socket_addr(addr).ok_or("invalid prebound address")?
                }
                None => CompactAddr::UNBOUND,
            },
            match grant.peers[1].prebound {
                Some(addr) => {
                    CompactAddr::from_socket_addr(addr).ok_or("invalid prebound address")?
                }
                None => CompactAddr::UNBOUND,
            },
        ];
        if sources[0].is_bound() && sources[0] == sources[1] {
            return Err("conflicting prebound peer addresses");
        }

        // If the same circuit id already exists, reject downgrades and replace atomically.
        if let Some(existing_slot) = self.table.get(grant.id) {
            if let Some(existing) = &self.routes[usize::from(existing_slot)]
                && (existing.account_slot
                    != self
                        .account_index
                        .get(&grant.account)
                        .copied()
                        .unwrap_or(u16::MAX)
                    || grant.generation <= existing.generation)
            {
                return Err("conflicting or stale circuit generation");
            }
            self.revoke_circuit(grant.id);
        }

        let account_slot = self.ensure_account(grant.account, grant.quota, now_ns)?;
        if self.accounts[usize::from(account_slot)].active_circuits
            >= self.config.max_circuits_per_account
        {
            return Err("account active circuit limit reached");
        }
        let Some(slot) = self.free_slots.pop() else {
            return Err("worker circuit table full");
        };

        let expires_ns = now_ns.saturating_add(u64::from(grant.ttl_secs).saturating_mul(SECOND));
        let route = DynamicRoute {
            id: grant.id,
            generation: grant.generation,
            account_slot,
            both_sides_ever_bound: sources[0].is_bound() && sources[1].is_bound(),
            expires_ns,
            sources,
            replays: [Window::default(), Window::default()],
            control_replays: [Window::default(), Window::default()],
            keys: [
                Key::new(&grant.peers[0].secret),
                Key::new(&grant.peers[1].secret),
            ],
        };

        if let Err(err) = self.table.insert(grant.id, slot) {
            self.free_slots.push(slot);
            return Err(err);
        }
        self.routes[usize::from(slot)] = Some(route);
        self.accounts[usize::from(account_slot)].active_circuits += 1;
        self.stats.active_circuits += 1;
        self.stats.grants_installed += 1;
        Ok(())
    }

    fn ensure_account(
        &mut self,
        account_id: u64,
        quota: Option<AccountQuota>,
        now_ns: u64,
    ) -> Result<u16, &'static str> {
        if let Some(&slot) = self.account_index.get(&account_id) {
            if let Some(q) = quota {
                let acc = &mut self.accounts[usize::from(slot)];
                if q.packets_per_second > 0 && q.bytes_per_second >= MTU as u32 {
                    acc.rate_bytes = u64::from(q.bytes_per_second);
                    acc.rate_packets = u64::from(q.packets_per_second);
                    acc.max_bytes = acc.rate_bytes * SECOND;
                    acc.max_packets = acc.rate_packets * SECOND;
                    acc.budget.bytes = acc.budget.bytes.min(acc.max_bytes);
                    acc.budget.packets = acc.budget.packets.min(acc.max_packets);
                }
            }
            return Ok(slot);
        }
        if self.accounts.len() >= self.config.max_accounts {
            return Err("worker account capacity reached");
        }
        let (pps, bps, allowance) = match quota {
            Some(q)
                if q.packets_per_second > 0
                    && q.bytes_per_second >= MTU as u32
                    && q.allowance_bytes > 0 =>
            {
                (q.packets_per_second, q.bytes_per_second, q.allowance_bytes)
            }
            Some(_) => return Err("invalid account quota override"),
            None => (
                self.config.default_packets_per_second,
                self.config.default_bytes_per_second,
                self.config.default_allowance_bytes,
            ),
        };
        let rate_bytes = u64::from(bps);
        let rate_packets = u64::from(pps);
        let max_bytes = rate_bytes * SECOND;
        let max_packets = rate_packets * SECOND;
        let slot = self.accounts.len() as u16;
        self.accounts.push(AccountSlot {
            active_circuits: 0,
            rate_bytes,
            rate_packets,
            max_bytes,
            max_packets,
            budget: Budget {
                last_ns: now_ns,
                bytes: max_bytes,
                packets: max_packets,
                remaining: allowance,
            },
        });
        self.account_index.insert(account_id, slot);
        self.stats.active_accounts = self.accounts.len() as u64;
        Ok(slot)
    }

    /// Immediately revokes one circuit by `circuit_id`. Returns `true` if it existed.
    pub fn revoke_circuit(&mut self, circuit_id: u64) -> bool {
        let Some(slot) = self.table.remove(circuit_id) else {
            return false;
        };
        if let Some(route) = self.routes[usize::from(slot)].take() {
            let acc = &mut self.accounts[usize::from(route.account_slot)];
            acc.active_circuits = acc.active_circuits.saturating_sub(1);
            self.stats.active_circuits = self.stats.active_circuits.saturating_sub(1);
            self.stats.circuits_revoked += 1;
        }
        self.free_slots.push(slot);
        true
    }

    /// Immediately revokes every active circuit belonging to `account_id`.
    pub fn revoke_account(&mut self, account_id: u64) -> u64 {
        let Some(&target_slot) = self.account_index.get(&account_id) else {
            return 0;
        };
        let mut removed = 0_u64;
        for slot_idx in 0..self.routes.len() {
            let matches = self.routes[slot_idx]
                .as_ref()
                .is_some_and(|r| r.account_slot == target_slot);
            if matches && let Some(route) = self.routes[slot_idx].take() {
                let _ = self.table.remove(route.id);
                self.free_slots.push(slot_idx as u16);
                removed += 1;
            }
        }
        if removed > 0 {
            let acc = &mut self.accounts[usize::from(target_slot)];
            acc.active_circuits = acc.active_circuits.saturating_sub(removed as u16);
            self.stats.active_circuits = self.stats.active_circuits.saturating_sub(removed);
            self.stats.circuits_revoked += removed;
        }
        removed
    }

    /// Returns `true` only when `circuit_id` is still active and has NEVER been bound or used
    /// by `side` (and never completed a two-sided session), making it safe for a fresh
    /// `RelaySocket` (`seq = 0`) from `side` to coalesce onto it without hitting stale replay
    /// windows.
    pub fn is_circuit_reusable(&self, now_ns: u64, circuit_id: u64, side: usize) -> bool {
        if side > 1 {
            return false;
        }
        let Some(slot) = self.table.get(circuit_id) else {
            return false;
        };
        let Some(route) = self.routes[usize::from(slot)].as_ref() else {
            return false;
        };
        now_ns < route.expires_ns
            && !route.both_sides_ever_bound
            && !route.sources[side].is_bound()
            && route.control_replays[side].is_empty()
            && route.replays[side].is_empty()
    }

    /// Extends the expiration deadline of an active circuit in place (zero disruption to ongoing
    /// QUIC sessions or replay windows), returning the effective remaining lifetime in seconds.
    pub fn renew_circuit(&mut self, now_ns: u64, circuit_id: u64, ttl_secs: u32) -> Option<u32> {
        if ttl_secs == 0 {
            return None;
        }
        let slot = self.table.get(circuit_id)?;
        let route = self.routes[usize::from(slot)].as_mut()?;
        if now_ns >= route.expires_ns {
            return None;
        }
        let next_expires = now_ns.saturating_add(u64::from(ttl_secs).saturating_mul(SECOND));
        route.expires_ns = route.expires_ns.max(next_expires);
        let remaining_ns = route.expires_ns.saturating_sub(now_ns);
        let remaining_secs = u32::try_from(remaining_ns.div_ceil(SECOND))
            .unwrap_or(u32::MAX)
            .max(1);
        Some(remaining_secs)
    }

    /// Incremental bounded expiration sweep (zero stop-the-world pauses).
    pub fn expire_stale(&mut self, now_ns: u64, max_scan: usize) -> u64 {
        let total = self.routes.len();
        if total == 0 || self.stats.active_circuits == 0 {
            return 0;
        }
        let scan = max_scan.min(total);
        let mut expired = 0_u64;
        for _ in 0..scan {
            let idx = self.gc_cursor;
            self.gc_cursor = if idx + 1 == total { 0 } else { idx + 1 };
            let is_expired = self.routes[idx]
                .as_ref()
                .is_some_and(|r| now_ns >= r.expires_ns);
            if is_expired && let Some(route) = self.routes[idx].take() {
                let _ = self.table.remove(route.id);
                let acc = &mut self.accounts[usize::from(route.account_slot)];
                acc.active_circuits = acc.active_circuits.saturating_sub(1);
                self.free_slots.push(idx as u16);
                self.stats.active_circuits = self.stats.active_circuits.saturating_sub(1);
                self.stats.circuits_expired += 1;
                expired += 1;
            }
        }
        expired
    }

    /// Periodically rotates the stateless challenge cookie key without allocating.
    pub fn maybe_rotate_cookie_key(&mut self, now_ns: u64) {
        if now_ns.saturating_sub(self.cookie_rotated_ns) >= COOKIE_ROTATE_INTERVAL_NS
            && let Ok(fresh) = random_key()
        {
            self.cookie_keys.swap(0, 1);
            self.cookie_keys[0] = fresh;
            self.cookie_rotated_ns = now_ns;
        }
    }

    /// Handles an incoming 20-byte RFC 5389 STUN Binding Request with zero heap allocation and
    /// bounded per-worker rate limiting so clients can discover their reflexive NAT endpoint
    /// directly on the relay's existing UDP port without opening any additional firewall ports.
    #[inline]
    pub fn handle_stun(
        &mut self,
        now_ns: u64,
        source: SocketAddr,
        packet: &[u8],
        out: &mut [u8; STUN_MAX_RESPONSE_LEN],
    ) -> Option<usize> {
        let tx_id = parse_stun_binding_request(packet)?;
        if CompactAddr::from_socket_addr(source).is_none() {
            self.stats.malformed += 1;
            return None;
        }
        let elapsed = now_ns.saturating_sub(self.stun_last_ns);
        self.stun_last_ns = now_ns;
        let max_tokens = STUN_BURST.saturating_mul(SECOND);
        self.stun_tokens_ns = self
            .stun_tokens_ns
            .saturating_add(elapsed.saturating_mul(STUN_RATE_PER_SEC))
            .min(max_tokens);
        if self.stun_tokens_ns < SECOND {
            self.stats.limited += 1;
            return None;
        }
        self.stun_tokens_ns -= SECOND;
        self.stats.stun_requests += 1;
        Some(encode_stun_binding_response_into(tx_id, source, out))
    }

    /// Handles an incoming 60-byte `UBRC` control packet (return-routability bind / keepalive).
    ///
    /// Zero heap allocations. Never sends a response to unauthenticated or unknown packets
    /// (strictly zero reflection / zero amplification).
    #[allow(clippy::too_many_lines)]
    pub fn handle_control(
        &mut self,
        now_ns: u64,
        source: SocketAddr,
        bytes: &[u8],
        reply_buf: &mut [u8; CONTROL_PACKET],
    ) -> Option<usize> {
        let Some(pkt) = ControlPacket::parse(bytes) else {
            self.stats.malformed += 1;
            return None;
        };
        let Some(src_compact) = CompactAddr::from_socket_addr(source) else {
            self.stats.denied += 1;
            return None;
        };
        let circuit = pkt.circuit();
        let side = usize::from(pkt.side());
        let Some(slot) = self.table.get(circuit.id) else {
            self.stats.denied += 1;
            return None;
        };
        let Some(route) = self.routes[usize::from(slot)].as_mut() else {
            self.stats.denied += 1;
            return None;
        };
        if now_ns >= route.expires_ns || route.generation != circuit.generation {
            self.stats.denied += 1;
            return None;
        }
        let Some(frame) = pkt.verify_with_key(circuit, side as u8, &route.keys[side]) else {
            self.stats.denied += 1;
            return None;
        };
        if !route.control_replays[side].accept(frame.seq) {
            self.stats.replayed += 1;
            return None;
        }
        // Rate-limit control traffic under the same account budget (without burning
        // data allowance bytes — only packet/byte rate tokens prevent CPU floods).
        let acc = &mut self.accounts[usize::from(route.account_slot)];
        let saved_remaining = acc.budget.remaining;
        let ok = acc.budget.consume_ns(
            now_ns,
            CONTROL_PACKET as u64,
            acc.rate_bytes,
            acc.rate_packets,
            acc.max_bytes,
            acc.max_packets,
        );
        acc.budget.remaining = saved_remaining;
        if !ok {
            self.stats.limited += 1;
            return None;
        }

        let bucket = (now_ns / SECOND) / DEFAULT_CHALLENGE_BUCKET_SECS;
        let peer_bound_flag = if route.sources[1 - side].is_bound() {
            CONTROL_FLAG_PEER_BOUND
        } else {
            0
        };

        match frame.op {
            ControlOp::BindRequest => {
                let token = compute_cookie(&self.cookie_keys[0], circuit, side as u8, src_compact, bucket);
                let resp = ControlFrame {
                    op: ControlOp::BindChallenge,
                    side: side as u8,
                    flags: peer_bound_flag,
                    circuit,
                    seq: frame.seq,
                    token,
                };
                self.stats.control_handled += 1;
                resp.encode_with_key(&route.keys[side], reply_buf).map(<[u8]>::len)
            }
            ControlOp::BindConfirm => {
                let valid_cookie = verify_cookie(
                    &self.cookie_keys,
                    circuit,
                    side as u8,
                    src_compact,
                    bucket,
                    &frame.token,
                );
                if !valid_cookie {
                    self.stats.denied += 1;
                    return None;
                }
                let prev = route.sources[side];
                if prev.is_bound() && prev != src_compact {
                    self.stats.rebindings += 1;
                } else if !prev.is_bound() {
                    self.stats.bindings_completed += 1;
                }
                route.sources[side] = src_compact;
                if route.sources[0].is_bound() && route.sources[1].is_bound() {
                    route.both_sides_ever_bound = true;
                }
                let resp = ControlFrame {
                    op: ControlOp::BindAck,
                    side: side as u8,
                    flags: peer_bound_flag,
                    circuit,
                    seq: frame.seq,
                    token: [0; TAG],
                };
                self.stats.control_handled += 1;
                resp.encode_with_key(&route.keys[side], reply_buf).map(<[u8]>::len)
            }
            ControlOp::Keepalive => {
                if !route.sources[side].matches(source) {
                    self.stats.denied += 1;
                    return None;
                }
                let resp = ControlFrame {
                    op: ControlOp::BindAck,
                    side: side as u8,
                    flags: peer_bound_flag,
                    circuit,
                    seq: frame.seq,
                    token: [0; TAG],
                };
                self.stats.control_handled += 1;
                resp.encode_with_key(&route.keys[side], reply_buf).map(<[u8]>::len)
            }
            // Clients never send relay-originated opcodes (`BindChallenge` / `BindAck`).
            ControlOp::BindChallenge | ControlOp::BindAck => {
                self.stats.denied += 1;
                None
            }
        }
    }

    /// Hot-path data verification, anti-replay, and account rate/allowance deduction.
    /// Strictly zero heap allocations.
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
        let circuit = packet.circuit();
        let Some(slot) = self.table.get(circuit.id) else {
            self.stats.denied += 1;
            return None;
        };
        let Some(route) = self.routes[usize::from(slot)].as_mut() else {
            self.stats.denied += 1;
            return None;
        };
        if now_ns >= route.expires_ns || route.generation != circuit.generation {
            self.stats.denied += 1;
            return None;
        }
        let side = if route.sources[0].matches(source) {
            0
        } else if route.sources[1].matches(source) {
            1
        } else {
            self.stats.denied += 1;
            return None;
        };
        let Some((seq, body)) = packet.verify_with_key(circuit, &route.keys[side]) else {
            self.stats.denied += 1;
            return None;
        };
        if !route.replays[side].accept(seq) {
            self.stats.replayed += 1;
            return None;
        }
        let Some(dest) = route.sources[1 - side].to_socket_addr() else {
            self.stats.unpaired += 1;
            return None;
        };
        let account_slot = usize::from(route.account_slot);
        let acc = &mut self.accounts[account_slot];
        let len = body.len() as u64;
        if !acc.budget.consume_ns(
            now_ns,
            len,
            acc.rate_bytes,
            acc.rate_packets,
            acc.max_bytes,
            acc.max_packets,
        ) {
            self.stats.limited += 1;
            return None;
        }
        Some(Forwarded {
            dest,
            payload: body,
            budget_idx: account_slot,
        })
    }

    #[inline]
    pub fn record_send_ok(&mut self, payload_len: usize) {
        self.stats.forwarded += 1;
        self.stats.bytes += payload_len as u64;
    }

    #[inline]
    pub fn record_send_err(&mut self, budget_idx: usize, payload_len: usize) {
        self.accounts[budget_idx].budget.remaining += payload_len as u64;
        self.stats.send_errors += 1;
    }

    #[inline]
    pub fn record_send_result(&mut self, budget_idx: usize, payload_len: usize, ok: bool) {
        if ok {
            self.record_send_ok(payload_len);
        } else {
            self.record_send_err(budget_idx, payload_len);
        }
    }

    /// Returns whether the circuit exists and both peer directions have completed address binding.
    pub fn is_circuit_ready(&self, circuit_id: u64) -> bool {
        let Some(slot) = self.table.get(circuit_id) else {
            return false;
        };
        self.routes[usize::from(slot)]
            .as_ref()
            .is_some_and(|r| r.sources[0].is_bound() && r.sources[1].is_bound())
    }
}

#[inline]
fn compute_cookie(
    key: &Key,
    circuit: Circuit,
    side: u8,
    src: CompactAddr,
    bucket: u64,
) -> [u8; TAG] {
    key.sign_tag_parts(&[
        COOKIE_DOMAIN,
        &circuit.id.to_be_bytes(),
        &circuit.generation.to_be_bytes(),
        &[side, src.family],
        &src.ip,
        &src.port.to_be_bytes(),
        &bucket.to_be_bytes(),
    ])
}

#[inline]
fn verify_cookie(
    keys: &[Key; 2],
    circuit: Circuit,
    side: u8,
    src: CompactAddr,
    bucket: u64,
    provided: &[u8; TAG],
) -> bool {
    let prev_bucket = bucket.saturating_sub(1);
    for key in keys {
        let cur = compute_cookie(key, circuit, side, src, bucket);
        if ct_eq_16(&cur, provided) {
            return true;
        }
        if prev_bucket != bucket {
            let prev = compute_cookie(key, circuit, side, src, prev_bucket);
            if ct_eq_16(&prev, provided) {
                return true;
            }
        }
    }
    false
}

fn random_key() -> Result<Key, &'static str> {
    let mut secret = [0u8; 32];
    SystemRandom::new()
        .fill(&mut secret)
        .map_err(|_| "system entropy unavailable")?;
    Ok(Key::new(&secret))
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_relay_proto::{MAX_PACKET, Ticket};

    fn make_grant(id: u64, account: u64, ttl_secs: u32) -> DynamicGrant {
        DynamicGrant {
            id,
            generation: 1,
            account,
            ttl_secs,
            peers: [
                DynamicPeer {
                    fingerprint: [id as u8; 32],
                    secret: [(id as u8).wrapping_add(11); 32],
                    prebound: None,
                },
                DynamicPeer {
                    fingerprint: [(id as u8).wrapping_add(100); 32],
                    secret: [(id as u8).wrapping_add(77); 32],
                    prebound: None,
                },
            ],
            quota: None,
        }
    }

    fn bind_side(
        router: &mut DynamicRouter,
        now_ns: u64,
        src: SocketAddr,
        ticket: &Ticket,
        side: u8,
        seq_base: u64,
    ) -> ControlFrame {
        let mut req_buf = [0u8; CONTROL_PACKET];
        let mut chal_buf = [0u8; CONTROL_PACKET];
        let mut conf_buf = [0u8; CONTROL_PACKET];
        let mut ack_buf = [0u8; CONTROL_PACKET];

        let req = ControlFrame {
            op: ControlOp::BindRequest,
            side,
            flags: 0,
            circuit: ticket.circuit(),
            seq: seq_base,
            token: [0x5A; TAG],
        }
        .encode(ticket, &mut req_buf)
        .unwrap();
        let n = router
            .handle_control(now_ns, src, req, &mut chal_buf)
            .expect("challenge");
        assert_eq!(n, CONTROL_PACKET);
        let chal = ControlPacket::parse(&chal_buf)
            .unwrap()
            .verify(ticket, side)
            .unwrap();
        assert_eq!(chal.op, ControlOp::BindChallenge);

        let conf = ControlFrame {
            op: ControlOp::BindConfirm,
            side,
            flags: 0,
            circuit: ticket.circuit(),
            seq: seq_base + 1,
            token: chal.token,
        }
        .encode(ticket, &mut conf_buf)
        .unwrap();
        let n = router
            .handle_control(now_ns, src, conf, &mut ack_buf)
            .expect("ack");
        assert_eq!(n, CONTROL_PACKET);
        let ack = ControlPacket::parse(&ack_buf)
            .unwrap()
            .verify(ticket, side)
            .unwrap();
        assert_eq!(ack.op, ControlOp::BindAck);
        ack
    }

    #[test]
    fn return_routability_blocks_spoofing_and_supports_ipv6_and_nat_rebind() {
        let now = Instant::now();
        let mut router = DynamicRouter::new(DynamicConfig::default(), now).unwrap();
        let grant = make_grant(42, 7, 60);
        let ticket_a = Ticket::new(grant.circuit(), &grant.peers[0].secret);
        let ticket_b = Ticket::new(grant.circuit(), &grant.peers[1].secret);
        router.install_grant(&grant, 0).unwrap();

        let addr_a: SocketAddr = "203.0.113.10:50000".parse().unwrap();
        let addr_a_roam: SocketAddr = "198.51.100.77:61000".parse().unwrap();
        let addr_b_v6: SocketAddr = "[2001:db8::99]:51000".parse().unwrap();

        // Data before binding is denied (zero forwarding to arbitrary addresses).
        let mut wire = [0u8; MAX_PACKET];
        let p0 = ticket_a.encode(1, b"early", &mut wire).unwrap();
        assert!(router.prepare_forward_ns(0, addr_a, p0).is_none());
        assert_eq!(router.stats().denied, 1);

        // Bind side A -> peer not bound yet.
        let ack_a = bind_side(&mut router, 0, addr_a, &ticket_a, 0, 1);
        assert!(!ack_a.peer_bound());
        assert!(!router.is_circuit_ready(42));

        // Data from A while B is still unbound counts as unpaired (not forwarded).
        let p1 = ticket_a.encode(2, b"unpaired", &mut wire).unwrap();
        assert!(router.prepare_forward_ns(0, addr_a, p1).is_none());
        assert_eq!(router.stats().unpaired, 1);

        // Spoofed Confirm using A's challenge token from a different IP must fail!
        let mut req_buf = [0u8; CONTROL_PACKET];
        let mut chal_buf = [0u8; CONTROL_PACKET];
        let mut conf_buf = [0u8; CONTROL_PACKET];
        let mut ack_buf = [0u8; CONTROL_PACKET];
        let req = ControlFrame {
            op: ControlOp::BindRequest,
            side: 1,
            flags: 0,
            circuit: ticket_b.circuit(),
            seq: 10,
            token: [0; TAG],
        }
        .encode(&ticket_b, &mut req_buf)
        .unwrap();
        router
            .handle_control(0, addr_b_v6, req, &mut chal_buf)
            .unwrap();
        let chal = ControlPacket::parse(&chal_buf)
            .unwrap()
            .verify(&ticket_b, 1)
            .unwrap();
        let forged_conf = ControlFrame {
            op: ControlOp::BindConfirm,
            side: 1,
            flags: 0,
            circuit: ticket_b.circuit(),
            seq: 11,
            token: chal.token,
        }
        .encode(&ticket_b, &mut conf_buf)
        .unwrap();
        let spoof_src: SocketAddr = "[2001:db8::bad]:51000".parse().unwrap();
        assert!(
            router
                .handle_control(0, spoof_src, forged_conf, &mut ack_buf)
                .is_none()
        );

        // Legitimate bind for B (IPv6!) succeeds and reports peer_bound = true.
        let ack_b = bind_side(&mut router, 0, addr_b_v6, &ticket_b, 1, 20);
        assert!(ack_b.peer_bound());
        assert!(router.is_circuit_ready(42));

        // Now A (IPv4) <-> B (IPv6) forwards cleanly.
        let p2 = ticket_a.encode(3, b"hello-v6", &mut wire).unwrap();
        let fwd = router.prepare_forward_ns(1_000, addr_a, p2).unwrap();
        assert_eq!(fwd.dest, addr_b_v6);
        assert_eq!(fwd.payload, b"hello-v6");
        router.record_send_ok(fwd.payload.len());

        // NAT roaming: A moves to `addr_a_roam` and rebinds cleanly.
        let ack_roam = bind_side(&mut router, 2_000, addr_a_roam, &ticket_a, 0, 50);
        assert!(ack_roam.peer_bound());
        assert_eq!(router.stats().rebindings, 1);
        // Old address is immediately rejected; new address forwards.
        let p3 = ticket_a.encode(4, b"old-ip", &mut wire).unwrap();
        assert!(router.prepare_forward_ns(3_000, addr_a, p3).is_none());
        let p4 = ticket_a.encode(5, b"new-ip", &mut wire).unwrap();
        let fwd = router.prepare_forward_ns(3_000, addr_a_roam, p4).unwrap();
        assert_eq!(fwd.dest, addr_b_v6);
        assert_eq!(fwd.payload, b"new-ip");
    }

    #[test]
    fn sparse_ids_survive_backward_shift_removals() {
        let mut table = IdTable::new(1024);
        let id = |i: u16| (u64::from(i) << 45) | 1;
        let mut buckets = vec![false; table.slots.len()];
        for i in 0..1024 {
            buckets[table.bucket(id(i))] = true;
            table.insert(id(i), i).unwrap();
        }
        assert!(buckets.into_iter().filter(|&used| used).count() >= 500);
        for i in (0..1024).step_by(2) {
            assert_eq!(table.remove(id(i)), Some(i));
        }
        for i in 0..1024 {
            assert_eq!(table.get(id(i)), (i % 2 == 1).then_some(i));
        }
    }

    #[test]
    fn backward_shift_revocation_and_incremental_expiry_preserve_lookup_integrity() {
        let now = Instant::now();
        let mut router = DynamicRouter::new(
            DynamicConfig {
                max_circuits: 32,
                max_accounts: 32,
                max_circuits_per_account: 32,
                ..DynamicConfig::default()
            },
            now,
        )
        .unwrap();

        // Install 24 circuits, revoke half, expire the rest, re-install new ones — zero leaks.
        for id in 1..=24_u64 {
            let mut g = make_grant(id, (id % 3) + 1, if id <= 12 { 5 } else { 30 });
            g.peers[0].prebound = Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 20000 + id as u16)));
            g.peers[1].prebound = Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 30000 + id as u16)));
            router.install_grant(&g, 0).unwrap();
        }
        assert_eq!(router.stats().active_circuits, 24);
        assert_eq!(router.revoke_account(1), 8);
        assert_eq!(router.stats().active_circuits, 16);

        // Expire remaining ttl=5s circuits at t=6s.
        let expired = router.expire_stale(6 * SECOND, 64);
        assert_eq!(expired, 8);
        assert_eq!(router.stats().active_circuits, 8);

        // Remaining 8 circuits (ttl=30s, accounts 2 & 3) still look up cleanly!
        for id in 13..=24_u64 {
            if (id % 3) + 1 == 1 {
                assert!(!router.is_circuit_ready(id));
            } else {
                assert!(router.is_circuit_ready(id));
            }
        }
    }

    #[test]
    fn circuit_reusability_blocks_spent_replay_windows_and_renew_extends_ttl() {
        let now = Instant::now();
        let mut router = DynamicRouter::new(DynamicConfig::default(), now).unwrap();
        let g = make_grant(77, 1, 10);
        let ticket_a = Ticket::new(g.circuit(), &g.peers[0].secret);
        let ticket_b = Ticket::new(g.circuit(), &g.peers[1].secret);
        router.install_grant(&g, 0).unwrap();

        // Fresh circuit is reusable for both unbound sides.
        assert!(router.is_circuit_reusable(SECOND, 77, 0));
        assert!(router.is_circuit_reusable(SECOND, 77, 1));

        // Once side 0 binds, side 0 is no longer reusable, while unbound side 1 can still coalesce.
        let addr_a = SocketAddr::from((Ipv4Addr::LOCALHOST, 41_001));
        let addr_b = SocketAddr::from((Ipv4Addr::LOCALHOST, 41_002));
        let _ = bind_side(&mut router, SECOND, addr_a, &ticket_a, 0, 1);
        assert!(!router.is_circuit_reusable(SECOND, 77, 0));
        assert!(router.is_circuit_reusable(SECOND, 77, 1));

        // Once side 1 also binds (completing a 2-sided session), neither side may reuse it.
        let _ = bind_side(&mut router, 2 * SECOND, addr_b, &ticket_b, 1, 1);
        assert!(!router.is_circuit_reusable(2 * SECOND, 77, 0));
        assert!(!router.is_circuit_reusable(2 * SECOND, 77, 1));

        // In-place TTL renewal keeps the live circuit alive well past its original 10s deadline.
        assert_eq!(router.renew_circuit(8 * SECOND, 77, 60), Some(60));
        // Requesting a shorter TTL than the remaining deadline preserves the longer expiry and
        // reports the true effective remaining lifetime instead of the smaller request.
        assert_eq!(router.renew_circuit(10 * SECOND, 77, 15), Some(58));
        let full_scan = router.routes.len();
        assert_eq!(router.expire_stale(12 * SECOND, full_scan), 0);
        assert!(router.is_circuit_ready(77));
        assert_eq!(router.renew_circuit(70 * SECOND, 77, 60), None);
        assert_eq!(router.expire_stale(70 * SECOND, full_scan), 1);
        assert!(!router.is_circuit_ready(77));
    }
}
