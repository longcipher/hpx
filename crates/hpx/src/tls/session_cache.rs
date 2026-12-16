//! Backend-agnostic TLS session cache.
//!
//! Both TLS backends (`boring` and `openssl`) store resumable sessions in the
//! same shape: a two-level LRU keyed by connection identity, with a per-host
//! session cap and a per-shard host cap. That policy lives here once; each
//! backend implements [`CachedSession`] for its own `SslSession` type to
//! supply session identity, protocol version, and expiry.

use std::{
    borrow::Borrow,
    collections::{VecDeque, hash_map::Entry},
    hash::{Hash, Hasher},
    time::{SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;

use crate::hash::{HASHER, HashMap};

/// Default number of shards.
const DEFAULT_SHARD_COUNT: usize = 16;

/// The most hosts (session keys) one shard keeps sessions for.
///
/// Sessions are capped per host, but every distinct host or connection
/// identity adds a key, so without this cap the cache would grow for the
/// whole life of the client. With [`DEFAULT_SHARD_COUNT`] shards the cache
/// holds about 256 hosts; a full shard evicts its least recently used host.
const DEFAULT_HOST_CAPACITY_PER_SHARD: usize = 16;

/// The session operations the cache needs from a TLS backend.
///
/// Implemented for `boring::ssl::SslSession` and `openssl::ssl::SslSession`;
/// the cache itself never names a backend type.
pub(crate) trait CachedSession: Clone + 'static {
    /// Wire identity used for reverse lookup and deduplication.
    fn session_id(&self) -> &[u8];
    /// Whether this is a TLS 1.3 ticket, which is single-use and therefore
    /// dropped as soon as it has been offered.
    fn is_tls13(&self) -> bool;
    /// Whether the session is past the lifetime its server granted, as of
    /// `now` in seconds since the Unix epoch.
    fn is_expired(&self, now: u64) -> bool;
}

/// A typed key for indexing TLS sessions in the cache.
#[derive(Hash, PartialEq, Eq, Clone)]
pub(crate) struct SessionKey<T>(pub(crate) T);

/// A hashable wrapper around a cached session.
///
/// Uses the session ID for hashing and equality, enabling efficient storage and
/// lookup while maintaining session semantics.
#[derive(Clone)]
struct HashSession<S: CachedSession>(S);

impl<S: CachedSession> PartialEq for HashSession<S> {
    fn eq(&self, other: &Self) -> bool {
        self.0.session_id() == other.0.session_id()
    }
}

impl<S: CachedSession> Eq for HashSession<S> {}

impl<S: CachedSession> Hash for HashSession<S> {
    fn hash<H>(&self, state: &mut H)
    where
        H: Hasher,
    {
        self.0.session_id().hash(state);
    }
}

impl<S: CachedSession> Borrow<[u8]> for HashSession<S> {
    fn borrow(&self) -> &[u8] {
        self.0.session_id()
    }
}

/// A two-level cache for TLS sessions organized by host keys with LRU eviction.
///
/// Maintains both forward (key → sessions) and reverse (session → key) lookups
/// for efficient session storage, retrieval, and cleanup operations. Each
/// shard keeps at most [`DEFAULT_HOST_CAPACITY_PER_SHARD`] hosts, evicting
/// the least recently used one, and the per-host capacity given at
/// construction, evicting the oldest session.
pub(crate) struct SessionCache<T, S: CachedSession> {
    shards: Vec<Mutex<SessionCacheShard<T, S>>>,
    shard_count: usize,
}

struct SessionCacheShard<T, S: CachedSession> {
    reverse: HashMap<HashSession<S>, SessionKey<T>>,
    per_host_sessions: HashMap<SessionKey<T>, HostSessions<S>>,
    per_host_session_capacity: usize,
    host_capacity: usize,
    /// Advances on every insert and lookup, to order hosts by recency.
    clock: u64,
}

/// The sessions cached for one host, oldest first.
struct HostSessions<S: CachedSession> {
    sessions: VecDeque<HashSession<S>>,
    /// The shard clock at the host's last insert or lookup.
    last_used: u64,
}

impl<S: CachedSession> Default for HostSessions<S> {
    fn default() -> Self {
        Self {
            sessions: VecDeque::new(),
            last_used: 0,
        }
    }
}

impl<T, S> SessionCacheShard<T, S>
where
    T: Hash + Eq + Clone,
    S: CachedSession,
{
    const fn new(per_host_session_capacity: usize, host_capacity: usize) -> Self {
        Self {
            per_host_sessions: HashMap::with_hasher(HASHER),
            reverse: HashMap::with_hasher(HASHER),
            per_host_session_capacity,
            host_capacity,
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn insert(&mut self, key: SessionKey<T>, session: S) {
        if self.per_host_sessions.len() >= self.host_capacity
            && !self.per_host_sessions.contains_key(&key)
        {
            self.evict_least_recently_used_host();
        }

        let last_used = self.tick();
        let host = self.per_host_sessions.entry(key.clone()).or_default();
        host.last_used = last_used;
        let per_host_sessions = &mut host.sessions;

        if per_host_sessions.len() >= self.per_host_session_capacity
            && let Some(evicted_session) = per_host_sessions.pop_front()
        {
            self.reverse.remove(&evicted_session);
        }

        let session = HashSession(session);
        per_host_sessions.push_back(session.clone());
        self.reverse.insert(session, key);
    }

    /// Returns the session to resume for `key`, as of `now` in seconds since
    /// the Unix epoch.
    fn get(&mut self, key: &SessionKey<T>, now: u64) -> Option<S> {
        let last_used = self.tick();
        let host = self.per_host_sessions.get_mut(key)?;
        host.last_used = last_used;

        // An expired session can only fail to resume, so drop it here rather
        // than offer it until newer sessions push it out.
        let reverse = &mut self.reverse;
        host.sessions.retain(|session| {
            let live = !session.0.is_expired(now);
            if !live {
                reverse.remove(session);
            }
            live
        });

        // Offer the newest session: the oldest is the first to expire or to
        // be invalidated by a server-side ticket key rotation.
        let Some(session) = host.sessions.back().map(|session| session.0.clone()) else {
            self.per_host_sessions.remove(key);
            return None;
        };

        if session.is_tls13() {
            self.remove(session.session_id());
        }

        Some(session)
    }

    /// Drops every session of the least recently used host.
    fn evict_least_recently_used_host(&mut self) {
        let Some(oldest) = self
            .per_host_sessions
            .iter()
            .min_by_key(|(_, host)| host.last_used)
            .map(|(key, _)| key.clone())
        else {
            return;
        };

        if let Some(host) = self.per_host_sessions.remove(&oldest) {
            for session in &host.sessions {
                self.reverse.remove(session);
            }
        }
    }

    fn remove(&mut self, id: &[u8]) {
        let key = match self.reverse.remove(id) {
            Some(key) => key,
            None => return,
        };

        if let Entry::Occupied(mut per_host_sessions) = self.per_host_sessions.entry(key) {
            let sessions = &mut per_host_sessions.get_mut().sessions;
            sessions.retain(|s| s.0.session_id() != id);
            if sessions.is_empty() {
                per_host_sessions.remove();
            }
        }
    }
}

impl<T, S> SessionCache<T, S>
where
    T: Hash + Eq + Clone,
    S: CachedSession,
{
    pub(crate) fn with_capacity(per_host_session_capacity: usize) -> Self {
        Self::build(per_host_session_capacity, DEFAULT_SHARD_COUNT)
    }

    /// Test-only constructor that also pins the shard count.
    #[cfg(test)]
    pub(crate) fn with_capacity_and_shards(
        per_host_session_capacity: usize,
        shard_count: usize,
    ) -> Self {
        Self::build(per_host_session_capacity, shard_count)
    }

    fn build(per_host_session_capacity: usize, shard_count: usize) -> Self {
        let shard_count = shard_count.max(1);
        let shards = (0..shard_count)
            .map(|_| {
                Mutex::new(SessionCacheShard::new(
                    per_host_session_capacity,
                    DEFAULT_HOST_CAPACITY_PER_SHARD,
                ))
            })
            .collect();

        Self {
            shards,
            shard_count,
        }
    }

    #[cfg(test)]
    pub(crate) const fn shard_count(&self) -> usize {
        self.shard_count
    }

    fn shard_index(&self, key: &SessionKey<T>) -> usize {
        (HASHER.hash_one(key) as usize) % self.shard_count
    }

    pub(crate) fn insert(&self, key: SessionKey<T>, session: S) {
        let shard_index = self.shard_index(&key);
        self.shards[shard_index].lock().insert(key, session);
    }

    pub(crate) fn get(&self, key: &SessionKey<T>) -> Option<S> {
        let shard_index = self.shard_index(key);
        let now = unix_now();
        self.shards[shard_index].lock().get(key, now)
    }
}

/// Seconds since the Unix epoch, the clock session lifetimes are kept on.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic session for exercising the cache policy without standing
    /// up a real TLS server.
    #[derive(Clone)]
    struct FakeSession {
        id: Vec<u8>,
        tls13: bool,
        /// Seconds since the Unix epoch at which the session expires.
        expires_at: u64,
    }

    impl FakeSession {
        fn new(id: u8, tls13: bool, expires_at: u64) -> Self {
            Self {
                id: vec![id],
                tls13,
                expires_at,
            }
        }
    }

    impl PartialEq for FakeSession {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }

    impl Eq for FakeSession {}

    impl Hash for FakeSession {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.id.hash(state);
        }
    }

    impl CachedSession for FakeSession {
        fn session_id(&self) -> &[u8] {
            &self.id
        }

        fn is_tls13(&self) -> bool {
            self.tls13
        }

        fn is_expired(&self, now: u64) -> bool {
            self.expires_at <= now
        }
    }

    #[test]
    fn shard_count_is_never_zero() {
        let cache = SessionCache::<u64, FakeSession>::with_capacity_and_shards(2, 0);

        assert_eq!(cache.shard_count(), 1);
        assert_eq!(cache.shard_index(&SessionKey(7)), 0);
    }

    #[test]
    fn shard_routing_is_stable_for_a_key() {
        let cache = SessionCache::<u64, FakeSession>::with_capacity_and_shards(2, 4);
        let key = SessionKey(7_u64);
        let index = cache.shard_index(&key);

        assert_eq!(cache.shard_index(&key), index);

        let other = (0_u64..256)
            .map(SessionKey)
            .find(|candidate| *candidate != key && cache.shard_index(candidate) != index)
            .expect("a key routing to a different shard exists");

        assert_ne!(cache.shard_index(&other), index);
    }

    #[test]
    fn tls12_eviction_cleans_reverse_lookup() {
        let mut shard = SessionCacheShard::<u64, FakeSession>::new(1, 4);
        let key = SessionKey(1_u64);
        let first = FakeSession::new(1, false, u64::MAX);
        let second = FakeSession::new(2, false, u64::MAX);

        shard.insert(key.clone(), first.clone());
        shard.insert(key.clone(), second.clone());

        assert!(!shard.reverse.contains_key(first.session_id()));
        assert!(shard.reverse.contains_key(second.session_id()));

        let resumed = shard.get(&key, 0).expect("a session remains");
        assert_eq!(resumed.session_id(), second.session_id());
    }

    #[test]
    fn tls13_sessions_are_single_use() {
        let mut shard = SessionCacheShard::<u64, FakeSession>::new(2, 4);
        let key = SessionKey(1_u64);
        let session = FakeSession::new(1, true, u64::MAX);

        shard.insert(key.clone(), session.clone());

        let first = shard.get(&key, 0).expect("the session is offered once");
        assert_eq!(first.session_id(), session.session_id());
        assert!(shard.get(&key, 0).is_none());

        assert!(!shard.reverse.contains_key(session.session_id()));
        assert!(!shard.per_host_sessions.contains_key(&key));
    }

    #[test]
    fn tls12_get_offers_the_newest_session() {
        let mut shard = SessionCacheShard::<u64, FakeSession>::new(2, 4);
        let key = SessionKey(1_u64);
        let older = FakeSession::new(1, false, u64::MAX);
        let newer = FakeSession::new(2, false, u64::MAX);

        shard.insert(key.clone(), older);
        shard.insert(key.clone(), newer.clone());

        // Twice: a TLS 1.2 session stays cached once offered.
        assert_eq!(shard.get(&key, 0).unwrap().session_id(), newer.session_id());
        assert_eq!(shard.get(&key, 0).unwrap().session_id(), newer.session_id());
    }

    #[test]
    fn expired_sessions_are_dropped() {
        let mut shard = SessionCacheShard::<u64, FakeSession>::new(2, 4);
        let key = SessionKey(1_u64);
        let session = FakeSession::new(1, false, 100);

        shard.insert(key.clone(), session.clone());
        assert_eq!(
            shard.get(&key, 99).unwrap().session_id(),
            session.session_id()
        );

        assert!(shard.get(&key, 100).is_none());
        assert!(!shard.reverse.contains_key(session.session_id()));
        assert!(!shard.per_host_sessions.contains_key(&key));
    }

    #[test]
    fn least_recently_used_host_is_evicted_at_capacity() {
        let mut shard = SessionCacheShard::<u64, FakeSession>::new(1, 2);
        let first = FakeSession::new(1, false, u64::MAX);
        let second = FakeSession::new(2, false, u64::MAX);
        let third = FakeSession::new(3, false, u64::MAX);

        shard.insert(SessionKey(1), first.clone());
        shard.insert(SessionKey(2), second.clone());
        // Looking host 1 up leaves host 2 as the least recently used.
        assert!(shard.get(&SessionKey(1), 0).is_some());
        shard.insert(SessionKey(3), third.clone());

        assert_eq!(shard.per_host_sessions.len(), 2);
        assert!(shard.per_host_sessions.contains_key(&SessionKey(1)));
        assert!(!shard.per_host_sessions.contains_key(&SessionKey(2)));
        assert!(shard.per_host_sessions.contains_key(&SessionKey(3)));
        assert!(shard.reverse.contains_key(first.session_id()));
        assert!(!shard.reverse.contains_key(second.session_id()));
        assert!(shard.reverse.contains_key(third.session_id()));
    }
}
