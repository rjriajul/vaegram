use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use super::SessionData;
use super::engine::{PeerRecord, Storage, StorageFuture, StoredState};

/// Everything an engine keeps. File engines replay into it.
#[derive(Default)]
pub(crate) struct Tables {
    pub(crate) session: Option<SessionData>,
    pub(crate) state: Option<StoredState>,
    peers: HashMap<i64, PeerRecord>,
    // Made by the first lookup that needs it: a client finds most names in its own cache, and opening a large session
    // is quicker without.
    index: OnceLock<Index>,
}

#[derive(Default)]
struct Index {
    usernames: Claims,
    phones: Claims,
}

// Every peer that claims a username or number, nearly always one, as (updated, id): the greatest owns it, whatever
// order the records arrived in.
type Claims = HashMap<String, Vec<(i64, i64)>>;

impl Index {
    fn add(&mut self, p: &PeerRecord) {
        for username in &p.usernames {
            claim(&mut self.usernames, username, p);
        }
        if let Some(phone) = &p.phone_number {
            claim(&mut self.phones, phone, p);
        }
    }

    fn remove(&mut self, p: &PeerRecord) {
        for username in &p.usernames {
            release(&mut self.usernames, username, p);
        }
        if let Some(phone) = &p.phone_number {
            release(&mut self.phones, phone, p);
        }
    }
}

fn claim(claims: &mut Claims, key: &str, p: &PeerRecord) {
    match claims.get_mut(key) {
        Some(owners) => owners.push((p.updated, p.id)),
        None => {
            claims.insert(key.to_owned(), vec![(p.updated, p.id)]);
        }
    }
}

fn release(claims: &mut Claims, key: &str, p: &PeerRecord) {
    if let Some(owners) = claims.get_mut(key) {
        owners.retain(|&owner| owner != (p.updated, p.id));
        if owners.is_empty() {
            claims.remove(key);
        }
    }
}

impl Tables {
    pub(crate) fn upsert(&mut self, record: PeerRecord) {
        if let Some(index) = self.index.get_mut() {
            if let Some(old) = self.peers.get(&record.id) {
                index.remove(old);
            }
            index.add(&record);
        }
        self.peers.insert(record.id, record);
    }

    pub(crate) fn clear_peers(&mut self) {
        self.peers.clear();
        self.index = OnceLock::new();
    }

    /// Oldest first, so replaying them in this order rebuilds the same tables.
    pub(crate) fn peers_oldest_first(&self) -> Vec<&PeerRecord> {
        let mut oldest: Vec<&PeerRecord> = self.peers.values().collect();
        oldest.sort_unstable_by_key(|p| (p.updated, p.id));
        oldest
    }

    pub(crate) fn by_id(&self, id: i64) -> Option<PeerRecord> {
        self.peers.get(&id).cloned()
    }

    fn index(&self) -> &Index {
        self.index.get_or_init(|| {
            let mut index = Index::default();
            self.peers.values().for_each(|p| index.add(p));
            index
        })
    }

    fn owner(&self, claims: &Claims, key: &str) -> Option<PeerRecord> {
        claims.get(key).and_then(|owners| owners.iter().max()).and_then(|&(_, id)| self.by_id(id))
    }

    pub(crate) fn by_username(&self, username: &str) -> Option<PeerRecord> {
        self.owner(&self.index().usernames, username)
    }

    pub(crate) fn by_phone_number(&self, phone_number: &str) -> Option<PeerRecord> {
        self.owner(&self.index().phones, phone_number)
    }

    pub(crate) fn export(&self, limit: Option<usize>) -> Vec<PeerRecord> {
        let mut newest: Vec<&PeerRecord> = self.peers.values().collect();
        let order = |a: &&PeerRecord, b: &&PeerRecord| b.updated.cmp(&a.updated).then(a.id.cmp(&b.id));
        // Only the ones asked for are sorted: opening wants a few thousand of what may be hundreds of thousands.
        if let Some(limit) = limit.filter(|&limit| limit < newest.len()) {
            newest.select_nth_unstable_by(limit, order);
            newest.truncate(limit);
        }
        newest.sort_unstable_by(order);
        newest.into_iter().cloned().collect()
    }
}

/// Keeps everything in memory: nothing outlives the client unless the login is exported.
#[derive(Default)]
pub struct MemoryStorage(Mutex<Tables>);

impl MemoryStorage {
    /// An empty store: no login, state or peers.
    pub fn new() -> MemoryStorage {
        MemoryStorage::default()
    }

    fn tables(&self) -> MutexGuard<'_, Tables> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for MemoryStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryStorage").field("peers", &self.tables().peers.len()).finish_non_exhaustive()
    }
}

impl Storage for MemoryStorage {
    fn delete(&self) -> StorageFuture<'_, ()> {
        Box::pin(async move {
            *self.tables() = Tables::default();
            Ok(())
        })
    }

    fn load_session(&self) -> StorageFuture<'_, Option<SessionData>> {
        Box::pin(async move { Ok(self.tables().session.clone()) })
    }

    fn save_session<'a>(&'a self, session: &'a SessionData) -> StorageFuture<'a, ()> {
        Box::pin(async move {
            self.tables().session = Some(session.clone());
            Ok(())
        })
    }

    fn load_state(&self) -> StorageFuture<'_, Option<StoredState>> {
        Box::pin(async move { Ok(self.tables().state.clone()) })
    }

    fn save_state<'a>(&'a self, state: &'a StoredState) -> StorageFuture<'a, ()> {
        Box::pin(async move {
            self.tables().state = Some(state.clone());
            Ok(())
        })
    }

    fn update_peers<'a>(&'a self, peers: &'a [PeerRecord]) -> StorageFuture<'a, ()> {
        Box::pin(async move {
            let mut tables = self.tables();
            for peer in peers {
                tables.upsert(peer.clone());
            }
            Ok(())
        })
    }

    fn get_peer_by_id(&self, id: i64) -> StorageFuture<'_, Option<PeerRecord>> {
        Box::pin(async move { Ok(self.tables().by_id(id)) })
    }

    fn get_peer_by_username<'a>(&'a self, username: &'a str) -> StorageFuture<'a, Option<PeerRecord>> {
        Box::pin(async move { Ok(self.tables().by_username(username)) })
    }

    fn get_peer_by_phone_number<'a>(&'a self, phone_number: &'a str) -> StorageFuture<'a, Option<PeerRecord>> {
        Box::pin(async move { Ok(self.tables().by_phone_number(phone_number)) })
    }

    fn export_peers(&self, limit: Option<usize>) -> StorageFuture<'_, Vec<PeerRecord>> {
        Box::pin(async move { Ok(self.tables().export(limit)) })
    }

    fn clear_peers(&self) -> StorageFuture<'_, ()> {
        Box::pin(async move {
            self.tables().clear_peers();
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryStorage;

    #[tokio::test]
    async fn conformance() {
        super::super::conformance::check(&MemoryStorage::new()).await;
    }
}
