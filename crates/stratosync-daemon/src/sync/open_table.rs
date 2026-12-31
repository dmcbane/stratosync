//! Which files programs have open right now, and a lock per file.
//!
//! Uploads wait for writers to finish, and eviction leaves open files alone.
//! The lock covers the short steps that swap a file's local content, so a
//! finished download can't overwrite bytes a program just wrote.
use std::sync::Arc;

use dashmap::DashMap;
use stratosync_core::types::Inode;
use tokio::sync::{Mutex, OwnedMutexGuard};

#[derive(Default)]
struct Handles { total: usize, writers: usize }

#[derive(Default)]
pub struct OpenTable {
    handles: DashMap<Inode, Handles>,
    locks:   DashMap<Inode, Arc<Mutex<()>>>,
}

impl OpenTable {
    /// Hold only for local work, never across a cloud call.
    pub async fn lock(&self, inode: Inode) -> OwnedMutexGuard<()> {
        let lock = Arc::clone(&self.locks.entry(inode).or_default());
        lock.lock_owned().await
    }

    pub fn opened(&self, inode: Inode, writer: bool) {
        let mut h = self.handles.entry(inode).or_default();
        h.total += 1;
        h.writers += usize::from(writer);
    }

    pub fn closed(&self, inode: Inode, writer: bool) {
        self.handles.remove_if_mut(&inode, |_, h| {
            h.total = h.total.saturating_sub(1);
            h.writers = h.writers.saturating_sub(usize::from(writer));
            h.total == 0
        });
    }

    pub fn is_open(&self, inode: Inode) -> bool { self.handles.contains_key(&inode) }

    pub fn has_writer(&self, inode: Inode) -> bool {
        self.handles.get(&inode).is_some_and(|h| h.writers > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_handles_and_writers() {
        let t = OpenTable::default();
        t.opened(1, true);
        t.opened(1, false);
        assert!(t.is_open(1) && t.has_writer(1));
        t.closed(1, true);
        assert!(t.is_open(1) && !t.has_writer(1));
        t.closed(1, false);
        assert!(!t.is_open(1));
        t.closed(1, false); // a stray close must not underflow
        assert!(!t.is_open(1) && !t.has_writer(1));
    }
}
