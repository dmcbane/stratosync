//! Base versions: what a text file looked like when last in sync.
use std::{path::PathBuf, sync::Arc};
use stratosync_core::{base_store::BaseStore, state::StateDb, types::Inode};
use tracing::{debug, error, warn};

/// Remember this content as the base for a later 3-way merge. If that fails
/// the old base must go too: merging against it would undo changes.
pub async fn remember(store: Arc<BaseStore>, db: Arc<StateDb>, mount_id: u32, inode: Inode, path: PathBuf) {
    let stored = match tokio::task::spawn_blocking(move || store.store_base(&path)).await {
        Ok(Ok(hash)) => db.set_base_hash(inode, mount_id, &hash, 0).await,
        Ok(Err(e))   => Err(e),
        Err(e)       => Err(e.into()),
    };
    match stored {
        Ok(()) => debug!(inode, "base version captured"),
        Err(e) => {
            warn!(inode, "no base version, so no automatic merge for this file: {e:#}");
            if let Err(e) = db.remove_base_hash(inode, mount_id).await {
                error!(inode, "an outdated base version is still recorded: {e:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stratosync_core::{state::NewFileEntry, types::{FileKind, SyncStatus, FUSE_ROOT_INODE}};

    #[tokio::test]
    async fn an_outdated_base_is_dropped_when_the_new_one_cannot_be_stored() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(StateDb::in_memory().unwrap());
        db.migrate().await.unwrap();
        let mid = db.upsert_mount("t", "mock:/", "/mnt/t", "/tmp/c", 1 << 30, 60).await.unwrap();
        db.insert_root(&NewFileEntry {
            mount_id: mid, parent: 0, name: "/".into(), remote_path: "/".into(), kind: FileKind::Directory,
            size: 0, mtime: std::time::SystemTime::now(), etag: None, status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        db.set_base_hash(FUSE_ROOT_INODE, mid, "old", 0).await.unwrap();
        let store = Arc::new(BaseStore::new(dir.path().join("bases")).unwrap());
        remember(store, Arc::clone(&db), mid, FUSE_ROOT_INODE, dir.path().join("missing")).await;
        assert_eq!(db.get_base_hash(FUSE_ROOT_INODE, mid).await.unwrap(), None);
    }
}
