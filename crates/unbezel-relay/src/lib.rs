//! One bounded relay worker. Only the trusted bootstrap can install routes.
//! Packets never create state, extend a lease, or nominate a destination.
#![forbid(unsafe_code)]

mod worker;
pub use worker::Worker;

use std::{
    collections::{HashMap, HashSet},
    fmt,
    net::SocketAddr,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use unbezel_relay_proto::{Circuit, MTU, Packet, Ticket};

pub const MAX_GRANTS: usize = 4096;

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

#[derive(Debug, Default)]
struct Window {
    highest: u64,
    seen: u128,
}

impl Window {
    fn accept(&mut self, seq: u64) -> bool {
        if seq > self.highest {
            let gap = seq - self.highest;
            self.seen = if gap >= 128 { 0 } else { self.seen << gap };
            self.highest = seq;
        }
        let age = self.highest - seq;
        if age >= 128 || (self.seen >> age) & 1 != 0 {
            return false;
        }
        self.seen |= 1 << age;
        true
    }
}

#[derive(Debug)]
struct Direction {
    source: SocketAddr,
    ticket: Ticket,
    replay: Window,
}

#[derive(Debug)]
struct Route {
    directions: [Direction; 2],
    budget: usize,
}

/// Fixed-point tokens, one second maximum burst. No per-packet clock division.
#[derive(Debug)]
struct Budget {
    last: Instant,
    bytes: u64,
    packets: u64,
    remaining: u64,
}

const SECOND: u64 = 1_000_000_000;

impl Budget {
    fn consume(&mut self, now: Instant, len: u64, rates: [u64; 2]) -> bool {
        let nanos = now
            .saturating_duration_since(self.last)
            .as_nanos()
            .min(u128::from(SECOND)) as u64;
        self.last = now;
        self.bytes = (self.bytes + nanos * rates[0]).min(SECOND * rates[0]);
        self.packets = (self.packets + nanos * rates[1]).min(SECOND * rates[1]);
        if self.remaining < len || self.packets < SECOND || self.bytes < len * SECOND {
            return false;
        }
        self.packets -= SECOND;
        self.bytes -= len * SECOND;
        self.remaining -= len;
        true
    }
}

#[derive(Debug)]
pub struct Router {
    routes: HashMap<u64, Route>,
    budgets: Vec<Budget>,
    rates: [u64; 2],
    expires: Instant,
    stats: Stats,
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
        let rates = [
            u64::from(config.bytes_per_second),
            u64::from(config.packets_per_second),
        ];
        let mut budgets = Vec::with_capacity(channels);
        let mut owners = HashMap::with_capacity(2 * channels);
        let mut accounts = HashMap::with_capacity(channels);
        let mut addresses = HashSet::with_capacity(2 * channels);
        let mut secrets = HashSet::with_capacity(2 * channels);
        let mut routes = HashMap::with_capacity(channels);
        for grant in config.grants {
            let [a, b] = &grant.peers;
            if a.account != b.account || a.fingerprint == b.fingerprint || grant.generation == 0 {
                return Err("invalid device pair");
            }
            for peer in &grant.peers {
                if peer.addr.ip() != std::net::Ipv4Addr::LOCALHOST
                    || peer.addr.port() == 0
                    || !addresses.insert(peer.addr)
                    || peer.secret == [0; 32]
                    || !secrets.insert(peer.secret)
                    || *owners.entry(peer.fingerprint).or_insert(peer.account) != peer.account
                {
                    return Err("invalid, conflicting or non-loopback binding");
                }
            }
            let budget = *accounts.entry(a.account).or_insert_with(|| {
                budgets.push(Budget {
                    last: now,
                    bytes: rates[0] * SECOND,
                    packets: rates[1] * SECOND,
                    remaining: config.allowance_bytes,
                });
                budgets.len() - 1
            });
            let circuit = grant.circuit();
            let directions = grant.peers.map(|p| Direction {
                source: p.addr,
                ticket: Ticket::new(circuit, &p.secret),
                replay: Window::default(),
            });
            if routes
                .insert(circuit.id, Route { directions, budget })
                .is_some()
            {
                return Err("duplicate channel");
            }
        }
        Ok(Self {
            routes,
            budgets,
            rates,
            expires: now + Duration::from_secs(config.ttl_secs.into()),
            stats: Stats::default(),
        })
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub const fn route_bytes() -> usize {
        size_of::<Route>()
    }

    /// Forward directly from the receive buffer. The destination only receives
    /// the inner datagram and authenticates it with the existing end-to-end protocol.
    pub fn forward(
        &mut self,
        now: Instant,
        source: SocketAddr,
        bytes: &[u8],
        send: impl FnOnce(SocketAddr, &[u8]) -> bool,
    ) {
        let Some(packet) = Packet::parse(bytes) else {
            self.stats.malformed += 1;
            return;
        };
        let Some(route) = self
            .routes
            .get_mut(&packet.circuit().id)
            .filter(|_| now < self.expires)
        else {
            self.stats.denied += 1;
            return;
        };
        let i = usize::from(route.directions[0].source != source);
        let side = &mut route.directions[i];
        if side.source != source {
            self.stats.denied += 1;
            return;
        }
        let Some((seq, body)) = packet.verify(&side.ticket) else {
            self.stats.denied += 1;
            return;
        };
        if !side.replay.accept(seq) {
            self.stats.replayed += 1;
            return;
        }
        let budget = &mut self.budgets[route.budget];
        let len = body.len() as u64;
        if !budget.consume(now, len, self.rates) {
            self.stats.limited += 1;
            return;
        }
        if send(route.directions[1 - i].source, body) {
            self.stats.forwarded += 1;
            self.stats.bytes += len;
        } else {
            budget.remaining += len;
            self.stats.send_errors += 1;
        }
    }
}
