use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use super::{DialogueKey, DialogueRecord, DialogueStorage};
use crate::errors::Result;

/// One conversation's state, as a dialogue step gets it: read it with [`state`](Self::state), move on with
/// [`set`](Self::set), end it with [`clear`](Self::clear). Each change is saved before the call returns. Clones
/// share the state.
///
/// Inside a step the conversation is locked: its next update waits until the step returns. A handle from
/// [`DialogueRouter::dialogue`](super::DialogueRouter::dialogue), outside any step, takes no lock.
///
/// Handles opened separately don't share a snapshot: `state` reads what the handle loaded, [`update`](Self::update)
/// reads the storage when called, and `set` and `clear` are last-writer-wins between explicit changes. So a change
/// saved by another handle before a step's `update` is built on, and one saved after it stands.
pub struct Dialogue<S> {
    key: DialogueKey,
    storage: Arc<dyn DialogueStorage<S>>,
    timeout: Option<Duration>,
    state: Arc<Mutex<Option<S>>>,
}

impl<S> Clone for Dialogue<S> {
    fn clone(&self) -> Self {
        Dialogue {
            key: self.key.clone(),
            storage: Arc::clone(&self.storage),
            timeout: self.timeout,
            state: Arc::clone(&self.state),
        }
    }
}

impl<S: fmt::Debug> fmt::Debug for Dialogue<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dialogue").field("key", &self.key).field("state", &*self.snapshot()).finish()
    }
}

impl<S> Dialogue<S> {
    fn snapshot(&self) -> MutexGuard<'_, Option<S>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The conversation's key.
    pub fn key(&self) -> &DialogueKey {
        &self.key
    }

    /// Whether the conversation has a state.
    pub fn is_active(&self) -> bool {
        self.snapshot().is_some()
    }
}

impl<S: Clone + Send + Sync + 'static> Dialogue<S> {
    /// Loads the state under `key`; one that timed out is removed and reads as none.
    pub(crate) async fn open(
        storage: Arc<dyn DialogueStorage<S>>,
        key: DialogueKey,
        timeout: Option<Duration>,
    ) -> Result<Self> {
        let dialogue = Dialogue { key, storage, timeout, state: Arc::new(Mutex::new(None)) };
        *dialogue.snapshot() = dialogue.load().await?;
        Ok(dialogue)
    }

    /// The state saved under `key` now, which one timed out removes.
    async fn load(&self) -> Result<Option<S>> {
        Ok(match self.storage.get(&self.key).await? {
            Some(record) if record.is_expired(SystemTime::now()) => {
                self.storage.remove(&self.key).await?;
                None
            }
            record => record.map(|record| record.state),
        })
    }

    /// Shows `f` the snapshot in place, sparing a copy of the state.
    pub(super) fn with_state<R>(&self, f: impl FnOnce(Option<&S>) -> R) -> R {
        f(self.snapshot().as_ref())
    }

    /// The current state, `None` when the conversation has none: the snapshot this handle loaded. A change saved by
    /// another handle after that load isn't in it; [`update`](Self::update) builds on the saved state instead.
    pub fn state(&self) -> Option<S> {
        self.snapshot().clone()
    }

    /// Moves the conversation to `state`, which times out after the dialogue's
    /// [`timeout`](super::DialogueRouter::timeout) from now, if it has one.
    pub async fn set(&self, state: S) -> Result<()> {
        let expires_at = self.timeout.and_then(|timeout| SystemTime::now().checked_add(timeout));
        self.save(state, expires_at).await
    }

    /// Like [`set`](Self::set), but times out after `timeout`, whatever the dialogue's own timeout.
    pub async fn set_for(&self, state: S, timeout: Duration) -> Result<()> {
        self.save(state, SystemTime::now().checked_add(timeout)).await
    }

    async fn save(&self, state: S, expires_at: Option<SystemTime>) -> Result<()> {
        let record = DialogueRecord::new(state.clone()).with_expiry(expires_at);
        self.storage.set(&self.key, record).await?;
        *self.snapshot() = Some(state);
        Ok(())
    }

    /// Changes the state saved under the key with `f` and saves it, as [`set`](Self::set) does: it reads the state
    /// from the storage at this call, so a change another handle saved first is built on, not overwritten. A save
    /// another handle makes between that read and this write is lost; one it makes after `update` returns stands.
    /// The storage has no compare-and-set to close that gap. Returns `false`, doing nothing, when the conversation
    /// has no state, or when its state timed out during a long step: the expired record is removed and reads as none.
    pub async fn update(&self, f: impl FnOnce(&mut S) + Send) -> Result<bool> {
        let Some(mut state) = self.load().await? else {
            *self.snapshot() = None;
            return Ok(false);
        };
        f(&mut state);
        self.set(state).await?;
        Ok(true)
    }

    /// Ends the conversation: its state is removed, and the next update finds none.
    pub async fn clear(&self) -> Result<()> {
        self.storage.remove(&self.key).await?;
        *self.snapshot() = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Dialogue, DialogueKey, DialogueStorage};
    use crate::dialogue::DialogueMemoryStorage;

    #[tokio::test]
    async fn update_builds_on_a_state_another_handle_saved() {
        let storage = Arc::new(DialogueMemoryStorage::<u8>::new());
        let key = DialogueKey::new("other-handle", 1, 1);
        let step = Dialogue::open(storage.clone(), key.clone(), None).await.unwrap();
        step.set(1).await.unwrap();
        // Another handle, as a middleware gets through the router, saves a change while the step holds its snapshot.
        let other = Dialogue::open(storage.clone(), key.clone(), None).await.unwrap();
        other.set(2).await.unwrap();

        assert!(step.update(|s| *s += 1).await.unwrap());
        let saved = DialogueStorage::get(&*storage, &key).await.unwrap().map(|record| record.state);
        assert_eq!(saved, Some(3), "the step's update overwrote the other handle's change");
    }
}
