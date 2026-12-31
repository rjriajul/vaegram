use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::memory_storage::Kept;
use super::{PeerRecord, Store};
use crate::raw::{base, types};
use crate::utils::{CHANNEL_OFFSET, get_channel_id};

/// How long a username learned from Telegram is trusted before it is looked up again: names change hands.
pub(crate) const USERNAME_TTL: Duration = Duration::from_secs(8 * 60 * 60);

/// Peers kept in memory. Past it the eighth seen longest ago goes; the store still has them, one lookup away.
const MAX_PEERS: usize = 100_000;

/// The peers a client can reach without asking Telegram, in memory, up to [`MAX_PEERS`]. Every change to a user
/// or channel also goes to the store, which writes it on its next flush.
pub(crate) struct PeerCache {
    peers: HashMap<i64, Known>,
    // Each lowercase username and each number, with the `(updated, id)` of the newest peer that has it.
    usernames: HashMap<Box<str>, (i64, i64)>,
    phones: HashMap<Box<str>, (i64, i64)>,
    store: Arc<Store>,
    cap: usize,
}

enum Known {
    /// A user or channel with an access hash of its own: `record` is what the engine has, or has queued. Seen again
    /// unchanged, it is never written again, unless the store `dropped` it from its queue unwritten, or it is `bare`,
    /// known by its hash alone, and now described without the names the store may have.
    Stored { record: Kept, dropped: bool, bare: bool },
    /// A peer the store doesn't keep: a basic group, or a sender known only from a message.
    Unstored(base::InputPeer),
}

impl Known {
    fn record(&self) -> Option<&Kept> {
        match self {
            Known::Stored { record, .. } => Some(record),
            Known::Unstored(_) => None,
        }
    }
}

impl PeerCache {
    pub(crate) fn new(store: Arc<Store>) -> PeerCache {
        PeerCache { peers: HashMap::new(), usernames: HashMap::new(), phones: HashMap::new(), store, cap: MAX_PEERS }
    }

    /// Writes later changes to `store` instead.
    #[cfg(test)]
    pub(crate) fn set_store(&mut self, store: Arc<Store>) {
        self.store = store;
    }

    pub(crate) fn get(&self, id: &i64) -> Option<base::InputPeer> {
        match self.peers.get(id)? {
            Known::Stored { record, .. } => input_peer(*id, record.access_hash),
            Known::Unstored(peer) => Some(peer.clone()),
        }
    }

    /// Whether the peer is known with an access hash of its own.
    pub(crate) fn has_hash(&self, id: &i64) -> bool {
        self.peers.get(id).is_some_and(|known| known.record().is_some())
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, id: &i64) -> bool {
        self.peers.contains_key(id)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.peers.len()
    }

    pub(crate) fn clear(&mut self) {
        self.peers.clear();
        self.usernames.clear();
        self.phones.clear();
    }

    /// The peer with the lowercase `username`, and when that was last confirmed (unix seconds).
    pub(crate) fn by_username(&self, username: &str) -> Option<(i64, i64)> {
        self.usernames.get(username).map(|&(updated, id)| (id, updated))
    }

    pub(crate) fn by_phone_number(&self, phone_number: &str) -> Option<i64> {
        self.phones.get(phone_number).map(|&(_, id)| id)
    }

    pub(crate) fn insert(&mut self, id: i64, peer: base::InputPeer) {
        match &peer {
            base::InputPeer::InputPeerUser(p) if takes_hash(id) && p.user_id == id => {
                self.remember_hash(id, p.access_hash)
            }
            base::InputPeer::InputPeerChannel(p) if takes_hash(id) && get_channel_id(p.channel_id) == id => {
                self.remember_hash(id, p.access_hash)
            }
            _ => {
                self.forget(id);
                self.peers.insert(id, Known::Unstored(peer));
                self.trim();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn extend(&mut self, peers: impl IntoIterator<Item = (i64, base::InputPeer)>) {
        for (id, peer) in peers {
            self.insert(id, peer);
        }
    }

    /// Remembers a user or channel as Telegram just described it. Only a change is written, and the comparison
    /// allocates nothing. `usernames` and `phone_number` are only compared and stored when the peer has any,
    /// so a bare access hash never erases what an earlier full description stored. Seeing a peer's names again
    /// confirms them: past half of [`USERNAME_TTL`] the record is written again with a new time, so names in use
    /// stay fresh across restarts at about one write per peer every four hours.
    pub(crate) fn remember(&mut self, id: i64, access_hash: i64, usernames: &[&str], phone_number: Option<&str>) {
        self.learn(id, access_hash, Some((usernames, phone_number)));
    }

    /// Remembers the access hash of a user or channel that came without the rest of its description. What the store
    /// has of a peer this cache doesn't know keeps its names.
    pub(crate) fn remember_hash(&mut self, id: i64, access_hash: i64) {
        self.learn(id, access_hash, None);
    }

    fn learn(&mut self, id: i64, access_hash: i64, described: Option<(&[&str], Option<&str>)>) {
        let (usernames, phone_number) = described.unwrap_or_default();
        let full = !usernames.is_empty() || phone_number.is_some();
        let (known, dropped, bare) = match self.peers.get(&id) {
            Some(Known::Stored { record, dropped, bare }) => (Some(record), *dropped, *bare),
            _ => (None, false, false),
        };
        let mut record = match known {
            Some(known) if known.access_hash == access_hash && (!full || known.is_named(usernames, phone_number)) => {
                let confirmed = !full || now().saturating_sub(known.updated) <= USERNAME_TTL.as_secs() as i64 / 2;
                if confirmed && !dropped && !(bare && described.is_some()) {
                    return;
                }
                known.record(id)
            }
            Some(known) if !full => known.record(id),
            _ if !takes_hash(id) => return,
            _ => PeerRecord::new(id, access_hash),
        };
        // A dropped peer written again for its hash alone keeps its time: nothing confirmed its names.
        if full || !dropped || record.access_hash != access_hash {
            record.updated = now();
        }
        record.access_hash = access_hash;
        if full {
            record.usernames = usernames.iter().map(|u| u.to_ascii_lowercase()).collect();
            record.phone_number = phone_number.map(str::to_owned);
        }
        self.keep(&record);
        let nameless = record.usernames.is_empty() && record.phone_number.is_none();
        let unwritten = if nameless && described.is_none() {
            if let Some(Known::Stored { bare, .. }) = self.peers.get_mut(&id) {
                *bare = true;
            }
            self.store.queue_hash(record)
        } else {
            self.store.queue_peers([record])
        };
        for id in unwritten {
            if let Some(Known::Stored { dropped, .. }) = self.peers.get_mut(&id) {
                *dropped = true;
            }
        }
    }

    /// Fills the cache from the store without writing anything back. A record read before a change this cache has
    /// already seen is older than what is here, and is left out.
    pub(crate) fn load(&mut self, records: impl IntoIterator<Item = PeerRecord>) {
        for record in records {
            let known = self.peers.get(&record.id).and_then(Known::record);
            if known.is_some_and(|known| known.updated >= record.updated) {
                continue;
            }
            if takes_hash(record.id) {
                self.keep(&record);
            }
        }
    }

    fn keep(&mut self, record: &PeerRecord) {
        self.forget(record.id);
        let claim = (record.updated, record.id);
        for name in &record.usernames {
            take(&mut self.usernames, name, claim);
        }
        if let Some(phone) = &record.phone_number {
            take(&mut self.phones, phone, claim);
        }
        self.peers.insert(record.id, Known::Stored { record: Kept::new(record), dropped: false, bare: false });
        self.trim();
    }

    fn forget(&mut self, id: i64) {
        if let Some(Known::Stored { record: old, .. }) = self.peers.remove(&id) {
            for name in old.usernames() {
                release(&mut self.usernames, name, id);
            }
            if let Some(phone) = old.phone_number() {
                release(&mut self.phones, phone, id);
            }
        }
    }

    /// Past the cap, drops peers down to seven eighths of it: first the stored ones written longest ago, which a
    /// lookup gets back from the store, and only then the ones the store doesn't keep (basic groups, senders known
    /// only from a message), which come back when they're seen again.
    fn trim(&mut self) {
        if self.peers.len() <= self.cap {
            return;
        }
        let excess = self.peers.len() - (self.cap - self.cap / 8);
        let written = |known: &Known| known.record().map_or(i64::MAX, |r| r.updated);
        let mut ages: Vec<(i64, i64)> = self.peers.iter().map(|(&id, known)| (written(known), id)).collect();
        ages.select_nth_unstable(excess - 1);
        for &(_, id) in &ages[..excess] {
            self.forget(id);
        }
    }
}

// The newest claim keeps a name, so the owner doesn't depend on the order peers were seen in.
fn take(index: &mut HashMap<Box<str>, (i64, i64)>, key: &str, claim: (i64, i64)) {
    match index.get_mut(key) {
        Some(owner) if *owner >= claim => {}
        Some(owner) => *owner = claim,
        None => {
            index.insert(key.into(), claim);
        }
    }
}

fn release(index: &mut HashMap<Box<str>, (i64, i64)>, key: &str, id: i64) {
    if index.get(key).is_some_and(|&(_, owner)| owner == id) {
        index.remove(key);
    }
}

/// Whether `id` is a user's or a channel's: [`input_peer`] makes a peer of it and an access hash.
fn takes_hash(id: i64) -> bool {
    id > 0 || id <= -CHANNEL_OFFSET
}

/// The input peer a stored record stands for: the id's sign tells users from channels. Basic groups need no hash
/// and aren't stored.
pub(crate) fn input_peer(id: i64, access_hash: i64) -> Option<base::InputPeer> {
    if id > 0 {
        Some(base::InputPeer::InputPeerUser(Box::new(types::InputPeerUser { user_id: id, access_hash })))
    } else if id <= -CHANNEL_OFFSET {
        let channel_id = get_channel_id(id);
        Some(base::InputPeer::InputPeerChannel(Box::new(types::InputPeerChannel { channel_id, access_hash })))
    } else {
        None
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{PeerCache, input_peer};
    use crate::storage::{MemoryStorage, Storage, Store};

    fn cache() -> (PeerCache, Arc<Store>, Arc<MemoryStorage>) {
        let engine = Arc::new(MemoryStorage::new());
        let store = Arc::new(Store::new(engine.clone(), Arc::default()));
        (PeerCache::new(store.clone()), store, engine)
    }

    #[tokio::test]
    async fn unchanged_peers_are_not_written_again() {
        let (mut cache, store, engine) = cache();
        cache.remember(100, 5, &["Alice"], Some("1555"));
        store.flush().await;
        let first = engine.get_peer_by_id(100).await.unwrap().unwrap();
        cache.remember(100, 5, &["alice"], Some("1555"));
        cache.insert(100, input_peer(100, 5).unwrap());
        store.flush().await;
        let second = engine.get_peer_by_id(100).await.unwrap().unwrap();
        assert_eq!(first.usernames, ["alice"]);
        assert_eq!(first, second, "nothing new was written");
        assert!(store.pending_is_empty());
    }

    #[tokio::test]
    async fn a_changed_access_hash_is_saved_without_run() {
        let (mut cache, store, engine) = cache();
        cache.remember(100, 5, &["alice"], None);
        cache.insert(100, input_peer(100, 6).unwrap());
        store.flush().await;
        let saved = engine.get_peer_by_id(100).await.unwrap().unwrap();
        assert_eq!((saved.access_hash, saved.usernames), (6, vec!["alice".to_owned()]), "the usernames stay");
    }

    #[tokio::test]
    async fn loaded_peers_are_reachable_and_not_written_back() {
        let (mut cache, store, _) = cache();
        let mut record = crate::storage::PeerRecord::new(-1_000_000_001_234, 9);
        (record.usernames, record.updated) = (vec!["news".into()], super::now());
        cache.load([record, crate::storage::PeerRecord::new(-42, 0)]);
        assert_eq!(cache.get(&-1_000_000_001_234), input_peer(-1_000_000_001_234, 9));
        assert!(!cache.contains_key(&-42), "basic groups need no hash");
        cache.remember(-1_000_000_001_234, 9, &["news"], None);
        assert!(store.pending_is_empty());
    }

    // A lookup that waited for the store while an update changed the peer comes back with the record from before it.
    #[tokio::test]
    async fn a_record_read_before_a_change_does_not_undo_it() {
        let (mut cache, _, _) = cache();
        let mut read = crate::storage::PeerRecord::new(100, 5);
        (read.usernames, read.updated) = (vec!["alice".into()], super::now() - 60);
        cache.remember(100, 6, &["bob"], None);
        cache.load([read]);
        assert_eq!(cache.get(&100), input_peer(100, 6), "the old access hash came back");
        assert_eq!(cache.by_username("alice"), None, "a name the peer let go of came back");
        assert_eq!(cache.by_username("bob").map(|(id, _)| id), Some(100));
    }

    // The cache took it for saved, and nothing wrote it once the engine worked again.
    #[tokio::test]
    async fn a_peer_the_full_queue_dropped_is_queued_again_when_seen() {
        let (mut cache, store, _) = cache();
        // A finished store keeps what it is given in its queue, as one whose engine fails does, and starts no thread.
        store.finish(None);
        cache.remember(1, 5, &["alice"], None);
        let newer = |id| crate::storage::PeerRecord { updated: i64::MAX, ..crate::storage::PeerRecord::new(id, 1) };
        store.queue_peers((2..=100_000).map(newer));
        cache.remember(200_000, 7, &[], None);
        assert!(store.get_peer(1).await.is_err(), "still queued: the queue wasn't full");
        cache.remember(1, 5, &[], None);
        let again = store.get_peer(1).await.expect("not queued again").unwrap();
        assert_eq!((again.access_hash, again.usernames), (5, vec!["alice".to_owned()]));
    }

    // The hash alone was written over the names an earlier run saved.
    #[tokio::test]
    async fn a_bare_hash_keeps_the_names_saved_before_a_restart() {
        let (mut before, store, engine) = cache();
        before.remember(100, 5, &["alice"], Some("1555"));
        before.remember(200, 5, &["bob"], None);
        store.flush().await;
        let saved = engine.get_peer_by_id(200).await.unwrap();

        let store = Arc::new(Store::new(engine.clone(), Arc::default()));
        let mut after = PeerCache::new(store.clone());
        after.insert(100, input_peer(100, 6).unwrap());
        after.insert(200, input_peer(200, 5).unwrap());
        // Before the next flush too, and with the new hash.
        let found = store.get_peer_by_username("alice".into()).await.unwrap().expect("the name was lost");
        assert_eq!((found.id, found.access_hash), (100, 6));
        store.flush().await;
        let alice = engine.get_peer_by_id(100).await.unwrap().unwrap();
        assert_eq!((alice.access_hash, alice.usernames), (6, vec!["alice".to_owned()]));
        assert_eq!(alice.phone_number.as_deref(), Some("1555"));
        assert_eq!(engine.get_peer_by_id(200).await.unwrap(), saved, "nothing new, so nothing was written");
    }

    #[tokio::test]
    async fn a_description_without_names_after_a_bare_hash_clears_the_saved_ones() {
        let (mut cache, store, engine) = cache();
        cache.remember(100, 5, &["alice"], None);
        store.flush().await;
        cache.clear();
        cache.remember_hash(100, 5);
        cache.remember(100, 5, &[], None);
        store.flush().await;
        assert!(engine.get_peer_by_id(100).await.unwrap().unwrap().usernames.is_empty(), "the old name stayed");
    }

    #[tokio::test]
    async fn a_bare_hash_keeps_the_names_of_a_peer_the_cache_let_go_of() {
        let (mut cache, store, engine) = cache();
        cache.remember(100, 5, &["alice"], None);
        // Once with the names still queued, once with them in the engine.
        for access_hash in [6, 7] {
            cache.clear();
            cache.insert(100, input_peer(100, access_hash).unwrap());
            store.flush().await;
            let saved = engine.get_peer_by_id(100).await.unwrap().unwrap();
            assert_eq!((saved.access_hash, saved.usernames), (access_hash, vec!["alice".to_owned()]));
        }
    }

    #[tokio::test]
    async fn past_the_cap_the_cache_lets_go_of_peers_the_store_still_has() {
        let (mut cache, store, _) = cache();
        cache.cap = 8;
        for id in 1..=20 {
            let name = format!("user{id}");
            cache.remember(id, id * 3, &[&name], None);
        }
        let group = crate::raw::base::InputPeer::InputPeerChat(crate::raw::types::InputPeerChat { chat_id: 42 });
        cache.insert(-42, group);
        assert!(cache.len() <= 8, "{} peers", cache.len());
        let gone = (1..=20).find(|id| cache.get(id).is_none()).expect("nothing was let go");
        assert!(cache.by_username(&format!("user{gone}")).is_none());
        // Not written yet: the store finds it in its queue.
        assert_eq!(store.get_peer(gone).await.unwrap().map(|p| p.access_hash), Some(gone * 3));
        let by_name = store.get_peer_by_username(format!("user{gone}")).await.unwrap();
        assert_eq!(by_name.map(|p| p.id), Some(gone));
        store.flush().await;
        assert!(store.pending_is_empty());
        assert_eq!(store.get_peer(gone).await.unwrap().map(|p| p.access_hash), Some(gone * 3));
    }
}
