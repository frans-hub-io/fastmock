//! Turns for what a sign-in costs: the token request to the provider. One client holds and waits for only a
//! part of them, so a client with many unfinished sign-ins delays itself and not the others.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use franshub_http::ClientAddr;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Token requests of a replica at a time.
const ALL: usize = 64;
/// Of a client named by a trusted proxy.
const CLIENT: usize = 8;
/// Of a peer of the connection: one client, or a proxy with everybody behind it.
const PEER: usize = 32;
/// Sign-ins of one client that wait, per turn it may hold; more are refused at once.
const QUEUE: usize = 4;
/// How long a sign-in waits for its turn.
const WAIT: Duration = Duration::from_secs(3);

type Key = (IpAddr, bool);

/// Clients in one IPv6 /64 network count as one: a single host usually owns all of it.
fn key(client: ClientAddr) -> Key {
    let ip = match client.ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << 64))),
        v4 => v4,
    };
    (ip, client.forwarded)
}

pub(super) struct ExchangeGate {
    all: Arc<Semaphore>,
    /// Only clients with a sign-in at the gate right now.
    clients: Mutex<HashMap<Key, (Arc<Semaphore>, usize)>>,
    wait: Duration,
}

/// The right to send one token request; ends when dropped.
pub struct ExchangeTurn<'a> {
    _all: OwnedSemaphorePermit,
    _own: OwnedSemaphorePermit,
    _place: Place<'a>,
}

struct Place<'a> {
    gate: &'a ExchangeGate,
    key: Key,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut m = self.gate.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, n)) = m.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.key);
            }
        }
    }
}

impl ExchangeGate {
    pub fn new() -> Self {
        Self {
            all: Arc::new(Semaphore::new(ALL)),
            clients: Mutex::default(),
            wait: WAIT,
        }
    }

    /// Waits for a turn; `None` when none came in time or the client has too many sign-ins waiting.
    pub async fn turn(&self, client: ClientAddr) -> Option<ExchangeTurn<'_>> {
        let key = key(client);
        let own = {
            let mut m = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let size = if key.1 { CLIENT } else { PEER };
            let (own, n) = m
                .entry(key)
                .or_insert_with(|| (Arc::new(Semaphore::new(size)), 0));
            if *n >= size * (1 + QUEUE) {
                return None;
            }
            *n += 1;
            own.clone()
        };
        let place = Place { gate: self, key };
        let permits = tokio::time::timeout(self.wait, async {
            // The own one first: who waits for it is not in the line for the others.
            let own = own.acquire_owned().await.ok()?;
            Some((own, self.all.clone().acquire_owned().await.ok()?))
        });
        let (own, all) = permits.await.ok()??;
        Some(ExchangeTurn {
            _all: all,
            _own: own,
            _place: place,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(ip: &str, forwarded: bool) -> ClientAddr {
        ClientAddr {
            ip: ip.parse().unwrap(),
            forwarded,
            unknown: false,
        }
    }

    fn gate() -> ExchangeGate {
        ExchangeGate {
            wait: Duration::from_millis(50),
            ..ExchangeGate::new()
        }
    }

    #[tokio::test]
    async fn a_busy_client_waits_for_itself_only() {
        let g = gate();
        let busy = client("203.0.113.9", true);
        let mut held = Vec::new();
        for _ in 0..CLIENT {
            held.push(g.turn(busy).await.unwrap());
        }
        assert!(g.turn(busy).await.is_none());
        assert!(g.turn(client("198.51.100.1", true)).await.is_some());
        let (next, ()) = tokio::join!(g.turn(busy), async { drop(held.pop()) });
        assert!(next.is_some(), "a turn that ends goes to the next");
        drop((next, held));
        assert!(g.clients.lock().unwrap().is_empty(), "nothing is kept");
    }

    #[tokio::test]
    async fn the_line_of_a_client_is_bounded() {
        let g = ExchangeGate {
            wait: Duration::from_secs(60),
            ..ExchangeGate::new()
        };
        let busy = client("203.0.113.9", true);
        let mut line: Vec<_> = (0..CLIENT * (1 + QUEUE))
            .map(|_| Box::pin(g.turn(busy)))
            .collect();
        let mut held = Vec::new();
        for t in line.drain(..CLIENT) {
            held.push(t.await.unwrap());
        }
        for t in &mut line {
            assert!(
                tokio::time::timeout(Duration::from_millis(1), t)
                    .await
                    .is_err()
            );
        }
        let refused = tokio::time::timeout(Duration::from_secs(1), g.turn(busy)).await;
        assert!(refused.expect("answers at once").is_none());
        assert!(g.turn(client("198.51.100.1", true)).await.is_some());
    }

    #[tokio::test]
    async fn one_network_is_one_client() {
        let g = gate();
        let mut held = Vec::new();
        for i in 1..=CLIENT {
            let c = client(&format!("2001:db8::{i:x}"), true);
            held.push(g.turn(c).await.unwrap());
        }
        assert!(g.turn(client("2001:db8::ffff", true)).await.is_none());
        assert!(g.turn(client("2001:db8:0:1::1", true)).await.is_some());
        let v4 = [client("::ffff:192.0.2.1", true), client("192.0.2.1", true)];
        assert_eq!(key(v4[0]), key(v4[1]));
        assert_ne!(key(v4[1]), key(client("192.0.2.1", false)));
    }
}
