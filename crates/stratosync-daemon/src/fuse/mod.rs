#![allow(unused_imports, unused_variables, dead_code)]
/// FUSE filesystem implementation — Phase 1 (read) + Phase 2 (write).
/// See docs/architecture/02-fuse-layer.md for design details.
pub mod header_cache;
pub mod write_ops;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::AtomicU64;
use std::time::SystemTime;

use anyhow::Context;
use dashmap::DashMap;
use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    ReplyXattr, Request,
};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
#[allow(unused_imports)]
use tracing::{debug, error, warn};

use stratosync_core::{
    backend::Backend, base_store::BaseStore,
    config::{FuseConfig, SyncConfig, TransferWindow},
    ipc::ActiveHydration,
    state::{NewFileEntry, StateDb}, types::*, GlobSet,
};
use crate::sync::{upload_queue::{UploadQueue, UploadTrigger}, OpenTable, RemoteOps};

/// Callers blocked on an in-progress hydration, keyed by inode. Each is
/// woken with the hydration's outcome (an errno on failure).
pub type HydrationWaiters =
    Arc<DashMap<Inode, Vec<oneshot::Sender<Result<(), libc::c_int>>>>>;

/// In-memory bookkeeping for the dashboard's in-flight hydrations panel.
///
/// Mirrors the upload queue's approach (`upload_queue::run_loop`):
/// `in_flight` holds the current `ActiveHydration` row for inodes that
/// are downloading right now; `first_started` and `attempts` survive
/// across the natural retry pattern (do_hydrate fails → DB row reverts
/// to Remote → next FUSE open() re-enters → attempt counter goes up).
/// All three maps are cleared on terminal exit (success, fatal error,
/// or stale-path prune); only `in_flight` is cleared on a retryable
/// failure so the dashboard can show "attempt#3, first-seen 12 minutes
/// ago" until the file is finally cached.
///
/// `Default` is the empty tracker — fine for unit tests that don't care
/// about progress observability.
#[derive(Clone, Default)]
pub struct HydrationTracker {
    pub in_flight:     Arc<DashMap<Inode, ActiveHydration>>,
    pub first_started: Arc<DashMap<Inode, i64>>,
    pub attempts:      Arc<DashMap<Inode, u32>>,
    /// Where each running download is being written. Downloads are written
    /// front to back, so readers can use the part that has arrived.
    pub partials: Arc<DashMap<Inode, PathBuf>>,
}

impl HydrationTracker {
    pub fn new() -> Self { Self::default() }

    /// Snapshot the in-flight rows for the dashboard. Cheap (clones
    /// `ActiveHydration`s out of the DashMap, no locks held across the
    /// IPC encode).
    pub fn snapshot(&self) -> Vec<ActiveHydration> {
        self.in_flight.iter().map(|r| r.value().clone()).collect()
    }
}

/// Unix-epoch seconds, used by the hydration tracker for `started_at_unix`
/// and `first_started_unix`.
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct OpenFile {
    pub inode:  Inode,
    pub writer: bool,
    /// Local content, once there is any. Holding it open means eviction,
    /// deletion or renaming can't pull the file out from under a reader.
    pub file:   Option<Arc<std::fs::File>>,
}

// Extended attributes exposed as read-only metadata.
const XATTR_STATUS: &[u8]      = b"user.stratosync.status";
const XATTR_ETAG: &[u8]        = b"user.stratosync.etag";
const XATTR_REMOTE_PATH: &[u8] = b"user.stratosync.remote_path";

pub struct StratoFs {
    pub mount_id:          u32,
    pub mount_name:        String,
    pub db:                Arc<StateDb>,
    pub backend:           Arc<dyn Backend>,
    pub base_store:        Arc<BaseStore>,
    pub sync_config:       Arc<SyncConfig>,
    pub cache_dir:         PathBuf,
    pub cfg:               FuseConfig,
    pub rt:                Handle,
    pub open_files:        Arc<DashMap<u64, OpenFile>>,
    pub next_fh:           Arc<AtomicU64>,
    pub hydrator:          Hydrator,
    pub ops:               Arc<RemoteOps>,
    /// Bandwidth schedule gating background prefetch (see
    /// `transfer_window` config). User-initiated `open()` always
    /// proceeds — the gate only suppresses the speculative prefetch
    /// work, mirroring how `fsync` always bypasses the upload-side
    /// window. `None` means no gating.
    pub download_window:   Option<TransferWindow>,
    pub upload_queue:      Arc<UploadQueue>,
    pub ignore:            Arc<GlobSet>,
    /// Kernel-cache invalidator. Populated once `Session::new` is built —
    /// before that the slot is empty and any invalidation is a no-op (the
    /// kernel hasn't cached anything yet anyway). Used after directory
    /// mutations (mkdir/create/unlink/rmdir/rename) so KIO/Dolphin's
    /// readdir cache for the parent gets dropped and the new entry shows
    /// up without the user navigating away and back.
    pub notifier:          Arc<OnceLock<fuser::Notifier>>,
    /// Inodes that currently have a header prefetch (or opportunistic
    /// cache write) in flight. Lets concurrent reads / prefetch passes
    /// dedupe — without this, 11 simultaneous KIO sniffs on the same
    /// file each spawn their own range download, and the prefetch pass
    /// piles on top.
    pub prefetch_inflight: Arc<DashMap<Inode, ()>>,
    /// Daemon-wide cap on concurrent header pre-fetches. Without a
    /// shared semaphore, every readdir spawns its own task pool and a
    /// busy file manager (Dolphin tree view + breadcrumb panel) can
    /// kick off hundreds of concurrent rclone-cat invocations at once.
    pub prefetch_sem:      Arc<tokio::sync::Semaphore>,
    /// Inode of the directory whose prefetch we currently care about.
    /// Updated on every readdir; pre-fetch tasks check it after waking
    /// from the semaphore and bail out if the user has navigated to a
    /// different directory in the meantime. Without this, KIO walking
    /// 30 dirs through its tree-view + breadcrumb panel queues
    /// hundreds of headers, and the user's actual target lands at the
    /// back of that queue — minutes after they've right-clicked.
    pub prefetch_focus_dir: Arc<std::sync::atomic::AtomicU64>,
}

impl StratoFs {
    /// Drop the kernel's cached data for `parent_inode` so the next readdir
    /// request comes back to us and reflects DB changes we just made.
    /// Errors are logged but never surfaced — invalidation is a hint, not
    /// a correctness boundary.
    fn invalidate_dir_cache(&self, parent_inode: Inode) {
        let Some(n) = self.notifier.get() else { return };
        if let Err(e) = n.inval_inode(parent_inode, 0, 0) {
            // ENOENT means the kernel had nothing cached for this inode,
            // which is fine; other errors are worth a debug log.
            debug!(parent_inode, "inval_inode: {e}");
        }
    }
}

fn entry_to_attr(e: &FileEntry) -> FileAttr {
    let kind = match e.kind {
        FileKind::Directory => FileType::Directory,
        FileKind::Symlink   => FileType::Symlink,
        FileKind::File      => FileType::RegularFile,
    };
    // The local size counts only while the local content does: an outdated
    // copy must not cut off (or pad) the newer version in the cloud.
    let size = match e.cache_size {
        Some(local) if e.kind == FileKind::File && e.status.has_local_data() => local,
        _ => e.size,
    };
    let mtime = e.mtime;
    FileAttr {
        ino: e.inode, size, blocks: size.div_ceil(512),
        atime: mtime, mtime, ctime: mtime, crtime: mtime, kind,
        perm: if e.kind == FileKind::Directory { 0o755 } else { 0o644 },
        nlink: 1,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0, blksize: 4096, flags: 0,
    }
}

/// Host-filesystem stats reported back to the kernel for `statfs(2)`.
/// Returned in the units fuser's `ReplyStatfs::statfs` expects.
///
/// Without this, fuser's default `statfs` returns zeros for every block
/// and inode count — and Dolphin's KIO copy-job pre-flights free space
/// via `statvfs(2)` and refuses to paste with "not enough room on the
/// device." Nautilus and `cp` skip the pre-flight, which is why the
/// symptom is Dolphin-specific.
#[derive(Debug)]
pub struct StatfsTotals {
    pub blocks:  u64,
    pub bfree:   u64,
    pub bavail:  u64,
    pub files:   u64,
    pub ffree:   u64,
    pub bsize:   u32,
    pub namelen: u32,
    pub frsize:  u32,
}

pub fn host_statfs(path: &std::path::Path) -> std::io::Result<StatfsTotals> {
    use std::ffi::CString;
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut buf) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(StatfsTotals {
        blocks:  buf.f_blocks  as u64,
        bfree:   buf.f_bfree   as u64,
        bavail:  buf.f_bavail  as u64,
        files:   buf.f_files   as u64,
        ffree:   buf.f_ffree   as u64,
        bsize:   buf.f_bsize   as u32,
        namelen: buf.f_namemax as u32,
        frsize:  buf.f_frsize  as u32,
    })
}

fn errno(e: &SyncError) -> libc::c_int {
    match e {
        SyncError::NotFound(_)         => libc::ENOENT,
        SyncError::PermissionDenied(_) => libc::EACCES,
        SyncError::QuotaExceeded       => libc::ENOSPC,
        SyncError::Network(_)          => libc::EHOSTUNREACH,
        SyncError::Transient(_)        => libc::EAGAIN,
        SyncError::Conflict { .. }     => libc::EEXIST,
        SyncError::NotSupported        => libc::ENOTSUP,
        SyncError::Io(io)              => io.raw_os_error().unwrap_or(libc::EIO),
        _                              => libc::EIO,
    }
}

/// Downloads files into the local cache, one download per file at a time.
#[derive(Clone)]
pub struct Hydrator {
    pub db:          Arc<StateDb>,
    pub backend:     Arc<dyn Backend>,
    pub cache_dir:   PathBuf,
    pub waiters:     HydrationWaiters,
    pub tracker:     HydrationTracker,
    pub base_store:  Arc<BaseStore>,
    pub sync_config: Arc<SyncConfig>,
    pub open:        Arc<OpenTable>,
    /// Caps parallel downloads (`max_hydration_concurrent`).
    pub slots:       Arc<tokio::sync::Semaphore>,
    /// First pause between tries of a failed download; doubles each time.
    pub retry_pause: std::time::Duration,
    pub kernel: KernelCache,
}

/// Tries per download for temporary failures.
const DOWNLOAD_TRIES: u32 = 5;

/// Lets the poller tell the kernel what is outdated, while mounted.
#[derive(Clone, Default)]
pub struct KernelCache(Arc<std::sync::RwLock<Option<fuser::Notifier>>>);

impl KernelCache {
    fn set(&self, n: Option<fuser::Notifier>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = n;
    }

    /// Blocks until the kernel has done it, so never call it from a FUSE
    /// callback: the kernel may be waiting for that one.
    pub fn forget(&self, stale: Vec<crate::sync::poller::Stale>) {
        let Some(n) = self.0.read().unwrap_or_else(|e| e.into_inner()).clone() else { return };
        for (inode, name) in stale {
            let r = match &name {
                Some(name) => n.inval_entry(inode, OsStr::new(name)),
                None       => n.inval_inode(inode, 0, 0),
            };
            // Not found: the kernel had not cached it.
            if let Err(e) = r.or_else(|e| if e.raw_os_error() == Some(libc::ENOENT) { Ok(()) } else { Err(e) }) {
                warn!(inode, ?name, "the kernel may show outdated content for a while: {e}");
            }
        }
    }
}

impl Hydrator {
    /// Start downloading in the background, unless that is already under
    /// way or not needed.
    pub async fn start(&self, inode: Inode) -> Result<(), SyncError> {
        if self.db.claim_hydration(inode).await? {
            let me = self.clone();
            tokio::spawn(async move {
                match me.db.get_by_inode(inode).await {
                    Ok(Some(entry)) => { let _ = do_hydrate(&me, &entry).await; }
                    Ok(None) => {}
                    Err(e) => error!(inode, "download not started: {e}"),
                }
            });
        }
        Ok(())
    }

    /// Wait until the whole file is available locally. There is no time
    /// limit: the download itself gives up when it stops making progress.
    pub async fn ensure_local(&self, inode: Inode) -> Result<(), SyncError> {
        loop {
            let (tx, rx) = oneshot::channel();
            self.waiters.entry(inode).or_default().push(tx);
            // Look only after registering, so a finish can't be missed.
            let entry = self.db.get_by_inode(inode).await?
                .ok_or_else(|| SyncError::NotFound(format!("inode {inode}")))?;
            if entry.status.has_local_data() { return Ok(()); }
            if entry.status.needs_hydration() { self.start(inode).await?; }
            match tokio::time::timeout(std::time::Duration::from_secs(10), rx).await {
                Ok(Ok(Err(e))) => return Err(SyncError::Transient(format!("download failed: errno {e}"))),
                Ok(_)  => {}
                Err(_) => self.recover_orphan(inode).await?,
            }
        }
    }

    /// A row that says "downloading" with no download behind it would be
    /// stuck for good; put it back.
    async fn recover_orphan(&self, inode: Inode) -> Result<(), SyncError> {
        if !self.tracker.in_flight.contains_key(&inode) {
            self.db.release_hydration(inode).await?;
        }
        Ok(())
    }

    /// Bytes from a running download, if they have arrived. Otherwise how
    /// many bytes there are so far.
    async fn read_partial(&self, inode: Inode, offset: u64, len: usize) -> Result<Vec<u8>, u64> {
        use std::os::unix::fs::FileExt;
        let Some(base) = self.tracker.partials.get(&inode).map(|p| p.clone()) else { return Err(0) };
        write_ops::blocking(move || {
            // Newer rclone versions add a suffix while downloading.
            let prefix = base.file_name().unwrap_or_default().to_owned();
            let entries = std::fs::read_dir(base.parent().unwrap_or(&base))?.collect::<std::io::Result<Vec<_>>>()?;
            let path = entries.iter()
                .find(|e| e.file_name().as_bytes().starts_with(prefix.as_bytes()))
                .map(|e| e.path()).ok_or(std::io::ErrorKind::NotFound)?;
            let file = std::fs::File::open(path)?;
            let have = file.metadata()?.len();
            if have < offset + len as u64 { return Ok(Err(have)); }
            let mut buf = vec![0; len];
            file.read_exact_at(&mut buf, offset)?;
            Ok(Ok(buf))
        }).await.unwrap_or(Err(0))
    }
}

/// Carry out a download the caller has claimed (`claim_hydration`).
async fn do_hydrate(h: &Hydrator, entry: &FileEntry) -> Result<(), SyncError> {
    let Hydrator { db, backend, cache_dir, waiters, tracker, base_store, sync_config, .. } = h;
    // Use inode + random suffix for temp files to prevent symlink races
    let rand: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
        .subsec_nanos() as u64;
    let tmp_path   = cache_dir.join(".meta").join("partial")
                              .join(format!("{}.{:x}.tmp", entry.inode, rand));

    // Register this hydration in the in-flight tracker before kicking
    // off the download. `first_started` is preserved across retryable
    // failures (the row may transit Remote → Hydrating → Remote → …
    // multiple times before finally caching) so the dashboard can show
    // "first-seen 40m" while the current attempt elapsed shows "37s."
    let now = now_unix();
    let first_started = *tracker.first_started.entry(entry.inode).or_insert(now);
    let attempt = {
        let mut e = tracker.attempts.entry(entry.inode).or_insert(0);
        *e += 1;
        *e
    };
    tracker.in_flight.insert(entry.inode, ActiveHydration {
        inode:           entry.inode,
        path:            entry.remote_path.clone(),
        size_bytes:      entry.size,
        started_at_unix: now,
        first_started_unix: first_started,
        attempt,
        bytes_downloaded: None,
    });

    tracker.partials.insert(entry.inode, tmp_path.clone());

    // Spawn a forwarder that pumps backend-reported byte progress into
    // the in-flight DashMap row. The channel is small (rclone fires at
    // most once per second) and bounded so a slow consumer can never
    // backpressure the download. When the download ends the sender side
    // closes; the task exits naturally.
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<u64>(8);
    let progress_inflight = Arc::clone(&tracker.in_flight);
    let progress_inode    = entry.inode;
    let progress_task = tokio::spawn(async move {
        while let Some(bytes) = progress_rx.recv().await {
            if let Some(mut row) = progress_inflight.get_mut(&progress_inode) {
                row.bytes_downloaded = Some(bytes);
            }
        }
    });

    let result: Result<(), SyncError> = async {
        let _slot = h.slots.acquire().await.map_err(|e| SyncError::Fatal(e.to_string()))?;
        let mut pause = h.retry_pause;
        for attempt in 1.. {
            // The file may have been renamed since; ask for its current path
            // once the cloud has caught up with that.
            let Some(now) = db.get_by_inode(entry.inode).await? else { return Ok(()) };
            if db.has_pending_op(entry.mount_id, &now.remote_path).await? && attempt < 200 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                continue;
            }
            match backend.download_with_progress(&now.remote_path, &tmp_path, progress_tx.clone()).await {
                Ok(()) => break,
                Err(e) if e.is_retryable() && attempt < DOWNLOAD_TRIES => {
                    warn!(inode = entry.inode, attempt, "download failed, trying again: {e}");
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
                Err(e) => return Err(e),
            }
        }

        let _lock = h.open.lock(entry.inode).await;
        let row = db.get_by_inode(entry.inode).await?;
        let Some(row) = row.filter(|r| r.status.is_hydrating()) else {
            // Deleted or overwritten locally meanwhile: that wins.
            debug!(inode = entry.inode, "download no longer wanted");
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Ok(());
        };
        let cache_path = write_ops::pick_cache_path(
            db, row.mount_id, cache_dir, &row.remote_path, Some(row.inode)).await
            .map_err(|e| SyncError::Fatal(format!("unsafe cache path: errno {e}")))?;
        if let Some(p) = cache_path.parent() {
            tokio::fs::create_dir_all(p).await.map_err(SyncError::Io)?;
        }
        tokio::fs::rename(&tmp_path, &cache_path).await.map_err(SyncError::Io)?;
        let meta = tokio::fs::metadata(&cache_path).await.map_err(SyncError::Io)?;
        db.finish_hydration(entry.inode, &cache_path, meta.len(), entry.etag.as_deref()).await?;
        if let Some(old) = row.cache_path.filter(|p| *p != cache_path) {
            if let Err(e) = tokio::fs::remove_file(&old).await {
                if e.kind() != std::io::ErrorKind::NotFound { warn!(?old, "removing the old local copy: {e}"); }
            }
        }
        drop(_lock);

        // Snapshot base version for 3-way merge (best-effort, non-blocking)
        let max_size = sync_config.base_max_file_size_bytes().unwrap_or(10 * 1024 * 1024);
        let text_exts = sync_config.text_extensions.clone();
        if BaseStore::is_text_mergeable(&cache_path, meta.len(), max_size, &text_exts) {
            tokio::spawn(crate::sync::base::remember(
                Arc::clone(base_store), Arc::clone(db), entry.mount_id, entry.inode, cache_path.clone()));
        }

        debug!(inode = entry.inode, "hydrated");
        Ok(())
    }.await;

    // Self-healing: if download failed with NotFound, the row may be
    // stale. Verify with a one-shot stat — if the path is genuinely
    // gone, drop the row so reads stop looping forever and the next
    // lookup repopulates from a fresh listing. We only act on NotFound
    // (not Transient/Network) because:
    //   1. NotFound is unambiguous — the backend looked and the path
    //      isn't there. Other errors might recover on retry.
    //   2. Pruning on a transient glitch would wipe a user's metadata
    //      row mid-edit; keeping it lets retries succeed.
    // The trigger for this is OneDrive delta (and similar) emitting
    // Modified-with-new-path for renames without a paired Deleted-old-
    // path event. The old row sits in the DB pointing at a path the
    // remote no longer recognizes; without this verification the
    // user's `cp` retried EAGAIN forever.
    let mut stale_path_pruned = false;
    let result = match result {
        Ok(()) => Ok(()),
        Err(SyncError::NotFound(orig_msg)) => {
            match backend.stat(&entry.remote_path).await {
                Err(SyncError::NotFound(_)) => {
                    // Confirmed: the path is gone from the remote.
                    // Delete the row so subsequent reads fail with
                    // ENOENT (not EAGAIN) and the kernel-level
                    // lookup re-fetches.
                    //
                    // Distinguish two cases for soak telemetry:
                    //  - NULL item_id: a pre-v0.13 row hitting the
                    //    band-aid for the first time. Expected and
                    //    declining over time as legacy rows get
                    //    pruned (or, when stat succeeds, backfilled).
                    //  - Known item_id: the id-aware upsert path
                    //    *should* have caught any rename for this
                    //    item; pruning here means a delta event was
                    //    missed somewhere. Worth investigating —
                    //    log louder.
                    let had_id = db.get_item_id(entry.inode).await.unwrap_or_else(|e| {
                        warn!(inode = entry.inode, "reading item id: {e:#}");
                        None
                    });
                    if had_id.is_some() {
                        warn!(
                            inode  = entry.inode,
                            path   = %entry.remote_path,
                            item_id = ?had_id,
                            "stale DB row WITH known item_id pruned — \
                             id-aware upsert may have missed a delta event",
                        );
                    } else {
                        warn!(
                            inode = entry.inode,
                            path  = %entry.remote_path,
                            "stale DB row (legacy null-id) — pruning; \
                             this is expected and tapers as IDs backfill",
                        );
                    }
                    if let Err(e) = db.delete_entry(entry.inode).await {
                        warn!(inode = entry.inode, "failed to prune stale entry: {e}");
                    } else {
                        stale_path_pruned = true;
                    }
                    Err(SyncError::NotFound(format!(
                        "{} (path: {})", orig_msg, entry.remote_path,
                    )))
                }
                Ok(meta) => {
                    // stat succeeded — the row is *not* stale; treat
                    // the original failure as transient and let a
                    // retry sort it out. While we have the stat result
                    // in hand, lazily backfill `remote_item_id` if
                    // the row didn't already have one. This is how
                    // pre-v0.13 rows graduate into the id-aware
                    // upsert path: any time the band-aid fires for
                    // them, they pick up an ID for free, and the
                    // *next* rename event for that item gets handled
                    // in place by milestone 1's upsert. Without this,
                    // legacy rows would loop through the band-aid on
                    // every rename forever.
                    if let Some(id) = meta.item_id.as_deref() {
                        if let Err(e) = db.set_item_id_if_absent(entry.inode, id).await {
                            debug!(inode = entry.inode, "lazy item_id backfill: {e}");
                        }
                    }
                    Err(SyncError::NotFound(format!(
                        "{} (path: {})", orig_msg, entry.remote_path,
                    )))
                }
                // Can't tell. Saying "not found" would be a guess.
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };

    match &result {
        Ok(()) => {
            if let Err(e) = db.record_hydration_success(entry.mount_id).await {
                warn!(mount_id = entry.mount_id, "record_hydration_success: {e}");
            }
        }
        Err(err) => {
            // Roll back the Hydrating status so a future open() retries.
            // Skip the rollback when we just deleted the row — the row no
            // longer exists, so set_status would silently affect zero rows
            // (harmless but misleading in logs). reset_hydrating on
            // daemon restart handles any inode left stuck.
            if !stale_path_pruned {
                if let Err(e) = db.release_hydration(entry.inode).await {
                    warn!(inode = entry.inode, "failed to reset status after hydration error: {e}");
                }
            }
            warn!(inode = entry.inode, path = %entry.remote_path, "download failed: {err}");
            // Surface the failure for the dashboard / tray. Best-effort:
            // if the write fails, we'd rather lose a health update than
            // mask the underlying error from the read path.
            if let Err(e) = db
                .record_hydration_failure(entry.mount_id, &err.to_string())
                .await
            {
                warn!(mount_id = entry.mount_id, "record_hydration_failure: {e}");
            }
            // Clean up partial download. ENOENT is expected if the download
            // failed before creating the file.
            if let Err(e) = tokio::fs::remove_file(&tmp_path).await {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!(inode = entry.inode, ?tmp_path, "failed to remove partial download: {e}");
                }
            }
        }
    }

    // Drain the in-flight tracker. The progress channel was dropped by
    // download_with_progress when its scope ended; aborting the
    // forwarder explicitly is belt-and-suspenders. Always remove the
    // in-flight row (the download is no longer in progress); only clear
    // first_started + attempts on terminal exits so the next FUSE
    // retry can show a rising attempt counter.
    //
    // Defer the retryable/terminal decision to `SyncError::is_retryable`
    // so the upload queue and the hydration tracker stay in lockstep
    // if the predicate ever changes. The one carve-out is `NotFound`:
    // is_retryable() returns false for it (sensibly — most "not found"
    // errors won't recover on retry), but our stale-path self-heal
    // already distinguishes "row pruned" from "stat said it's still
    // there" via `stale_path_pruned`. When the row was *not* pruned
    // we keep first_started/attempts so the next retry shows a rising
    // attempt count, matching the spirit of the rule.
    progress_task.abort();
    tracker.in_flight.remove(&entry.inode);
    tracker.partials.remove(&entry.inode);
    let terminal = match &result {
        Ok(())                      => true,
        Err(SyncError::NotFound(_)) => stale_path_pruned,
        Err(e)                      => !e.is_retryable(),
    };
    if terminal {
        tracker.first_started.remove(&entry.inode);
        tracker.attempts.remove(&entry.inode);
    }

    if let Some((_, senders)) = waiters.remove(&entry.inode) {
        // Receiver dropped = waiter timed out or was cancelled; that's fine.
        for tx in senders { let _ = tx.send(result.as_ref().map(|_| ()).map_err(|_| libc::EIO)); }
    }
    result
}

async fn populate_directory(
    db: &Arc<StateDb>, backend: &Arc<dyn Backend>, ops: &RemoteOps, mid: u32, dir: &FileEntry,
) -> Result<(), anyhow::Error> {
    // A folder just renamed here has its new name in the cloud only once
    // that rename has run.
    if !ops.settled(&dir.remote_path, std::time::Duration::from_secs(30)).await? {
        anyhow::bail!("{:?} still has changes waiting for the cloud", dir.remote_path);
    }
    debug!(inode = dir.inode, path = %dir.remote_path, "populating directory");
    match list_into_db(db, backend, mid, dir).await {
        Ok(()) => {}
        // Exists here (e.g. just created) but the cloud doesn't list it
        // yet: empty as far as we know. Other failures are not "empty".
        Err(SyncError::NotFound(e)) if !dir.status.needs_hydration() => {
            debug!(inode = dir.inode, "local folder not in the cloud yet: {e}");
            db.mark_dir_listed(dir.inode).await?;
            return Ok(());
        }
        Err(e) => return Err(anyhow::anyhow!("list {:?}: {e}", dir.remote_path)),
    }

    // Prefetch: populate child directories in the background so the next
    // cd/ls into a subdirectory is instant (one level of lookahead).
    spawn_prefetch_child_dirs(Arc::clone(db), Arc::clone(backend), mid, dir.inode);

    Ok(())
}

/// List one folder in the cloud and store the result.
async fn list_into_db(
    db: &StateDb, backend: &Arc<dyn Backend>, mid: u32, dir: &FileEntry,
) -> Result<(), SyncError> {
    let listed_at = now_unix();
    // Before and after: something deleted while the listing ran may still
    // be in it, and its delete may have finished by the time it returns.
    let mut deleted = db.active_tombstones(mid).await?;
    let children = backend.list(&dir.remote_path).await?;
    deleted.extend(db.active_tombstones(mid).await?);

    let mut ids = Vec::new();
    let entries: Vec<_> = children.into_iter().filter_map(|c| {
        if c.name.contains('/') || crate::sync::poller::unsafe_path(&c.name) {
            warn!(name = %c.name, "skipping entry with unsafe filename");
            return None;
        }
        let path = write_ops::join_remote(&dir.remote_path, &c.name);
        if deleted.iter().any(|t| path.strip_prefix(t.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/'))) {
            return None;
        }
        let kind = if c.is_dir { FileKind::Directory } else { FileKind::File };
        if let Some(id) = c.item_id { ids.push((path.clone(), id)); }
        Some((c.name, path, kind, c.size, c.mtime, c.etag))
    }).collect();
    db.store_dir_listing(mid, dir, &entries, listed_at).await?;
    db.set_item_ids(mid, &ids).await?;
    debug!(inode = dir.inode, count = entries.len(), "directory populated");
    Ok(())
}

fn spawn_prefetch_child_dirs(
    db: Arc<StateDb>, backend: Arc<dyn Backend>, mid: u32, parent_inode: Inode,
) {
    tokio::spawn(async move {
        let children = match db.list_children(mid, parent_inode).await {
            Ok(c) => c,
            Err(e) => { warn!(parent_inode, "prefetch: {e:#}"); return; }
        };
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        for child in children {
            if child.kind != FileKind::Directory || child.dir_listed.is_some() {
                continue;
            }
            let db = Arc::clone(&db);
            let backend = Arc::clone(&backend);
            let sem = Arc::clone(&sem);
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire().await else { return };
                if let Err(e) = list_into_db(&db, &backend, mid, &child).await {
                    debug!(inode = child.inode, "prefetch list failed: {e}");
                }
            });
        }
    });
}

/// Background-prefetch small files after a directory listing.
/// Files under the configured `prefetch_threshold` are hydrated in the
/// background so they're cached before the user opens them.
fn spawn_prefetch_small_files(
    hydrator: Hydrator, mid: u32, parent_inode: Inode,
    download_window: Option<TransferWindow>,
) {
    let threshold = hydrator.sync_config.prefetch_threshold_bytes();
    if threshold == 0 { return; }
    // Bandwidth window: prefetch is speculative — if the user has
    // configured a download window and we're outside it, skip the
    // background work entirely. User-initiated `open()` is unaffected
    // (it routes through `hydrate_if_needed`, not this function).
    if let Some(w) = download_window {
        if !w.is_open_now() {
            debug!("prefetch (small files) skipped: download window closed");
            return;
        }
    }

    tokio::spawn(async move {
        let children = match hydrator.db.list_children(mid, parent_inode).await {
            Ok(c) => c,
            Err(e) => { warn!(parent_inode, "prefetch: {e:#}"); return; }
        };
        let sem = Arc::new(tokio::sync::Semaphore::new(2));

        for child in children {
            if child.kind != FileKind::File { continue; }
            if !child.status.needs_hydration() { continue; }
            if child.size > threshold { continue; }

            let hydrator = hydrator.clone();
            let sem = Arc::clone(&sem);
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire().await else { return };
                match hydrator.db.claim_hydration(child.inode).await {
                    Ok(true)  => { let _ = do_hydrate(&hydrator, &child).await; }
                    Ok(false) => {}
                    Err(e)    => warn!(inode = child.inode, "prefetch: {e}"),
                }
            });
        }
    });
}

/// Background-prefetch the first N bytes of files in this directory
/// that are over `prefetch_threshold` (so the small-file pass won't
/// hydrate them in full). Without this, the first right-click on a
/// directory of large media files blocks the file-manager UI for a
/// few seconds per file while KIO sniffs MIME / builds thumbnails.
///
/// Skips any inode that already has a header on disk OR is currently
/// being fetched (tracked in `inflight`). The dedupe prevents the
/// runaway cat-storm we saw when Dolphin readdirs walked through every
/// dir in its tree-view + breadcrumb panel and each one re-spawned
/// prefetches for the same files.
fn spawn_prefetch_headers(
    db: Arc<StateDb>, backend: Arc<dyn Backend>, mid: u32, parent_inode: Inode,
    cache_dir: PathBuf, sync_config: Arc<SyncConfig>,
    inflight: Arc<DashMap<Inode, ()>>,
    sem: Arc<tokio::sync::Semaphore>,
    focus_dir: Arc<std::sync::atomic::AtomicU64>,
    download_window: Option<TransferWindow>,
) {
    let header_size = sync_config.header_prefetch_size_bytes();
    let full_threshold = sync_config.prefetch_threshold_bytes();
    if header_size == 0 { return; }
    if let Some(w) = download_window {
        if !w.is_open_now() {
            debug!("prefetch (headers) skipped: download window closed");
            return;
        }
    }

    tokio::spawn(async move {
        let children = match db.list_children(mid, parent_inode).await {
            Ok(c) => c,
            Err(e) => { warn!(parent_inode, "prefetch (headers): {e:#}"); return; }
        };

        for child in children {
            if child.kind != FileKind::File { continue; }
            if !child.status.needs_hydration() { continue; }
            // The small-file pass hydrates everything <= full_threshold
            // in full, so a separate header pass is wasted work there.
            if child.size <= full_threshold { continue; }
            // Already cached on disk?
            if header_cache::header_path(&cache_dir, child.inode).exists() {
                continue;
            }
            // Already in flight (another readdir or read started a
            // fetch)? `insert` returns the previous value if the key
            // was already present, so Some means we lost the race.
            if inflight.insert(child.inode, ()).is_some() {
                continue;
            }

            let backend = Arc::clone(&backend);
            let cache_dir = cache_dir.clone();
            let sem = Arc::clone(&sem);
            let inflight = Arc::clone(&inflight);
            let inode = child.inode;
            let remote_path = child.remote_path.clone();
            let size = child.size;

            let focus_for_task = Arc::clone(&focus_dir);
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire().await else {
                    inflight.remove(&inode);
                    return;
                };
                // Bail if the user has moved on to a different directory
                // since we queued. Their current focus deserves the
                // bandwidth more than this stale dir.
                if focus_for_task.load(std::sync::atomic::Ordering::Relaxed) != parent_inode {
                    inflight.remove(&inode);
                    return;
                }
                // Re-check on disk after acquiring the permit — another
                // task may have completed while we were queued.
                if header_cache::header_path(&cache_dir, inode).exists() {
                    inflight.remove(&inode);
                    return;
                }
                let take = header_size.min(size);
                match backend.download_range(&remote_path, 0, take).await {
                    Ok(data) => {
                        if let Err(e) = header_cache::write_header(
                            &cache_dir, inode, &data,
                        ).await {
                            debug!(inode, "header write failed: {e}");
                        } else {
                            debug!(inode, len = data.len(), "header pre-fetched");
                        }
                    }
                    Err(e) => {
                        debug!(inode, "header pre-fetch failed: {e}");
                    }
                }
                inflight.remove(&inode);
            });
        }
    });
}

/// How far past the downloaded part a read may be and still wait for it.
/// Beyond that (a player jumping to the end), fetch the range separately.
const WAIT_AHEAD: u64 = 32 * 1024 * 1024;

async fn read_file(
    h: &Hydrator, open_files: &DashMap<u64, OpenFile>, inflight: &Arc<DashMap<Inode, ()>>,
    fh: u64, offset: u64, size: usize,
) -> Result<Vec<u8>, SyncError> {
    use std::os::unix::fs::FileExt;
    let (ino, mut file) = {
        let e = open_files.get(&fh).ok_or_else(|| SyncError::Fatal(format!("bad fh {fh}")))?;
        (e.inode, e.file.clone())
    };
    let mut misses = 0;
    let (mut was_hydrating, mut checked) = (false, std::time::Instant::now());
    loop {
        if let Some(file) = file {
            return Ok(write_ops::blocking(move || {
                let (mut buf, mut n) = (vec![0u8; size], 0);
                while n < size {
                    match file.read_at(&mut buf[n..], offset + n as u64)? { 0 => break, k => n += k }
                }
                buf.truncate(n);
                Ok(buf)
            }).await?);
        }
        let row = h.db.get_by_inode(ino).await?.ok_or_else(|| SyncError::NotFound(format!("inode {ino}")))?;

        if let (true, Some(path)) = (row.status.has_local_data(), row.cache_path.clone()) {
            match write_ops::blocking(move || std::fs::File::open(path)).await {
                Ok(f) => {
                    let f = Arc::new(f);
                    if let Some(mut e) = open_files.get_mut(&fh) { e.file = Some(Arc::clone(&f)); }
                    file = Some(f);
                }
                // Being moved by a folder rename? Look again shortly.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && misses < 10 => {
                    misses += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                // The local copy vanished. If it was only a copy, fetch it again.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && h.db.claim_eviction(ino).await? => {
                    warn!(ino, "local copy missing, downloading again");
                }
                Err(e) => return Err(SyncError::Io(e)),
            }
            continue;
        }
        if row.status.has_local_data() {
            // A conflict copy that exists only in the cloud.
            return h.backend.download_range(&row.remote_path, offset, size as u64).await;
        }

        // Header fast path: file managers read the start of every file they
        // show. For big files, answer that without a full download.
        let header = h.sync_config.header_prefetch_size_bytes();
        let small = h.sync_config.auto_hydrate_max_size_bytes().is_none_or(|cap| row.size <= cap);
        if header > 0 && offset + size as u64 <= header && !small {
            match header_cache::read_header(&h.cache_dir, ino, offset, size as u64).await {
                Ok(Some(data)) => return Ok(data),
                Ok(None) => {}
                Err(e) => debug!(ino, "header cache read failed, falling through: {e}"),
            }
            match h.backend.download_range(&row.remote_path, offset, size as u64).await {
                Ok(data) => {
                    if offset == 0 && !data.is_empty()
                        && !header_cache::header_path(&h.cache_dir, ino).exists()
                        && inflight.insert(ino, ()).is_none()
                    {
                        if let Err(e) = header_cache::write_header(&h.cache_dir, ino, &data).await {
                            debug!(inode = ino, "lazy header write failed: {e}");
                        }
                        inflight.remove(&ino);
                    }
                    return Ok(data);
                }
                Err(e) => debug!(ino, "header range download failed, downloading the file: {e}"),
            }
        }

        if row.status.needs_hydration() {
            // Already retried several times by the download itself.
            if was_hydrating { return Err(SyncError::Transient("download failed".into())); }
            h.start(ino).await?;
            was_hydrating = true;
        }
        if row.size == 0 {
            // Size unknown (Google documents): can't tell what has arrived.
            h.ensure_local(ino).await?;
            continue;
        }
        if offset >= row.size { return Ok(Vec::new()); }
        let len = size.min((row.size - offset) as usize);
        match h.read_partial(ino, offset, len).await {
            Ok(data) => return Ok(data),
            Err(have) if offset > have + WAIT_AHEAD => {
                match h.backend.download_range(&row.remote_path, offset, len as u64).await {
                    Ok(data) => return Ok(data),
                    Err(e) => debug!(ino, "range download failed, waiting for the file: {e}"),
                }
            }
            Err(_) => {}
        }
        was_hydrating = true;
        if checked.elapsed().as_secs() >= 10 {
            h.recover_orphan(ino).await?;
            checked = std::time::Instant::now();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

impl Filesystem for StratoFs {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let name_str = match name.to_str() { Some(s) => s.to_owned(), None => { reply.error(libc::EINVAL); return; } };
        let name_log = name_str.clone();
        let (db, backend, cfg, mid) = (Arc::clone(&self.db), Arc::clone(&self.backend), self.cfg.clone(), self.mount_id);
        let ops = Arc::clone(&self.ops);
        // Off the session thread: listing a cloud folder can take seconds,
        // and every other request would wait behind it.
        self.rt.spawn(async move {
            let result = async {
                if let Some(e) = db.get_by_parent_name(mid, parent, &name_str).await? { return Ok(Some(e)); }
                if let Some(dir) = db.get_by_inode(parent).await? {
                    if dir.kind == FileKind::Directory && dir.dir_listed.is_none() {
                        populate_directory(&db, &backend, &ops, mid, &dir).await?;
                        return db.get_by_parent_name(mid, parent, &name_str).await;
                    }
                }
                Ok::<_, anyhow::Error>(None)
            }.await;
            match result {
                Ok(Some(e)) => reply.entry(&cfg.entry_timeout(), &entry_to_attr(&e), 0),
                Ok(None)    => reply.error(libc::ENOENT),
                Err(e)      => { error!(parent, name = %name_log, "lookup: {e:#}"); reply.error(libc::EIO); }
            }
        });
    }

    fn setattr(
        &mut self, _req: &Request<'_>, ino: u64, _mode: Option<u32>,
        _uid: Option<u32>, _gid: Option<u32>, size: Option<u64>,
        _atime: Option<fuser::TimeOrNow>, _mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<SystemTime>, _fh: Option<u64>, _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>, _bkuptime: Option<SystemTime>,
        _flags: Option<u32>, reply: ReplyAttr,
    ) {
        let (cfg, queue, hydrator) = (self.cfg.clone(), Arc::clone(&self.upload_queue), self.hydrator.clone());
        self.rt.spawn(async move {
            let result = async {
                if let Some(new_size) = size {
                    write_ops::handle_truncate(ino, new_size, &hydrator, &queue).await?;
                }
                hydrator.db.get_by_inode(ino).await?
                    .ok_or_else(|| SyncError::NotFound(format!("inode {ino}")))
            }.await;
            match result {
                Ok(e) => reply.attr(&cfg.attr_timeout(), &entry_to_attr(&e)),
                Err(e) => { error!(ino, "setattr: {e}"); reply.error(errno(&e)); }
            }
        });
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let (db, cfg) = (Arc::clone(&self.db), self.cfg.clone());
        match self.rt.block_on(db.get_by_inode(ino)) {
            Ok(Some(e)) => reply.attr(&cfg.attr_timeout(), &entry_to_attr(&e)),
            Ok(None)    => reply.error(libc::ENOENT),
            Err(e)      => { error!("getattr: {e}"); reply.error(libc::EIO); }
        }
    }

    fn readdir(&mut self, _req: &Request<'_>, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        let (db, backend, mid) = (Arc::clone(&self.db), Arc::clone(&self.backend), self.mount_id);
        let (sync_config, cache_dir) = (Arc::clone(&self.sync_config), self.cache_dir.clone());
        let (hydrator, ops) = (self.hydrator.clone(), Arc::clone(&self.ops));
        let inflight = Arc::clone(&self.prefetch_inflight);
        let prefetch_sem = Arc::clone(&self.prefetch_sem);
        let focus_dir = Arc::clone(&self.prefetch_focus_dir);
        let download_window = self.download_window;
        // The current readdir target becomes "the dir the user cares
        // about right now". Older queued prefetches (for sidebar / tree
        // dirs the user moved past) will see the new value and bail
        // out before doing their rclone-cat.
        focus_dir.store(ino, std::sync::atomic::Ordering::Relaxed);
        self.rt.spawn(async move {
        let result = async {
            let dir = db.get_by_inode(ino).await?.ok_or_else(|| anyhow::anyhow!("inode {ino}"))?;
            if dir.dir_listed.is_none() {
                populate_directory(&db, &backend, &ops, mid, &dir).await?;
                // Prefetch small files in the background
                spawn_prefetch_small_files(hydrator, mid, ino, download_window);
            }
            // Trigger header prefetch on every readdir. Made safe by:
            //   - per-inode `inflight` dedup (DashMap),
            //   - on-disk header check before re-fetching,
            //   - shared `prefetch_sem` capping daemon-wide concurrency,
            //   - `prefetch_focus_dir` so stale queued tasks bail when
            //      the user moves on.
            spawn_prefetch_headers(
                Arc::clone(&db), Arc::clone(&backend), mid, ino,
                cache_dir, sync_config, inflight, prefetch_sem, focus_dir,
                download_window,
            );
            db.list_children(mid, ino).await
        }.await;
        match result {
            Err(e) => { error!(ino, "readdir: {e:#}"); reply.error(libc::EIO); }
            Ok(children) => {
                // Hide rows whose (parent, name) collides — only the
                // lowest-inode row wins, matching what `get_by_parent_name`
                // (and therefore lookup) returns. Two children with the
                // same name in one directory is logically invalid; before
                // v0.12.1 the kernel readdir cache hid such phantoms, but
                // the post-mutation `inval_inode` introduced in v0.12.1
                // exposed them. Dedup keeps the visible filesystem state
                // consistent while we hunt the upstream cause.
                // `list_children` already sorts by inode ASC, so the first
                // occurrence of any name is the lowest-inode row.
                let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
                let unique: Vec<&FileEntry> = children.iter()
                    .filter(|e| seen.insert(e.name.as_str()))
                    .collect();
                let dropped = children.len() - unique.len();
                if dropped > 0 {
                    warn!(ino, dropped, "readdir hid duplicate (parent,name) rows");
                }
                debug!(ino, count = unique.len(), offset, "readdir returning entries");
                let dots: Vec<(u64, FileType, &str)> = vec![
                    (ino, FileType::Directory, "."),
                    (ino, FileType::Directory, ".."),
                ];
                let mut i = 0usize;
                for &(dino, ft, name) in &dots {
                    if i >= offset as usize && reply.add(dino, (i + 1) as i64, ft, name) {
                        reply.ok();
                        return;
                    }
                    i += 1;
                }
                for e in &unique {
                    let ft = match e.kind { FileKind::Directory => FileType::Directory, FileKind::Symlink => FileType::Symlink, _ => FileType::RegularFile };
                    if i >= offset as usize && reply.add(e.inode, (i + 1) as i64, ft, e.name.as_str()) {
                        reply.ok();
                        return;
                    }
                    i += 1;
                }
                reply.ok();
            }
        }
        });
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let (hydrator, open_files, next_fh) = (self.hydrator.clone(), Arc::clone(&self.open_files), Arc::clone(&self.next_fh));
        let writer = flags & libc::O_ACCMODE != libc::O_RDONLY;
        self.rt.spawn(async move {
            // Registered under the lock, so eviction either sees the handle
            // or is done before we look at the row.
            {
                let _lock = hydrator.open.lock(ino).await;
                hydrator.open.opened(ino, writer);
            }
            let result: Result<u64, SyncError> = async {
                let entry = hydrator.db.get_by_inode(ino).await?.ok_or_else(|| SyncError::NotFound(format!("{ino}")))?;
                // Skip the download for huge files: a file manager's
                // open()/read(0,32K) probe should never start a multi-GB
                // transfer. The first read past the header starts it (or
                // `pin`). Also skip it for write-only opens, which are
                // usually about to replace the content.
                let write_only = flags & libc::O_ACCMODE == libc::O_WRONLY;
                let small = hydrator.sync_config.auto_hydrate_max_size_bytes().is_none_or(|cap| entry.size <= cap);
                if entry.status.needs_hydration() {
                    if small && !write_only { hydrator.start(ino).await?; }
                } else if !entry.status.is_hydrating() {
                    if let Err(e) = hydrator.db.touch_lru(ino).await { warn!(ino, "touch_lru failed: {e}"); }
                }
                let fh = next_fh.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                open_files.insert(fh, OpenFile { inode: ino, writer, file: None });
                Ok(fh)
            }.await;
            match result {
                Ok(fh) => reply.opened(fh, 0),
                Err(e) => {
                    hydrator.open.closed(ino, writer);
                    error!(ino, "open: {e}"); reply.error(errno(&e));
                }
            }
        });
    }

    fn read(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, offset: i64, size: u32, _flags: i32, _lock: Option<u64>, reply: ReplyData) {
        // Never block the session thread: it serves every other request.
        let (hydrator, open_files) = (self.hydrator.clone(), Arc::clone(&self.open_files));
        let inflight = Arc::clone(&self.prefetch_inflight);
        self.rt.spawn(async move {
            match read_file(&hydrator, &open_files, &inflight, fh, offset.max(0) as u64, size as usize).await {
                Ok(data) => reply.data(&data),
                Err(e)   => { error!(fh, "read: {e}"); reply.error(errno(&e)); }
            }
        });
    }

    fn write(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, offset: i64, data: &[u8], _wf: u32, _flags: i32, _lock: Option<u64>, reply: ReplyWrite) {
        let (open_files, hydrator, queue, data) = (Arc::clone(&self.open_files), self.hydrator.clone(), Arc::clone(&self.upload_queue), data.to_vec());
        self.rt.spawn(async move {
            match write_ops::handle_write(fh, offset, data, &open_files, &hydrator, &queue).await {
                Ok(n) => reply.written(n), Err(e) => reply.error(e),
            }
        });
    }

    fn release(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, _flags: i32, _lock: Option<u64>, _flush: bool, reply: ReplyEmpty) {
        let (open_files, db, queue) = (Arc::clone(&self.open_files), Arc::clone(&self.db), Arc::clone(&self.upload_queue));
        let open = Arc::clone(&self.hydrator.open);
        self.rt.spawn(async move {
            write_ops::handle_release(fh, &open, &open_files, &db, &queue).await;
            reply.ok();
        });
    }

    fn fsync(&mut self, _req: &Request<'_>, _ino: u64, fh: u64, _datasync: bool, reply: ReplyEmpty) {
        let (open_files, queue) = (Arc::clone(&self.open_files), Arc::clone(&self.upload_queue));
        match self.rt.block_on(write_ops::handle_fsync(fh, &open_files, &queue)) { Ok(()) => reply.ok(), Err(e) => reply.error(e), }
    }

    fn create(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, _flags: i32, reply: ReplyCreate) {
        let name_str = match name.to_str() { Some(s) => s.to_owned(), None => { reply.error(libc::EINVAL); return; } };
        let (db, cache_dir, open_files, next_fh, cfg, mid, ignore) = (Arc::clone(&self.db), self.cache_dir.clone(), Arc::clone(&self.open_files), Arc::clone(&self.next_fh), self.cfg.clone(), self.mount_id, Arc::clone(&self.ignore));
        match self.rt.block_on(write_ops::handle_create(parent, &name_str, mid, &db, &cache_dir, &self.hydrator.open, &open_files, &next_fh, &ignore)) {
            Ok((inode, fh)) => {
                let attr = FileAttr { ino: inode, size: 0, blocks: 0, atime: SystemTime::now(), mtime: SystemTime::now(), ctime: SystemTime::now(), crtime: SystemTime::now(), kind: FileType::RegularFile, perm: 0o644, nlink: 1, uid: unsafe { libc::getuid() }, gid: unsafe { libc::getgid() }, rdev: 0, blksize: 4096, flags: 0 };
                self.invalidate_dir_cache(parent);
                reply.created(&cfg.entry_timeout(), &attr, 0, fh, 0);
            }
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, _mode: u32, _umask: u32, reply: ReplyEntry) {
        let name_str = match name.to_str() { Some(s) => s.to_owned(), None => { reply.error(libc::EINVAL); return; } };
        let (db, ops, cfg, mid, ignore) = (Arc::clone(&self.db), Arc::clone(&self.ops), self.cfg.clone(), self.mount_id, Arc::clone(&self.ignore));
        match self.rt.block_on(write_ops::handle_mkdir(parent, &name_str, mid, &db, &ops, &ignore)) {
            Ok(inode) => {
                let attr = FileAttr { ino: inode, size: 0, blocks: 0, atime: SystemTime::now(), mtime: SystemTime::now(), ctime: SystemTime::now(), crtime: SystemTime::now(), kind: FileType::Directory, perm: 0o755, nlink: 2, uid: unsafe { libc::getuid() }, gid: unsafe { libc::getgid() }, rdev: 0, blksize: 4096, flags: 0 };
                self.invalidate_dir_cache(parent);
                reply.entry(&cfg.entry_timeout(), &attr, 0);
            }
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name_str = match name.to_str() { Some(s) => s.to_owned(), None => { reply.error(libc::EINVAL); return; } };
        let (db, ops, mid, cache_dir) = (
            Arc::clone(&self.db), Arc::clone(&self.ops),
            self.mount_id, self.cache_dir.clone(),
        );
        match self.rt.block_on(write_ops::handle_unlink(parent, &name_str, mid, &db, &ops, &self.hydrator.open, &cache_dir)) {
            Ok(()) => { self.invalidate_dir_cache(parent); reply.ok(); }
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name_str = match name.to_str() { Some(s) => s.to_owned(), None => { reply.error(libc::EINVAL); return; } };
        let (db, backend, ops, mid) = (Arc::clone(&self.db), Arc::clone(&self.backend), Arc::clone(&self.ops), self.mount_id);
        let result = self.rt.block_on(async {
            // A folder nobody has opened yet looks empty here but may not be.
            let dir = db.get_by_parent_name(mid, parent, &name_str).await
                .map_err(|e| { error!("rmdir: {e:#}"); libc::EIO })?;
            if let Some(dir) = dir {
                if dir.kind == FileKind::Directory && dir.dir_listed.is_none() {
                    populate_directory(&db, &backend, &ops, mid, &dir).await
                        .map_err(|e| { error!("rmdir: {e:#}"); libc::EIO })?;
                }
            }
            write_ops::handle_rmdir(parent, &name_str, mid, &db, &ops).await
        });
        match result {
            Ok(()) => { self.invalidate_dir_cache(parent); reply.ok(); }
            Err(e) => reply.error(e),
        }
    }

    fn rename(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, new_parent: u64, new_name: &OsStr, _flags: u32, reply: ReplyEmpty) {
        let (n, nn) = match (name.to_str(), new_name.to_str()) { (Some(a), Some(b)) => (a.to_owned(), b.to_owned()), _ => { reply.error(libc::EINVAL); return; } };
        let (db, ops, mid, cache_dir) = (
            Arc::clone(&self.db), Arc::clone(&self.ops),
            self.mount_id, self.cache_dir.clone(),
        );
        match self.rt.block_on(write_ops::handle_rename(parent, &n, new_parent, &nn, mid, &db, &ops, &self.hydrator.open, &cache_dir)) {
            Ok(()) => {
                self.invalidate_dir_cache(parent);
                if new_parent != parent { self.invalidate_dir_cache(new_parent); }
                reply.ok();
            }
            Err(e) => reply.error(e),
        }
    }

    fn getxattr(&mut self, _req: &Request<'_>, ino: u64, name: &OsStr, size: u32, reply: ReplyXattr) {
        let name_bytes = name.as_bytes();
        let db = Arc::clone(&self.db);

        let entry = match self.rt.block_on(db.get_by_inode(ino)) {
            Ok(Some(e)) => e,
            Ok(None)    => { reply.error(libc::ENOENT); return; }
            Err(reason) => { error!(ino, "getxattr db lookup: {reason}"); reply.error(libc::EIO); return; }
        };

        let value: &[u8] = if name_bytes == XATTR_STATUS {
            entry.status.as_str().as_bytes()
        } else if name_bytes == XATTR_ETAG {
            entry.etag.as_deref().unwrap_or("").as_bytes()
        } else if name_bytes == XATTR_REMOTE_PATH {
            entry.remote_path.as_bytes()
        } else {
            reply.error(libc::ENODATA);
            return;
        };

        if size == 0 {
            reply.size(value.len() as u32);
        } else if size >= value.len() as u32 {
            reply.data(value);
        } else {
            reply.error(libc::ERANGE);
        }
    }

    fn listxattr(&mut self, _req: &Request<'_>, ino: u64, size: u32, reply: ReplyXattr) {
        let db = Arc::clone(&self.db);
        match self.rt.block_on(db.get_by_inode(ino)) {
            Ok(Some(_)) => {}
            Ok(None)    => { reply.error(libc::ENOENT); return; }
            Err(reason) => { error!(ino, "listxattr db lookup: {reason}"); reply.error(libc::EIO); return; }
        };

        // xattr list format: null-terminated names concatenated
        let mut buf = Vec::new();
        for attr in [XATTR_STATUS, XATTR_ETAG, XATTR_REMOTE_PATH] {
            buf.extend_from_slice(attr);
            buf.push(0);
        }

        if size == 0 {
            reply.size(buf.len() as u32);
        } else if size >= buf.len() as u32 {
            reply.data(&buf);
        } else {
            reply.error(libc::ERANGE);
        }
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        match host_statfs(&self.cache_dir) {
            Ok(t) => reply.statfs(
                t.blocks, t.bfree, t.bavail,
                t.files, t.ffree,
                t.bsize, t.namelen, t.frsize,
            ),
            Err(e) => {
                warn!(cache_dir = ?self.cache_dir, "statfs failed: {e}");
                reply.error(e.raw_os_error().unwrap_or(libc::EIO));
            }
        }
    }

    fn setxattr(&mut self, _req: &Request<'_>, _ino: u64, _name: &OsStr, _value: &[u8], _flags: i32, _position: u32, reply: ReplyEmpty) {
        reply.error(libc::ENOTSUP);
    }

    fn removexattr(&mut self, _req: &Request<'_>, _ino: u64, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(libc::ENOTSUP);
    }
}

/// Ensure inode 1 is the mount root directory. Must be called before the
/// poller or FUSE thread start (poller inserts with parent=FUSE_ROOT_INODE,
/// so the FK requires inode 1 to exist). Also validates that any existing
/// inode 1 is actually the root directory — a stale DB from a broken run
/// could have a non-directory entry there.
pub async fn ensure_root(db: &Arc<StateDb>, mount_id: u32) -> anyhow::Result<()> {
    let needs_root = match db.get_by_inode(FUSE_ROOT_INODE).await? {
        None => true,
        Some(entry) => {
            if entry.kind != FileKind::Directory
                || entry.remote_path != "/"
                || entry.mount_id != mount_id
            {
                warn!(
                    inode = FUSE_ROOT_INODE,
                    kind = ?entry.kind,
                    remote_path = %entry.remote_path,
                    "root inode is corrupt — clearing stale state"
                );
                db.delete_mount_entries(mount_id).await?;
                true
            } else {
                false
            }
        }
    };
    if needs_root {
        db.insert_root(&NewFileEntry {
            mount_id,
            parent: 0, // ignored by insert_root — uses NULL for parent_inode
            name: "/".into(),
            remote_path: "/".into(),
            kind: FileKind::Directory,
            size: 0,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Remote,
            cache_path: None,
            cache_size: None,
        }).await?;
    }
    Ok(())
}

pub fn mount(
    mount_name: &str, mount_id: u32, mount_path: &std::path::Path,
    hydrator: Hydrator, ops: Arc<RemoteOps>,
    upload_queue: Arc<UploadQueue>,
    cfg: FuseConfig, rt: Handle,
    download_window: Option<TransferWindow>,
    ignore: Arc<GlobSet>,
) -> anyhow::Result<()> {
    use fuser::MountOption;
    use std::os::unix::fs::PermissionsExt;
    let Hydrator { cache_dir, db, backend, base_store, sync_config, .. } = hydrator.clone();
    let partial_dir = cache_dir.join(".meta").join("partial");
    std::fs::create_dir_all(&partial_dir)?;
    // Restrict partial dir to owner-only (prevents symlink attacks by other users)
    std::fs::set_permissions(&partial_dir, std::fs::Permissions::from_mode(0o700))?;
    let kernel = hydrator.kernel.clone();
    clear_dead_mount(mount_path);
    std::fs::create_dir_all(mount_path)
        .with_context(|| format!("create mount point {mount_path:?}"))?;
    let notifier_slot = Arc::new(OnceLock::new());
    let fs = StratoFs {
        mount_id, mount_name: mount_name.to_owned(), db, backend, base_store,
        sync_config, cache_dir, cfg: cfg.clone(), rt,
        open_files: Arc::new(DashMap::new()),
        next_fh: Arc::new(AtomicU64::new(1)),
        hydrator, ops, download_window, upload_queue, ignore,
        notifier: Arc::clone(&notifier_slot),
        prefetch_inflight: Arc::new(DashMap::new()),
        // Header prefetch concurrency. Each rclone-cat call is dominated
        // by process spawn + OAuth refresh + cloud round-trip (~2-3 s),
        // and the per-call CPU cost is negligible — running many in
        // parallel is mostly bound by rclone process count and Drive
        // API quota. 16 hits a sweet spot: fills a typical media folder
        // (10-20 large files) in 2-3 s once focus lands on it, without
        // forking dozens of concurrent rclone processes.
        prefetch_sem:      Arc::new(tokio::sync::Semaphore::new(16)),
        prefetch_focus_dir: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut opts = vec![MountOption::FSName(format!("stratosync:{mount_name}")), MountOption::AutoUnmount, MountOption::DefaultPermissions];
    if cfg.allow_other { opts.push(MountOption::AllowOther); }
    // Use Session directly (rather than fuser::mount2) so we can pull a
    // Notifier off it and give it to the filesystem. Without this, the
    // kernel's readdir cache lingers after directory mutations and KIO/
    // Dolphin won't show new entries until the user re-enters the folder.
    let mut session = fuser::Session::new(fs, mount_path, &opts)?;
    let _ = notifier_slot.set(session.notifier());
    kernel.set(Some(session.notifier()));
    let result = session.run();
    kernel.set(None);
    result?;
    Ok(())
}

/// If a previous daemon was killed, its mount can be left behind: present,
/// but answering everything with "Transport endpoint is not connected".
/// Mounting over it fails, so detach it first. A working mount is left alone.
fn clear_dead_mount(path: &Path) {
    let dead = std::fs::metadata(path).is_err_and(|e| e.raw_os_error() == Some(libc::ENOTCONN));
    if !dead { return; }
    warn!(?path, "removing a mount left behind by a killed daemon");
    match std::process::Command::new("fusermount3").arg("-uz").arg(path).status() {
        Ok(s) if s.success() => {}
        Ok(s)  => error!(?path, "fusermount3 -uz failed: {s}"),
        Err(e) => error!(?path, "fusermount3 -uz: {e}"),
    }
}

#[cfg(test)]
mod hydrate_tests {
    use super::*;
    use stratosync_core::{
        backend::mock::MockBackend,
        base_store::BaseStore,
        config::SyncConfig,
        state::{NewFileEntry, StateDb},
        types::{FileKind, FUSE_ROOT_INODE},
        Backend,
    };

    async fn setup() -> (Arc<StateDb>, Arc<dyn Backend>, MockBackend, Arc<BaseStore>,
                        Arc<SyncConfig>, tempfile::TempDir, u32) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(StateDb::in_memory().unwrap());
        db.migrate().await.unwrap();
        let mount_id = db.upsert_mount(
            "test", "mock:/", "/mnt/test",
            dir.path().to_str().unwrap(), 5 << 30, 60,
        ).await.unwrap();
        db.insert_root(&NewFileEntry {
            mount_id, parent: 0,
            name: "/".into(), remote_path: "/".into(),
            kind: FileKind::Directory, size: 0,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        let mock = MockBackend::default();
        let backend: Arc<dyn Backend> = Arc::new(mock.clone());
        let base = Arc::new(BaseStore::new(dir.path().join(".bases")).unwrap());
        let sync = Arc::new(SyncConfig::default());
        // do_hydrate writes temp files under .meta/partial.
        std::fs::create_dir_all(dir.path().join(".meta").join("partial")).unwrap();
        (db, backend, mock, base, sync, dir, mount_id)
    }

    /// Claim and run one download, the way `Hydrator::start` does.
    #[allow(clippy::too_many_arguments)]
    async fn test_hydrate(
        db: &Arc<StateDb>, backend: &Arc<dyn Backend>, cache_dir: &Path,
        waiters: &HydrationWaiters, tracker: &HydrationTracker, entry: &FileEntry,
        base: &Arc<BaseStore>, sync: &Arc<SyncConfig>,
    ) -> Result<(), SyncError> {
        let h = Hydrator { kernel: Default::default(),
            db: Arc::clone(db), backend: Arc::clone(backend), cache_dir: cache_dir.to_path_buf(),
            waiters: Arc::clone(waiters), tracker: tracker.clone(),
            base_store: Arc::clone(base), sync_config: Arc::clone(sync), open: Arc::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(4)), retry_pause: std::time::Duration::ZERO,
        };
        db.claim_hydration(entry.inode).await.unwrap();
        do_hydrate(&h, entry).await
    }

    #[tokio::test]
    async fn do_hydrate_success_records_health_recovery() {
        let (db, backend, mock, base, sync, dir, mid) = setup().await;
        mock.seed_file("/foo.txt", b"hello world");
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "foo.txt".into(), remote_path: "/foo.txt".into(),
            kind: FileKind::File, size: 11,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        // Simulate a prior failure so we can verify the counter resets.
        db.record_hydration_failure(mid, "earlier blow-up").await.unwrap();
        assert_eq!(
            db.get_mount_health(mid).await.unwrap().consecutive_hydration_failures, 1);

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let cache_dir = dir.path().to_path_buf();
        test_hydrate(&db, &backend, &cache_dir, &waiters, &HydrationTracker::default(), &entry, &base, &sync)
            .await.expect("hydrate must succeed for seeded file");

        let h = db.get_mount_health(mid).await.unwrap();
        assert_eq!(h.consecutive_hydration_failures, 0,
            "successful hydration must zero the counter");
        // last_hydration_error survives so the dashboard can still show
        // "recovered after a failure."
        assert_eq!(h.last_hydration_error.as_deref(), Some("earlier blow-up"));
    }

    #[tokio::test]
    async fn do_hydrate_failure_increments_health_counter() {
        let (db, backend, mock, base, sync, dir, mid) = setup().await;
        // Seed metadata but no file body — backend will return NotFound.
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "ghost.bin".into(), remote_path: "/ghost.bin".into(),
            kind: FileKind::File, size: 100,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        // Forcing failure even if seeded — keeps the test independent of
        // mock NotFound behavior.
        mock.fail_on("/ghost.bin");

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let cache_dir = dir.path().to_path_buf();
        let res = test_hydrate(&db, &backend, &cache_dir, &waiters, &HydrationTracker::default(), &entry, &base, &sync).await;
        assert!(res.is_err(), "hydrate must fail when backend errors");

        let h = db.get_mount_health(mid).await.unwrap();
        assert_eq!(h.consecutive_hydration_failures, 1,
            "failed hydration must record exactly one failure");
        assert!(h.last_hydration_error.as_deref().unwrap().contains("ghost.bin"),
            "last error should include the failing path; got {:?}",
            h.last_hydration_error);
        assert!(h.last_hydration_failure_unix.is_some());
    }

    // ── Stale-path self-heal ────────────────────────────────────────────
    //
    // OneDrive delta (and any provider that emits Modified-with-new-path
    // for renames without a matching Deleted-old-path) leaves stale
    // rows in our index when a file's parent directory is renamed
    // remotely. The user's open() then loops EAGAIN forever because
    // download against the stale path keeps returning "directory not
    // found" but the row stays in the DB. The fix: when download fails
    // NotFound, do a one-shot stat to verify; if the path is genuinely
    // gone, drop the row so the next lookup repopulates from a fresh
    // listing.

    #[tokio::test]
    async fn do_hydrate_stale_path_is_pruned_after_notfound() {
        let (db, backend, _mock, base, sync, dir, mid) = setup().await;
        // Insert a row pointing at a path the backend has never heard
        // of — both download and stat will return NotFound. This is
        // the post-rename situation: our DB still says
        // /old-parent/file.iso, the remote has nothing there.
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "stale.iso".into(),
            remote_path: "/old-parent/stale.iso".into(),
            kind: FileKind::File, size: 1234,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let cache_dir = dir.path().to_path_buf();
        let res = test_hydrate(&db, &backend, &cache_dir, &waiters, &HydrationTracker::default(), &entry, &base, &sync).await;
        assert!(matches!(res, Err(SyncError::NotFound(_))),
            "stale-path hydrate must return NotFound (so FUSE replies ENOENT, not EAGAIN); got {res:?}");

        // The DB row is gone — the kernel's next lookup will repopulate
        // from a fresh listing, picking up the new path with a fresh inode.
        assert!(db.get_by_inode(inode).await.unwrap().is_none(),
            "stale entry must be deleted so retries don't loop forever");
    }

    #[tokio::test]
    async fn do_hydrate_keeps_entry_when_remote_still_has_path() {
        let (db, backend, mock, base, sync, dir, mid) = setup().await;
        // Seed metadata so stat succeeds, but force download to fail
        // NotFound. Real-world equivalent: a transient backend bug or a
        // sliver of inconsistency between rclone's metadata cache and
        // its data fetch. Either way, our row is NOT actually stale —
        // we must NOT prune it.
        mock.seed_file("/present.iso", b"some bytes");
        mock.fail_download_not_found("/present.iso");
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "present.iso".into(),
            remote_path: "/present.iso".into(),
            kind: FileKind::File, size: 10,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let cache_dir = dir.path().to_path_buf();
        let res = test_hydrate(&db, &backend, &cache_dir, &waiters, &HydrationTracker::default(), &entry, &base, &sync).await;
        assert!(res.is_err(), "hydrate fails when download fails");
        // Critical: the row survives so the next read can retry. If we
        // pruned it, a transient server-side glitch would wipe the
        // user's cached metadata — much worse than just retrying.
        assert!(db.get_by_inode(inode).await.unwrap().is_some(),
            "row must survive when stat shows the remote still has the path");
    }

    /// Successful hydration clears every per-inode entry the tracker
    /// holds — in_flight (always), and first_started + attempts (only on
    /// terminal exits). Without this, a long-running daemon would
    /// accumulate stale rows for every file ever hydrated.
    #[tokio::test]
    async fn do_hydrate_success_clears_tracker_state() {
        let (db, backend, mock, base, sync, dir, mid) = setup().await;
        mock.seed_file("/healthy.txt", b"hello");
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "healthy.txt".into(), remote_path: "/healthy.txt".into(),
            kind: FileKind::File, size: 5,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let tracker = HydrationTracker::default();
        let cache_dir = dir.path().to_path_buf();
        test_hydrate(&db, &backend, &cache_dir, &waiters, &tracker, &entry, &base, &sync)
            .await.expect("must succeed");

        assert!(!tracker.in_flight.contains_key(&inode),
            "in_flight must be cleared after success");
        assert!(!tracker.first_started.contains_key(&inode),
            "first_started must be cleared on terminal success");
        assert!(!tracker.attempts.contains_key(&inode),
            "attempts must be cleared on terminal success");
    }

    /// A retryable failure leaves the in_flight row removed (the
    /// download is no longer running) but preserves first_started and
    /// attempts so the dashboard's "first-seen 40 minutes ago" /
    /// "attempt #41" badges survive across the FUSE retry pattern.
    #[tokio::test]
    async fn do_hydrate_transient_failure_preserves_first_started() {
        let (db, backend, mock, base, sync, dir, mid) = setup().await;
        // Force a Transient classification — `mock.fail_on` returns
        // SyncError::Transient.
        mock.fail_on("/flaky.bin");
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "flaky.bin".into(), remote_path: "/flaky.bin".into(),
            kind: FileKind::File, size: 100,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let tracker = HydrationTracker::default();
        let cache_dir = dir.path().to_path_buf();
        let res = test_hydrate(&db, &backend, &cache_dir, &waiters, &tracker, &entry, &base, &sync).await;
        assert!(res.is_err(), "expected transient failure");

        assert!(!tracker.in_flight.contains_key(&inode),
            "in_flight must always clear on exit");
        assert!(tracker.first_started.contains_key(&inode),
            "first_started must SURVIVE a transient failure so retries \
             can show 'first-seen N minutes ago'");
        assert_eq!(tracker.attempts.get(&inode).map(|r| *r), Some(1),
            "attempts must persist as 1 after the first failed call");
    }

    /// Two consecutive calls into do_hydrate (modeling FUSE's
    /// retry-via-recall pattern) must produce attempt=2 the second time.
    #[tokio::test]
    async fn do_hydrate_increments_attempt_on_each_call() {
        let (db, backend, mock, base, sync, dir, mid) = setup().await;
        mock.fail_on("/flaky2.bin");
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "flaky2.bin".into(), remote_path: "/flaky2.bin".into(),
            kind: FileKind::File, size: 100,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let tracker = HydrationTracker::default();
        let cache_dir = dir.path().to_path_buf();

        let _ = test_hydrate(&db, &backend, &cache_dir, &waiters, &tracker, &entry, &base, &sync).await;
        assert_eq!(tracker.attempts.get(&inode).map(|r| *r), Some(1));

        // Reset DB status to Remote (the real flow does this in the err
        // branch we just exercised; do it explicitly here too in case
        // the previous call changed it).
        let _ = db.set_status(inode, SyncStatus::Remote).await;

        let _ = test_hydrate(&db, &backend, &cache_dir, &waiters, &tracker, &entry, &base, &sync).await;
        assert_eq!(tracker.attempts.get(&inode).map(|r| *r), Some(2),
            "second failed do_hydrate must bump attempt to 2");
    }

    /// Stale-path prune (NotFound that stat-verifies as gone) is
    /// terminal — the row no longer exists, so the tracker entries for
    /// it should be cleared just like a successful hydration.
    #[tokio::test]
    async fn do_hydrate_stale_path_clears_tracker() {
        let (db, backend, _mock, base, sync, dir, mid) = setup().await;
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "ghost.iso".into(),
            remote_path: "/old/ghost.iso".into(),
            kind: FileKind::File, size: 1234,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let tracker = HydrationTracker::default();
        let cache_dir = dir.path().to_path_buf();
        let _ = test_hydrate(&db, &backend, &cache_dir, &waiters, &tracker, &entry, &base, &sync).await;

        assert!(!tracker.first_started.contains_key(&inode),
            "stale-path prune is terminal — first_started must clear");
        assert!(!tracker.attempts.contains_key(&inode),
            "stale-path prune is terminal — attempts must clear");
    }

    #[tokio::test]
    async fn do_hydrate_backfills_item_id_from_stat_on_recovery() {
        // Pre-v0.13 row: NULL item_id. A failing download triggers the
        // self-heal stat, which succeeds and reports the stable ID.
        // We backfill it onto the row so that a *future* OneDrive
        // delta rename event for this item gets in-place handling
        // instead of leaving a stale row again. (Without backfill, the
        // self-heal would have to fire AGAIN after each rename forever
        // — defeating the point of milestone 1's id-aware upsert.)
        let (db, backend, mock, base, sync, dir, mid) = setup().await;
        mock.seed_file_with_id("/legacy.iso", b"hello", Some("od-id-legacy"));
        mock.fail_download_not_found("/legacy.iso");
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: FUSE_ROOT_INODE,
            name: "legacy.iso".into(),
            remote_path: "/legacy.iso".into(),
            kind: FileKind::File, size: 5,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        // Sanity check: the row starts with NULL item_id.
        {
            let conn = db.raw_conn().await;
            let stored: Option<String> = conn.query_row(
                "SELECT remote_item_id FROM file_index WHERE inode = ?1",
                rusqlite::params![inode as i64], |r| r.get(0),
            ).unwrap();
            assert!(stored.is_none(), "row must start with NULL item_id");
        }

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        let waiters = Arc::new(DashMap::new());
        let cache_dir = dir.path().to_path_buf();
        let res = test_hydrate(&db, &backend, &cache_dir, &waiters, &HydrationTracker::default(), &entry, &base, &sync).await;
        assert!(res.is_err(), "hydrate fails when download fails NotFound");

        // The row survives (stat said it's there), AND the stat-
        // returned item_id is now persisted.
        let conn = db.raw_conn().await;
        let stored: Option<String> = conn.query_row(
            "SELECT remote_item_id FROM file_index WHERE inode = ?1",
            rusqlite::params![inode as i64], |r| r.get(0),
        ).unwrap();
        assert_eq!(stored.as_deref(), Some("od-id-legacy"),
            "stat result must lazily backfill the row's item_id");
    }
}

#[cfg(test)]
mod statfs_tests {
    use super::host_statfs;
    use std::path::Path;

    #[test]
    fn host_statfs_returns_realistic_values_for_real_path() {
        // Without this implementation, fuser's default statfs returns
        // zeros and Dolphin refuses to paste with "not enough room on
        // the device." Sanity-check that we now return real numbers.
        let stats = host_statfs(Path::new("/tmp")).expect("statvfs /tmp must succeed");
        assert!(stats.blocks > 0, "blocks must be > 0 (got {})", stats.blocks);
        assert!(stats.bsize >= 512, "bsize must be sane (got {})", stats.bsize);
        assert!(stats.namelen > 0, "namelen must be > 0");
        assert!(stats.frsize > 0, "frsize must be > 0");
    }

    #[test]
    fn host_statfs_propagates_enoent_for_missing_path() {
        let err = host_statfs(Path::new("/definitely/does/not/exist/xyzzy"))
            .expect_err("statvfs on a missing path must error");
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
    }
}

#[cfg(test)]
mod size_tests {
    use super::*;

    /// A newer, longer version in the cloud was cut off at the size of the
    /// outdated local copy.
    #[tokio::test]
    async fn an_outdated_copy_does_not_decide_the_size() {
        let db = Arc::new(StateDb::in_memory().unwrap());
        db.migrate().await.unwrap();
        let mid = db.upsert_mount("t", "mock:/", "/mnt/t", "/c", 1 << 30, 60).await.unwrap();
        ensure_root(&db, mid).await.unwrap();
        let entry = |size, etag| db.upsert_remote_file(mid, 1, "a", "a", FileKind::File, size, SystemTime::UNIX_EPOCH, Some(etag));
        let inode = entry(5, "old").await.unwrap();
        db.set_cached(inode, std::path::Path::new("/c/a"), 5, Some("old"), SystemTime::UNIX_EPOCH, 5).await.unwrap();
        entry(900, "newer").await.unwrap();
        let e = db.get_by_inode(inode).await.unwrap().unwrap();
        assert_eq!((e.status, entry_to_attr(&e).size), (SyncStatus::Stale, 900));
    }
}
