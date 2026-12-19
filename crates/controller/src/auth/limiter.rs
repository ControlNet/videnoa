use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};

const FAILURE_LIMIT: usize = 5;
const WINDOW: Duration = Duration::minutes(5);
// Bounds limiter memory when many distinct peers fail inside one window.
const MAX_TRACKED_PEERS: usize = 10_000;

type Attempts = VecDeque<DateTime<Utc>>;

/// A peer's failures inside the window, and its password checks running now,
/// which count against the budget until their result is recorded.
#[derive(Default)]
struct Peer {
    failures: Attempts,
    verifying: usize,
}

impl Peer {
    fn unused(&self) -> bool {
        self.failures.is_empty() && self.verifying == 0
    }
}

#[derive(Clone, Default)]
pub struct LoginLimiter {
    peers: Arc<Mutex<HashMap<IpAddr, Peer>>>,
}

/// One password check a peer's budget admitted. Its result must be recorded
/// with [`Self::finish`]; dropped unfinished, it frees its place.
pub struct Verification {
    limiter: LoginLimiter,
    address: IpAddr,
    now: DateTime<Utc>,
    finished: bool,
}

impl LoginLimiter {
    /// Reports whether the peer has exhausted its failure budget inside the window.
    ///
    /// The check is consulted before password verification so a limited peer
    /// never consumes a verification permit; limited attempts are not recorded.
    pub fn is_limited(&self, address: IpAddr, now: DateTime<Utc>) -> bool {
        let mut peers = self.lock();
        let Some(peer) = peers.get_mut(&address) else {
            return false;
        };
        expire(&mut peer.failures, now);
        if peer.unused() {
            peers.remove(&address);
            return false;
        }
        peer.failures.len() >= FAILURE_LIMIT
    }

    /// Admits one password check for the peer when its failures and the checks
    /// it is already running leave room in the budget, so that concurrent
    /// attempts cannot run more wrong passwords than the budget allows.
    pub fn begin(&self, address: IpAddr, now: DateTime<Utc>) -> Option<Verification> {
        let mut peers = self.lock();
        let peer = peers.entry(address).or_default();
        expire(&mut peer.failures, now);
        if peer.failures.len() + peer.verifying >= FAILURE_LIMIT {
            return None;
        }
        peer.verifying += 1;
        Some(Verification {
            limiter: self.clone(),
            address,
            now,
            finished: false,
        })
    }

    pub fn clear(&self, address: IpAddr) {
        let mut peers = self.lock();
        if let Some(peer) = peers.get_mut(&address) {
            peer.failures.clear();
            if peer.unused() {
                peers.remove(&address);
            }
        }
    }

    #[cfg(test)]
    fn tracked_peers(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Peer>> {
        self.peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Verification {
    /// Records the result: a match clears the peer's failures, a mismatch
    /// adds one.
    pub fn finish(mut self, matched: bool) {
        self.finished = true;
        let mut peers = self.limiter.lock();
        if let Some(peer) = peers.get_mut(&self.address) {
            peer.verifying = peer.verifying.saturating_sub(1);
        }
        if matched {
            drop(peers);
            self.limiter.clear(self.address);
            return;
        }
        let address = self.address;
        let now = self.now;
        peers.retain(|peer_address, peer| {
            if *peer_address == address {
                return true;
            }
            expire(&mut peer.failures, now);
            !peer.unused()
        });
        let peer = peers.entry(address).or_default();
        expire(&mut peer.failures, now);
        peer.failures.push_back(now);
        if peers.len() > MAX_TRACKED_PEERS {
            evict_oldest(&mut peers, address);
        }
    }
}

impl Drop for Verification {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut peers = self.limiter.lock();
        if let Some(peer) = peers.get_mut(&self.address) {
            peer.verifying = peer.verifying.saturating_sub(1);
            if peer.unused() {
                peers.remove(&self.address);
            }
        }
    }
}

fn expire(attempts: &mut Attempts, now: DateTime<Utc>) {
    while attempts
        .front()
        .is_some_and(|attempt| *attempt <= now - WINDOW)
    {
        attempts.pop_front();
    }
}

// Evicts the idle peer whose latest failure is oldest, never the peer just
// recorded nor one with a check running.
fn evict_oldest(peers: &mut HashMap<IpAddr, Peer>, keep: IpAddr) {
    let oldest = peers
        .iter()
        .filter(|(address, peer)| **address != keep && peer.verifying == 0)
        .min_by_key(|(_, peer)| peer.failures.back().copied())
        .map(|(address, _)| *address);
    if let Some(address) = oldest {
        peers.remove(&address);
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn peer(index: u32) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + index))
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + seconds, 0).expect("valid timestamp")
    }

    fn record_failure(limiter: &LoginLimiter, address: IpAddr, now: DateTime<Utc>) {
        limiter
            .begin(address, now)
            .expect("the budget admits the check")
            .finish(false);
    }

    #[test]
    fn budget_is_exhausted_after_the_fifth_failure_and_frees_when_the_window_passes() {
        let limiter = LoginLimiter::default();
        for attempt in 0..FAILURE_LIMIT {
            let now = at(i64::try_from(attempt).expect("small index"));
            assert!(!limiter.is_limited(peer(1), now));
            record_failure(&limiter, peer(1), now);
        }
        assert!(limiter.is_limited(peer(1), at(10)));
        assert!(!limiter.is_limited(peer(2), at(10)));
        // The oldest failure ages out exactly one window after it was recorded.
        assert!(limiter.is_limited(peer(1), at(299)));
        assert!(!limiter.is_limited(peer(1), at(300)));
    }

    #[test]
    fn expired_peers_are_pruned_on_the_next_recorded_failure() {
        let limiter = LoginLimiter::default();
        record_failure(&limiter, peer(1), at(0));
        record_failure(&limiter, peer(2), at(60));
        assert_eq!(limiter.tracked_peers(), 2);

        record_failure(&limiter, peer(3), at(301));
        assert_eq!(limiter.tracked_peers(), 2);
        assert!(!limiter.is_limited(peer(1), at(301)));

        record_failure(&limiter, peer(4), at(400));
        assert_eq!(limiter.tracked_peers(), 2);
    }

    #[test]
    fn tracked_peers_are_capped_by_evicting_the_stalest_entry() {
        let limiter = LoginLimiter::default();
        // Peer 0 is the only entry whose latest failure is the oldest.
        for index in 0..MAX_TRACKED_PEERS {
            let seconds = if index == 0 {
                0
            } else {
                1 + i64::try_from(index % 100).expect("small")
            };
            record_failure(
                &limiter,
                peer(u32::try_from(index).expect("small index")),
                at(seconds),
            );
        }
        assert_eq!(limiter.tracked_peers(), MAX_TRACKED_PEERS);

        let newest = peer(u32::try_from(MAX_TRACKED_PEERS).expect("small index"));
        record_failure(&limiter, newest, at(100));
        assert_eq!(limiter.tracked_peers(), MAX_TRACKED_PEERS);
        assert_eq!(
            limiter.lock().get(&newest).map(|peer| peer.failures.len()),
            Some(1)
        );
        assert!(!limiter.lock().contains_key(&peer(0)));
    }

    #[test]
    fn running_checks_count_against_the_budget_until_recorded() {
        let limiter = LoginLimiter::default();
        record_failure(&limiter, peer(1), at(0));
        let running: Vec<_> = (0..FAILURE_LIMIT - 1)
            .map(|_| limiter.begin(peer(1), at(1)).expect("within budget"))
            .collect();
        assert!(limiter.begin(peer(1), at(1)).is_none());
        assert!(!limiter.is_limited(peer(1), at(1)));

        // A check dropped without a result frees its place.
        let mut running = running.into_iter();
        drop(running.next());
        let admitted = limiter.begin(peer(1), at(1)).expect("place freed");

        // Recorded failures fill the budget.
        for check in running.chain([admitted]) {
            check.finish(false);
        }
        assert!(limiter.is_limited(peer(1), at(2)));
        assert!(limiter.begin(peer(1), at(2)).is_none());
    }

    #[test]
    fn a_match_clears_the_failures_while_other_checks_keep_their_places() {
        let limiter = LoginLimiter::default();
        record_failure(&limiter, peer(1), at(0));
        let other = limiter.begin(peer(1), at(1)).expect("within budget");
        limiter
            .begin(peer(1), at(1))
            .expect("within budget")
            .finish(true);
        assert!(!limiter.is_limited(peer(1), at(1)));
        assert_eq!(limiter.tracked_peers(), 1);
        drop(other);
        assert_eq!(limiter.tracked_peers(), 0);
    }
}
