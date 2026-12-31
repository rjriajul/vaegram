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
    peers: HashMap<i64, Kept>,
    // Made by the first lookup that needs it: a client finds most names in its own cache, and opening a large session
    // is quicker without.
    index: OnceLock<Index>,
}

/// A peer as this module and the peer cache keep it, in a map by its id: one without names takes no block of its own.
pub(super) struct Kept {
    pub(super) access_hash: i64,
    pub(super) updated: i64,
    // Each username followed by `USERNAME`, then the phone number, if any, followed by `PHONE`: all in one block.
    names: Option<Box<[u8]>>,
}

// Neither byte occurs in UTF-8, so no name can hold one.
const USERNAME: u8 = 0xff;
const PHONE: u8 = 0xfe;

impl Kept {
    pub(super) fn new(record: &PeerRecord) -> Kept {
        let phone = record.phone_number.as_deref();
        let len = record.usernames.iter().map(|u| u.len() + 1).sum::<usize>() + phone.map_or(0, |p| p.len() + 1);
        let mut names = Vec::with_capacity(len);
        for username in &record.usernames {
            names.extend_from_slice(username.as_bytes());
            names.push(USERNAME);
        }
        if let Some(phone) = phone {
            names.extend_from_slice(phone.as_bytes());
            names.push(PHONE);
        }
        let names = (len > 0).then(|| names.into_boxed_slice());
        Kept { access_hash: record.access_hash, updated: record.updated, names }
    }

    pub(super) fn record(&self, id: i64) -> PeerRecord {
        let mut record = PeerRecord::new(id, self.access_hash);
        record.updated = self.updated;
        if let Some(names) = &self.names {
            record.usernames.reserve_exact(names.iter().filter(|&&b| b == USERNAME).count());
            for (kind, name) in self.names() {
                match kind {
                    USERNAME => record.usernames.push(name.to_owned()),
                    _ => record.phone_number = Some(name.to_owned()),
                }
            }
        }
        record
    }

    fn names(&self) -> impl Iterator<Item = (u8, &str)> {
        let names = self.names.iter().flat_map(|names| names.split_inclusive(|&b| b >= PHONE));
        names.filter_map(|name| {
            let (&kind, name) = name.split_last()?;
            Some((kind, std::str::from_utf8(name).expect("`new` copies whole strings")))
        })
    }

    pub(super) fn usernames(&self) -> impl Iterator<Item = &str> {
        self.names().filter_map(|(kind, name)| (kind == USERNAME).then_some(name))
    }

    pub(super) fn phone_number(&self) -> Option<&str> {
        self.names().find_map(|(kind, name)| (kind == PHONE).then_some(name))
    }

    /// Whether the peer has exactly these names, whatever case the usernames are in. Allocates nothing.
    pub(super) fn is_named(&self, usernames: &[&str], phone_number: Option<&str>) -> bool {
        let mut rest = self.names.as_deref().unwrap_or_default();
        for username in usernames {
            match rest.split_at_checked(username.len()) {
                Some((name, [USERNAME, after @ ..])) if name.eq_ignore_ascii_case(username.as_bytes()) => rest = after,
                _ => return false,
            }
        }
        match phone_number {
            Some(phone) => rest.split_last() == Some((&PHONE, phone.as_bytes())),
            None => rest.is_empty(),
        }
    }
}

#[derive(Default)]
struct Index {
    usernames: Claims,
    phones: Claims,
}

// Every peer that claims a username or number, nearly always one, as (updated, id): the greatest owns it, whatever
// order the records arrived in.
type Claims = HashMap<Box<str>, Vec<(i64, i64)>>;

impl Index {
    fn add(&mut self, id: i64, p: &Kept) {
        for username in p.usernames() {
            claim(&mut self.usernames, username, (p.updated, id));
        }
        if let Some(phone) = p.phone_number() {
            claim(&mut self.phones, phone, (p.updated, id));
        }
    }

    fn remove(&mut self, id: i64, p: &Kept) {
        for username in p.usernames() {
            release(&mut self.usernames, username, (p.updated, id));
        }
        if let Some(phone) = p.phone_number() {
            release(&mut self.phones, phone, (p.updated, id));
        }
    }
}

fn claim(claims: &mut Claims, key: &str, claim: (i64, i64)) {
    match claims.get_mut(key) {
        Some(owners) => owners.push(claim),
        None => {
            claims.insert(key.into(), vec![claim]);
        }
    }
}

fn release(claims: &mut Claims, key: &str, claim: (i64, i64)) {
    if let Some(owners) = claims.get_mut(key) {
        owners.retain(|&owner| owner != claim);
        if owners.is_empty() {
            claims.remove(key);
        }
    }
}

impl Tables {
    pub(crate) fn upsert(&mut self, record: &PeerRecord) {
        let kept = Kept::new(record);
        if let Some(index) = self.index.get_mut() {
            if let Some(old) = self.peers.get(&record.id) {
                index.remove(record.id, old);
            }
            index.add(record.id, &kept);
        }
        self.peers.insert(record.id, kept);
    }

    pub(crate) fn clear_peers(&mut self) {
        self.peers.clear();
        self.index = OnceLock::new();
    }

    /// Oldest first, so replaying them in this order rebuilds the same tables.
    pub(crate) fn peers_oldest_first(&self) -> impl Iterator<Item = PeerRecord> {
        let mut oldest = self.by_time();
        oldest.sort_unstable_by_key(|&(updated, id, _)| (updated, id));
        oldest.into_iter().map(|(_, id, p)| p.record(id))
    }

    // `(updated, id)` beside each peer, unsorted: sorting by them then reads nothing from the map.
    fn by_time(&self) -> Vec<(i64, i64, &Kept)> {
        self.peers.iter().map(|(&id, p)| (p.updated, id, p)).collect()
    }

    pub(crate) fn by_id(&self, id: i64) -> Option<PeerRecord> {
        self.peers.get(&id).map(|p| p.record(id))
    }

    fn index(&self) -> &Index {
        self.index.get_or_init(|| {
            let mut index = Index::default();
            self.peers.iter().for_each(|(&id, p)| index.add(id, p));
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
        let mut newest = self.by_time();
        let order = |a: &(i64, i64, &Kept), b: &(i64, i64, &Kept)| b.0.cmp(&a.0).then(a.1.cmp(&b.1));
        // Only the ones asked for are sorted: opening wants a few thousand of what may be hundreds of thousands.
        if let Some(limit) = limit.filter(|&limit| limit < newest.len()) {
            newest.select_nth_unstable_by(limit, order);
            newest.truncate(limit);
        }
        newest.sort_unstable_by(order);
        newest.into_iter().map(|(_, id, p)| p.record(id)).collect()
    }
}

/// Keeps everything in memory: nothing outlives the client unless the login is exported. Each user and chat ever seen
/// stays there, so a bot that meets very many is better off with a database engine such as `SqliteStorage`.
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
                tables.upsert(peer);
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
    use super::{Kept, MemoryStorage};
    use crate::storage::PeerRecord;

    #[tokio::test]
    async fn conformance() {
        super::super::conformance::check(&MemoryStorage::new()).await;
    }

    #[test]
    fn a_kept_peer_gives_back_the_same_record_and_knows_only_its_own_names() {
        let names: [&[&str]; 6] = [&[], &[""], &["", ""], &["ab"], &["a", "b"], &["ünï", "1555"]];
        let all: Vec<_> = names.iter().flat_map(|&u| [None, Some(""), Some("1555")].map(|phone| (u, phone))).collect();
        for &(usernames, phone) in &all {
            let mut record = PeerRecord::new(7, -3);
            record.usernames = usernames.iter().map(|u| u.to_string()).collect();
            (record.phone_number, record.updated) = (phone.map(str::to_owned), i64::MIN);
            let kept = Kept::new(&record);
            assert_eq!(kept.record(7), record);
            for &(others, number) in &all {
                assert_eq!(kept.is_named(others, number), (others, number) == (usernames, phone), "{record:?}");
            }
        }
    }
}
