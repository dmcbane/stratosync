//! Folder creation, deletes and renames in the cloud: recorded in the state
//! DB first, then carried out in order, with retries.
//!
//! These used to be fire-and-forget tasks racing the uploads. A delete could
//! land after the upload that replaced the file, a rename could run before
//! the file it renames had arrived, and one failure lost the operation.
//!
//! Ordering rule: two pieces of work that involve the same path, or a folder
//! and something inside it, never run at the same time. Operations run in
//! the order they were made, and an upload waits for every operation already
//! recorded on its path. Everything else runs in parallel.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use stratosync_core::{
    backend::Backend,
    state::{RemoteOp, StateDb},
    types::{FileEntry, FileKind, Inode, RemoteMetadata, SyncError, SyncStatus},
};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use super::upload_queue::{UploadQueue, UploadTrigger};

const MAX_PARALLEL: usize = 4;
/// How far ahead to look for work that isn't blocked by earlier work.
const WINDOW: usize = 200;
/// Attempts for errors that look permanent; about three hours.
const MAX_ATTEMPTS: u32 = 24;

/// Is it pointless to go on after this many failures?
fn gives_up(e: &SyncError, failures: u32) -> bool {
    match e {
        // Being offline for a week must not lose anything.
        e if e.is_retryable() => false,
        // Usually an expired login, which gets fixed. About a week.
        SyncError::PermissionDenied(_) => failures >= 1000,
        // Something in there we don't know about, so it has to stay. Ask
        // more than once: files deleted just before may still be listed.
        SyncError::Fatal(m) if m.to_lowercase().contains("not empty") => failures >= 3,
        _ => failures >= MAX_ATTEMPTS,
    }
}

/// Seconds to wait after the n-th failure: 3, 6, 12, ... up to 10 minutes.
pub fn backoff_secs(failures: u32) -> u64 {
    (3u64 << failures.saturating_sub(1).min(10)).min(600)
}

pub struct RemoteOps {
    mount_id: u32,
    db:       Arc<StateDb>,
    backend:  Arc<dyn Backend>,
    changed:  Notify,
    /// Held while a local rename is in progress; see `hold`.
    gate:     tokio::sync::Mutex<()>,
    /// Cloud path of every upload running now.
    uploads:  DashMap<Inode, String>,
}

/// Marks an upload as running until dropped, even if its task panics.
pub struct UploadGuard { ops: Arc<RemoteOps>, inode: Inode }

impl Drop for UploadGuard {
    fn drop(&mut self) {
        self.ops.uploads.remove(&self.inode);
        self.ops.changed.notify_one();
    }
}

impl RemoteOps {
    pub fn new(mount_id: u32, db: Arc<StateDb>, backend: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(Self { mount_id, db, backend, changed: Notify::new(), gate: Default::default(), uploads: DashMap::new() })
    }

    pub async fn push(&self, op: &str, path: &str, dest: Option<&str>) -> anyhow::Result<()> {
        self.db.push_remote_op(self.mount_id, op, path, dest).await?;
        self.changed.notify_one();
        Ok(())
    }

    /// Keep recorded operations from starting until the guard is dropped.
    pub async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> { self.gate.lock().await }

    pub fn is_uploading(&self, inode: Inode) -> bool { self.uploads.contains_key(&inode) }

    /// Is anything at or below this path being uploaded?
    pub fn uploading_in(&self, dir: &str) -> bool {
        self.uploads.iter().any(|u| u.value().strip_prefix(dir)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
    }

    /// Reserve a path for an upload. None if an earlier operation or another
    /// upload still has it. The reservation is made visible before checking
    /// for operations, and operations are recorded before checking for
    /// reservations, so one side always sees the other.
    pub async fn begin_upload(self: &Arc<Self>, inode: Inode, path: &str) -> anyhow::Result<Option<UploadGuard>> {
        if self.uploads.iter().any(|u| *u.key() == inode || u.value() == path) { return Ok(None); }
        self.uploads.insert(inode, path.to_owned());
        let guard = UploadGuard { ops: Arc::clone(self), inode };
        if self.db.has_pending_op(self.mount_id, path).await? { return Ok(None); }
        Ok(Some(guard))
    }

    /// Wait until the cloud reflects everything we did to this path.
    pub async fn settled(&self, path: &str, limit: Duration) -> anyhow::Result<bool> {
        let end = tokio::time::Instant::now() + limit;
        while self.db.has_pending_op(self.mount_id, path).await? {
            if tokio::time::Instant::now() >= end { return Ok(false); }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(true)
    }

    pub async fn run(self: Arc<Self>, queue: Arc<UploadQueue>) {
        let mut running: HashMap<i64, RemoteOp> = HashMap::new();
        let mut tasks: JoinSet<i64> = JoinSet::new();
        loop {
            let gate = self.gate.lock().await;
            let ops = match self.db.pending_remote_ops(self.mount_id, WINDOW).await {
                Ok(ops) => ops,
                Err(e) => { error!("reading pending cloud operations: {e}"); Vec::new() }
            };
            let mut next_due = None;
            for (i, op) in ops.iter().enumerate() {
                if running.len() >= MAX_PARALLEL { break; }
                if running.contains_key(&op.id) || ops[..i].iter().any(|earlier| earlier.overlaps(op)) { continue; }
                if op.wait_secs > 0 {
                    next_due = Some(next_due.map_or(op.wait_secs, |d: u64| d.min(op.wait_secs)));
                    continue;
                }
                if self.uploads.iter().any(|u| op.touches(u.value())) { continue; }
                running.insert(op.id, op.clone());
                let (me, op, queue) = (Arc::clone(&self), op.clone(), Arc::clone(&queue));
                tasks.spawn(async move { me.execute(&op, &queue).await; op.id });
            }
            drop(gate);
            let due = async {
                match next_due { Some(s) => tokio::time::sleep(Duration::from_secs(s)).await, None => std::future::pending().await }
            };
            tokio::select! {
                _ = self.changed.notified() => {}
                _ = due => {}
                Some(done) = tasks.join_next() => match done {
                    Ok(id) => { running.remove(&id); }
                    Err(e) => {
                        // Which one is unknown: let the others finish, then retry it.
                        error!("cloud operation task failed: {e}");
                        while tasks.join_next().await.is_some() {}
                        running.clear();
                    }
                },
            }
        }
    }

    async fn execute(&self, op: &RemoteOp, queue: &Arc<UploadQueue>) {
        let result = match (op.op.as_str(), op.dest.as_deref()) {
            ("mkdir", _)  => self.backend.mkdir(&op.path).await,
            ("delete", _) => ignore_missing(self.backend.delete(&op.path).await),
            ("rmdir", _)  => ignore_missing(self.backend.rmdir(&op.path).await),
            ("rename", Some(dest)) => self.rename(op, dest, queue).await,
            other => Err(SyncError::Fatal(format!("unknown cloud operation {other:?}"))),
        };
        let failures = op.attempt + 1;
        let recorded = match result {
            Ok(()) => {
                debug!(op = %op.op, path = %op.path, dest = ?op.dest, "cloud operation done");
                self.finish(op).await
            }
            Err(e) if gives_up(&e, failures) => {
                error!(op = %op.op, path = %op.path, "giving up after {failures} attempts: {e}");
                super::notification::send("stratosync: change not applied in the cloud",
                    &format!("Could not {} '{}': {e}", op.op, op.path));
                // Show what is really there again.
                match self.db.relist_parent(self.mount_id, &op.path).await {
                    Ok(()) => self.finish(op).await,
                    Err(e) => Err(e),
                }
            }
            Err(e) => {
                warn!(op = %op.op, path = %op.path, attempt = failures, "cloud operation failed, will retry: {e}");
                self.db.fail_queue_job(op.id, &e.to_string(), backoff_secs(failures)).await
            }
        };
        if let Err(e) = recorded { error!(op = %op.op, path = %op.path, "recording cloud operation result: {e}"); }
    }

    async fn finish(&self, op: &RemoteOp) -> anyhow::Result<()> {
        self.db.touch_local_change(self.mount_id, op.dest.as_deref().unwrap_or(&op.path)).await?;
        self.db.complete_queue_job(op.id).await
    }

    async fn rename(&self, op: &RemoteOp, dest: &str, queue: &Arc<UploadQueue>) -> Result<(), SyncError> {
        let missing = match self.backend.rename(&op.path, dest).await {
            Err(SyncError::NotFound(m)) => m,
            other => return other,
        };
        // An earlier attempt may have worked without us hearing back. But the
        // destination may also still be the file we are replacing.
        let row = self.db.get_by_remote_path(self.mount_id, dest).await?;
        let Some(row) = row else { return Ok(()) }; // moved on or deleted since
        if row.kind == FileKind::Directory {
            match self.backend.list(dest).await {
                Ok(_) => return Ok(()),
                Err(SyncError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        } else {
            match self.backend.stat(dest).await {
                Ok(there) if row.status == SyncStatus::Dirty => {
                    // Its upload replaces whatever is there, on purpose.
                    self.db.set_base_etag(self.mount_id, dest, there.etag.as_deref()).await?;
                    return Ok(());
                }
                Ok(there) if same_content(&row, &there) => return Ok(()),
                Ok(_) | Err(SyncError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        // The cloud may not list a fresh upload yet, so ask again first.
        if op.attempt < 2 { return Err(SyncError::NotFound(missing)); }
        // It never got there. Upload our copies under the new name instead.
        let lost = self.db.mark_dirty_at(self.mount_id, dest).await?;
        if !lost.is_empty() { info!(path = %dest, files = lost.len(), "original not in the cloud; uploading local copies"); }
        else {
            warn!(path = %dest, "renamed file is not in the cloud under either name");
            self.db.relist_parent(self.mount_id, dest).await?;
        }
        for inode in lost { queue.enqueue(UploadTrigger::Close { inode }).await; }
        Ok(())
    }
}

fn same_content(row: &FileEntry, there: &RemoteMetadata) -> bool {
    match (row.etag.as_deref(), there.etag.as_deref()) {
        (Some(a), Some(b)) if a == b => true,
        // The poller and rclone may use different kinds of checksum.
        (Some(a), Some(b)) if a.len() != b.len() => {
            let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).ok();
            row.size == there.size && secs(row.mtime) == secs(there.mtime)
        }
        _ => false,
    }
}

fn ignore_missing(r: Result<(), SyncError>) -> Result<(), SyncError> {
    match r { Err(SyncError::NotFound(_)) => Ok(()), r => r }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use stratosync_core::{
        backend::mock::MockBackend, base_store::BaseStore, config::SyncConfig,
        state::NewFileEntry,
    };

    struct Env { db: Arc<StateDb>, mock: MockBackend, ops: Arc<RemoteOps>, queue: Arc<UploadQueue>, mid: u32, root: Inode, _dir: tempfile::TempDir }

    async fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(StateDb::in_memory().unwrap());
        db.migrate().await.unwrap();
        let mid = db.upsert_mount("t", "mock:/", "/mnt/t", "/c", 1 << 30, 60).await.unwrap();
        let mock = MockBackend::default();
        let backend: Arc<dyn Backend> = Arc::new(mock.clone());
        let ops = RemoteOps::new(mid, Arc::clone(&db), Arc::clone(&backend));
        let hour = Duration::from_secs(3600);
        let queue = Arc::new(UploadQueue::new(
            mid, Arc::clone(&db), backend, Arc::new(BaseStore::new(dir.path().join("b")).unwrap()),
            Arc::new(SyncConfig::default()), hour, hour, 1, None, 0, Arc::clone(&ops), Arc::default(),
        ));
        let root = db.insert_root(&row(mid, 0, "/", FileKind::Directory, SyncStatus::Remote)).await.unwrap();
        Env { db, mock, ops, queue, mid, root, _dir: dir }
    }

    fn row(mount_id: u32, parent: Inode, path: &str, kind: FileKind, status: SyncStatus) -> NewFileEntry {
        let local = status != SyncStatus::Remote;
        NewFileEntry {
            mount_id, parent, name: path.into(), remote_path: path.into(), kind, size: 1,
            mtime: SystemTime::UNIX_EPOCH, etag: Some("e".into()), status,
            cache_path: local.then(|| PathBuf::from(format!("/c/{path}"))), cache_size: local.then_some(1),
        }
    }

    async fn pending(e: &Env) -> Vec<RemoteOp> { e.db.pending_remote_ops(e.mid, 100).await.unwrap() }

    async fn until_idle(e: &Env) {
        for _ in 0..100 {
            if pending(e).await.is_empty() { return; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("still pending: {:?}", pending(e).await);
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!([1, 2, 3, 8, 9, 50].map(backoff_secs), [3, 6, 12, 384, 600, 600]);
    }

    #[tokio::test]
    async fn uploads_and_operations_on_one_path_exclude_each_other() {
        let e = env().await;
        let upload = e.ops.begin_upload(1, "d/a").await.unwrap().expect("nothing in the way");
        assert!(e.ops.begin_upload(2, "d/a").await.unwrap().is_none(), "same path twice");
        assert!(e.ops.uploading_in("d") && !e.ops.uploading_in("d/ab"));

        e.mock.seed_file("d/a", b"x");
        e.ops.push("delete", "d/a", None).await.unwrap();
        assert!(e.ops.begin_upload(3, "d/a").await.unwrap().is_none(), "delete is pending");
        assert!(e.ops.begin_upload(4, "d/ab").await.unwrap().is_some(), "unrelated path");
        assert!(!e.ops.is_uploading(3), "a refused upload must not stay reserved");

        tokio::spawn(Arc::clone(&e.ops).run(Arc::clone(&e.queue)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(pending(&e).await.len(), 1, "must wait for the upload");
        drop(upload);
        until_idle(&e).await;
        assert!(e.ops.begin_upload(3, "d/a").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn failed_operation_stays_recorded_for_a_later_try() {
        let e = env().await;
        e.mock.fail_on("d");
        e.ops.push("delete", "d", None).await.unwrap();
        e.ops.execute(&pending(&e).await[0], &e.queue).await;
        let left = pending(&e).await;
        assert_eq!((left.len(), left[0].attempt), (1, 1));
        assert!(left[0].wait_secs > 0);
    }

    #[tokio::test]
    async fn rename_of_a_file_the_cloud_never_got_uploads_it_instead() {
        let e = env().await;
        let inode = e.db.insert_file(&row(e.mid, e.root, "new", FileKind::File, SyncStatus::Cached)).await.unwrap();
        e.ops.push("rename", "old", Some("new")).await.unwrap();
        let mut op = pending(&e).await.remove(0);
        op.attempt = 2; // earlier tries only ask again
        e.ops.execute(&op, &e.queue).await;
        assert!(pending(&e).await.is_empty());
        assert_eq!(e.db.get_by_inode(inode).await.unwrap().unwrap().status, SyncStatus::Dirty);
    }

    /// "Not found" for the source while the destination holds the file being
    /// replaced: the rename has not happened.
    #[tokio::test]
    async fn rename_does_not_take_the_old_destination_for_success() {
        let e = env().await;
        let mut r = row(e.mid, e.root, "doc", FileKind::File, SyncStatus::Cached);
        r.etag = Some("mock-11".into());
        r.size = 11;
        let inode = e.db.insert_file(&r).await.unwrap();
        e.mock.seed_file("doc", b"old");
        e.ops.push("rename", "doc.tmp", Some("doc")).await.unwrap();
        e.ops.execute(&pending(&e).await[0], &e.queue).await;
        assert_eq!(pending(&e).await.len(), 1, "must be tried again");
        let mut op = pending(&e).await.remove(0);
        op.attempt = 2;
        e.ops.execute(&op, &e.queue).await;
        assert_eq!(e.db.get_by_inode(inode).await.unwrap().unwrap().status, SyncStatus::Dirty);
    }

    #[tokio::test]
    async fn temporary_failures_never_expire() {
        let e = env().await;
        e.mock.fail_on("d");
        e.ops.push("delete", "d", None).await.unwrap();
        let mut op = pending(&e).await.remove(0);
        op.attempt = 5000;
        e.ops.execute(&op, &e.queue).await;
        assert_eq!(pending(&e).await.len(), 1);
    }

    #[test]
    fn a_folder_that_is_not_empty_is_given_up_quickly() {
        let not_empty = SyncError::Fatal("Rmdir: directory not empty".into());
        assert!(!gives_up(&not_empty, 2) && gives_up(&not_empty, 3));
        assert!(!gives_up(&SyncError::Fatal("odd".into()), 3) && gives_up(&SyncError::Fatal("odd".into()), 24));
        assert!(!gives_up(&SyncError::PermissionDenied("login expired".into()), 100));
    }
}
