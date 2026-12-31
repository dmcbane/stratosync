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
