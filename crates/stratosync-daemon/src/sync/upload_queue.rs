#![allow(dead_code, unused_imports)]
/// UploadQueue — coalesces writes and schedules debounced uploads.
///
/// Design: each dirty inode has one pending `UploadJob`.  A tokio
/// `JoinSet` runs per-inode timer tasks that fire after the debounce
/// window expires.  `fsync()` or `close()` can shorten the window.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use dashmap::DashMap;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use chrono::{Local, Timelike};

use stratosync_core::{
    backend::Backend,
    base_store::BaseStore,
    config::{SyncConfig, TransferWindow},
    ipc::{ActiveUpload, QueueStatus},
    state::{StateDb, SyncQueueJob, VersionSource},
    types::{Inode, SyncError, SyncStatus},
};
use super::{remote_ops::backoff_secs, OpenTable, RemoteOps};

// ── Public API ────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum UploadTrigger {
    /// Normal write — reset debounce window.
    Write { inode: Inode },
    /// File closed — use short debounce window.
    Close { inode: Inode },
    /// fsync — upload immediately.
    Fsync { inode: Inode },
    /// Snapshot current queue state for the dashboard. Never persisted.
    Snapshot { reply: tokio::sync::oneshot::Sender<QueueStatus> },
}

pub struct UploadQueue {
    tx: mpsc::Sender<UploadTrigger>,
}

impl UploadQueue {
    pub fn new(
        mount_id:        u32,
        db:              Arc<StateDb>,
        backend:         Arc<dyn Backend>,
        base_store:      Arc<BaseStore>,
        sync_config:     Arc<SyncConfig>,
        debounce:        Duration,
        close_debounce:  Duration,
        max_concurrent:  usize,
        upload_window:   Option<TransferWindow>,
        version_retention: u32,
        ops:             Arc<RemoteOps>,
        open:            Arc<OpenTable>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(512);
        let tx_inner = tx.clone();
        let db2 = Arc::clone(&db);
        tokio::spawn(async move {
            upload_loop(
                tx_inner, rx, mount_id, db, backend,
                base_store, sync_config,
                debounce, close_debounce, max_concurrent,
                upload_window, version_retention, ops, open,
            ).await;
            // If we get here, the loop exited (channel closed or unexpected return).
            // Reset any stuck Uploading inodes so they're retried on restart.
            if let Err(e) = db2.reset_uploading().await {
                error!("failed to reset uploading inodes after upload loop exit: {e}");
            }
            error!("upload loop exited — file uploads will not work until daemon restart");
        });
        Self { tx }
    }

    pub async fn enqueue(&self, trigger: UploadTrigger) {
        if let Err(e) = self.tx.send(trigger).await {
            // Channel closed = upload_loop task died. Writes will not sync
            // until the daemon is restarted.
            warn!("upload queue send failed (loop dead?): {e}");
        }
    }

    /// Not the same as idle: nothing will be uploaded any more.
    fn stopped() -> QueueStatus {
        tracing::error!("the upload loop has stopped; restart stratosyncd");
        QueueStatus { busy: true, ..Default::default() }
    }

    /// Request a live snapshot of queue state (pending count + in-flight
    /// uploads with start times). Reports busy if the upload loop is dead.
    pub async fn snapshot(&self) -> QueueStatus {
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(UploadTrigger::Snapshot { reply }).await.is_err() {
            return Self::stopped();
        }
        rx.await.unwrap_or_else(|_| Self::stopped())
    }
}

// ── Internal loop ─────────────────────────────────────────────────────────────

/// A pending upload waiting for its debounce window to expire.
struct PendingUpload {
    /// When the debounce expires and the upload should start.
    due_at: tokio::time::Instant,
    /// True if any trigger for this inode was an explicit `fsync` —
    /// such uploads bypass the bandwidth schedule. Once set, stays
    /// set until the upload runs (a subsequent Write does not
    /// downgrade an fsync'd entry).
    immediate: bool,
    /// When the file last changed; see `OPEN_FILE_QUIET`.
    last_write: tokio::time::Instant,
}

/// Don't upload a file a program still has open for writing until it has
/// been quiet this long: half a copy is not worth uploading, but a file that
/// is never closed (a log) must still get there eventually.
const OPEN_FILE_QUIET: Duration = Duration::from_secs(120);

/// How an upload attempt that didn't fail ended.
#[derive(Debug, PartialEq)]
enum Uploaded {
    Done,
    /// The file changed meanwhile, so it needs another upload.
    ChangedMeanwhile,
    /// Earlier work on the same path has to finish first.
    Blocked,
}

/// Compute the soonest tokio::time::Instant the upload may fire for a
/// pending entry, given the bandwidth window. Immediate (fsync'd) entries
/// always fire at their natural `due_at`; non-immediate entries are pushed
/// to whichever is later: their `due_at`, or when the window opens.
fn effective_due_at(
    p:              &PendingUpload,
    window:         Option<TransferWindow>,
    now_tokio:      tokio::time::Instant,
    secs_until_open: u64,
) -> tokio::time::Instant {
    if p.immediate || window.is_none() || secs_until_open == 0 {
        return p.due_at;
    }
    let opens_at = now_tokio + Duration::from_secs(secs_until_open);
    p.due_at.max(opens_at)
}

/// Seconds until the upload window opens, or 0 if it's open right now
/// (or no window is configured).
fn secs_until_window_opens(window: Option<TransferWindow>) -> u64 {
    let Some(w) = window else { return 0 };
    let now = Local::now();
    let now_min = now.hour() * 60 + now.minute();
    let now_sec = now.second();
    w.seconds_until_open(now_min, now_sec)
}

async fn upload_loop(
    _tx_self:       mpsc::Sender<UploadTrigger>,
    mut rx:         mpsc::Receiver<UploadTrigger>,
    mount_id:       u32,
    db:             Arc<StateDb>,
    backend:        Arc<dyn Backend>,
    base_store:     Arc<BaseStore>,
    sync_config:    Arc<SyncConfig>,
    debounce:       Duration,
    close_debounce: Duration,
    max_concurrent: usize,
    upload_window:  Option<TransferWindow>,
    version_retention: u32,
    ops:            Arc<RemoteOps>,
    open:           Arc<OpenTable>,
) {
    // Debounce tracking: inode → when the upload should fire.
    // New triggers push the deadline forward (Write) or shorten it (Close/Fsync).
    let mut pending: HashMap<Inode, PendingUpload> = HashMap::new();
    let mut in_flight: JoinSet<(Inode, Result<Uploaded, SyncError>)> = JoinSet::new();
    // To tell whose task it was if one panics.
    let mut task_inodes: HashMap<tokio::task::Id, Inode> = HashMap::new();
    // Parallel to `in_flight`: tracks when the *current attempt* started
    // (resets each retry) and supports the dashboard's "elapsed" column.
    let mut in_flight_started: HashMap<Inode, Instant> = HashMap::new();
    // When the inode *first* entered the in-flight state. Preserved
    // across retryable errors so the dashboard can distinguish "fresh
    // 12s upload" from "20-minute retry loop." Cleared on success,
    // fatal, or conflict (i.e. when the inode actually leaves the
    // queue).
    let mut in_flight_first_started: HashMap<Inode, Instant> = HashMap::new();
    // Attempt counter per inode. 1 on the initial spawn, +1 on each
    // retryable error → re-spawn. Same lifecycle as `in_flight_first_started`.
    let mut attempts: HashMap<Inode, u32> = HashMap::new();
    // Live byte-progress for the current attempt, written by the
    // spawned upload task as rclone emits `--stats=1s` lines. Shared
    // (Arc<DashMap>) so the snapshot path can read without contending
    // with active uploads. Resets on every spawn (a new attempt is a
    // new transfer that re-uploads from byte zero).
    let in_flight_progress: Arc<DashMap<Inode, u64>> = Arc::new(DashMap::new());

    loop {
        // Bandwidth schedule: how long until the window reopens (0 if open
        // right now or no schedule). Computed once per loop iteration so the
        // deadline calc and dispatch check use a consistent snapshot.
        let secs_until_open = secs_until_window_opens(upload_window);
        let now_tokio = tokio::time::Instant::now();

        // Find the soonest deadline among pending items, factoring in the
        // bandwidth window — non-immediate jobs whose natural `due_at` lands
        // outside the window get pushed to when the window opens, so the
        // sleep_until below doesn't busy-spin re-checking past deadlines.
        // A file being uploaded right now waits for that to finish; two
        // uploads of one file at once would race each other.
        let next_deadline = pending.iter()
            .filter(|(inode, _)| !in_flight_started.contains_key(*inode))
            .map(|(_, p)| effective_due_at(p, upload_window, now_tokio, secs_until_open))
            .min();
        let at_capacity = in_flight.len() >= max_concurrent;

        tokio::select! {
            // Inbound trigger
            Some(trigger) = rx.recv() => {
                // Handle the dashboard snapshot op separately — it doesn't
                // touch the pending map.
                if let UploadTrigger::Snapshot { reply } = trigger {
                    let snapshot = build_queue_snapshot(
                        &pending,
                        &in_flight_started,
                        &in_flight_first_started,
                        &attempts,
                        &in_flight_progress,
                        &db,
                    ).await;
                    let _ = reply.send(snapshot);
                    continue;
                }

                let (inode, window, is_fsync) = match trigger {
                    UploadTrigger::Write { inode } => (inode, debounce,        false),
                    UploadTrigger::Close { inode } => (inode, close_debounce,  false),
                    UploadTrigger::Fsync { inode } => (inode, Duration::ZERO,  true),
                    UploadTrigger::Snapshot { .. } => unreachable!("handled above"),
                };

                let new_due = tokio::time::Instant::now() + window;

                match pending.get_mut(&inode) {
                    Some(entry) => {
                        // Already pending — only move the deadline EARLIER
                        // (Close/Fsync shorten the window, Write resets it).
                        if window == debounce {
                            // Write: reset debounce from now
                            entry.due_at = new_due;
                        } else {
                            // Close/Fsync: shorten to min(current, new)
                            entry.due_at = entry.due_at.min(new_due);
                        }
                        // Once fsync'd, stay fsync'd — never downgrade. A
                        // subsequent Write that arrives mid-flight just adds
                        // bytes; user already said "I care about durability."
                        if is_fsync {
                            entry.immediate = true;
                        }
                        if window == debounce { entry.last_write = tokio::time::Instant::now(); }
                    }
                    None => {
                        pending.insert(inode, PendingUpload {
                            due_at:    new_due,
                            immediate: is_fsync,
                            last_write: tokio::time::Instant::now(),
                        });
                    }
                }
            }

            // A deadline expired — launch upload if under concurrency limit.
            // When at capacity, wait for a completion via join_next instead.
            _ = async {
                if at_capacity {
                    // Don't busy-loop on past deadlines while at capacity.
                    // The join_next arm will fire when a slot opens, then
                    // the next iteration will process the deadline.
                    std::future::pending::<()>().await;
                }
                match next_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None    => std::future::pending().await,
                }
            } => {
                let now = tokio::time::Instant::now();
                // Re-check the window — it may have just opened (sleep_until
                // landed exactly at the boundary) or, conversely, ticked past
                // a non-wrapping window's end while we slept.
                let window_open_now = secs_until_window_opens(upload_window) == 0;
                for (inode, p) in pending.iter_mut() {
                    let quiet_at = p.last_write + OPEN_FILE_QUIET;
                    if !p.immediate && p.due_at <= now && quiet_at > now && open.has_writer(*inode) {
                        p.due_at = quiet_at; // closing the file brings this forward
                    }
                }
                let ready: Vec<Inode> = pending.iter()
                    .filter(|(inode, _)| !in_flight_started.contains_key(*inode))
                    .filter(|(_, p)| {
                        // Job is ready if its debounce has expired AND
                        // (it's an fsync OR the bandwidth window is open).
                        p.due_at <= now && (p.immediate || window_open_now)
                    })
                    .map(|(&inode, _)| inode)
                    .collect();

                for inode in ready {
                    if in_flight.len() >= max_concurrent {
                        break;
                    }
                    pending.remove(&inode);

                    let db_c  = Arc::clone(&db);
                    let be_c  = Arc::clone(&backend);
                    let bs_c  = Arc::clone(&base_store);
                    let sc_c  = Arc::clone(&sync_config);

                    // Set up the per-attempt progress channel. The
                    // upload task pushes raw bytes-uploaded counts; a
                    // small forwarder task copies those into the shared
                    // DashMap the dashboard reads. Bounded channel so a
                    // hung dashboard can never back up rclone's stderr
                    // pipe — we drop progress updates instead.
                    let (prog_tx, mut prog_rx) = mpsc::channel::<u64>(8);
                    let progress_map = Arc::clone(&in_flight_progress);
                    progress_map.insert(inode, 0);
                    tokio::spawn(async move {
                        while let Some(bytes) = prog_rx.recv().await {
                            progress_map.insert(inode, bytes);
                        }
                    });

                    let (ops_c, open_c) = (Arc::clone(&ops), Arc::clone(&open));
                    let task = in_flight.spawn(async move {
                        let result = run_upload(
                            inode, mount_id, &db_c, &be_c, &bs_c, &sc_c,
                            version_retention, prog_tx, &ops_c, &open_c,
                        ).await;
                        (inode, result)
                    });
                    task_inodes.insert(task.id(), inode);
                    let now = Instant::now();
                    in_flight_started.insert(inode, now);
                    // first_started is preserved across retries: only
                    // record on the first entry into the queue.
                    in_flight_first_started.entry(inode).or_insert(now);
                    *attempts.entry(inode).or_insert(0) += 1;
                }
            }

            // Completed upload
            Some(result) = in_flight.join_next_with_id() => {
                let result = match result {
                    Ok((id, r)) => { task_inodes.remove(&id); Ok(r) }
                    Err(e) => Err(e),
                };
                // Helper: the inode has truly left the queue (success,
                // conflict, or fatal — anything that doesn't reschedule
                // a retry). Drops the current-attempt timer, the
                // first-started timer, the attempt counter, and the
                // progress entry. The forwarder task on the prog
                // channel exits naturally when its sender is dropped
                // by `run_upload`'s task ending.
                let clear_all = |inode: Inode,
                                     in_flight_started: &mut HashMap<Inode, Instant>,
                                     in_flight_first_started: &mut HashMap<Inode, Instant>,
                                     attempts: &mut HashMap<Inode, u32>,
                                     in_flight_progress: &Arc<DashMap<Inode, u64>>| {
                    in_flight_started.remove(&inode);
                    in_flight_first_started.remove(&inode);
                    attempts.remove(&inode);
                    in_flight_progress.remove(&inode);
                };

                match result {
                    Ok((inode, Ok(Uploaded::Blocked))) => {
                        in_flight_started.remove(&inode);
                        in_flight_progress.remove(&inode);
                        // Waiting its turn isn't an attempt.
                        if let Some(n) = attempts.get_mut(&inode) { *n = n.saturating_sub(1); }
                        retry_after(&mut pending, inode, Duration::from_millis(500));
                    }
                    Ok((inode, Ok(outcome))) => {
                        clear_all(inode, &mut in_flight_started,
                                  &mut in_flight_first_started,
                                  &mut attempts, &in_flight_progress);
                        if outcome == Uploaded::ChangedMeanwhile {
                            retry_after(&mut pending, inode, close_debounce);
                        }
                        // Best-effort health recovery, mirrors the hydration
                        // path: a failed health write is far less important
                        // than the fact that the upload itself succeeded.
                        if let Err(e) = db.record_upload_success(mount_id).await {
                            debug!(mount_id, "record_upload_success: {e}");
                        }
                        debug!(inode, ?outcome, "upload complete");
                    }
                    Ok((inode, Err(e))) => {
                        in_flight_started.remove(&inode);
                        in_flight_progress.remove(&inode);
                        let entry = match db.get_by_inode(inode).await {
                            Ok(None) => {
                                debug!(inode, "file deleted during upload");
                                clear_all(inode, &mut in_flight_started,
                                          &mut in_flight_first_started,
                                          &mut attempts, &in_flight_progress);
                                continue;
                            }
                            Ok(entry) => entry,
                            Err(db_err) => { warn!(inode, "after failed upload: {db_err}"); None }
                        };
                        // Every failure is retried, only less and less often.
                        // Giving up would leave the file unsynced without
                        // anyone noticing, and even "permanent" errors get
                        // fixed: a full drive, an expired login.
                        let n = attempts.get(&inode).copied().unwrap_or(1);
                        let wait = backoff_secs(n);
                        warn!(inode, attempt = n, retry_in_secs = wait, "upload failed: {e}");
                        if let Err(db_err) = db.fail_queue_job_by_inode(inode, &e.to_string(), wait).await {
                            warn!(inode, "failed to record retry: {db_err}");
                        }
                        if let Err(db_err) = db.record_upload_failure(mount_id, &e.to_string()).await {
                            warn!(mount_id, "record_upload_failure: {db_err}");
                        }
                        // Tell the user once: right away if it needs them,
                        // otherwise when it has been failing for a while.
                        if n == if e.is_retryable() { 5 } else { 1 } {
                            let name = entry.map(|e| e.name).unwrap_or_default();
                            let body = format!("'{name}' is not uploaded yet: {e}\nStratosync keeps trying.");
                            tokio::task::spawn_blocking(move || super::notification::send("stratosync: upload failing", &body));
                        }
                        retry_after(&mut pending, inode, Duration::from_secs(wait));
                    }
                    Err(join_err) => {
                        error!("upload task panicked: {join_err}");
                        if let Some(inode) = task_inodes.remove(&join_err.id()) {
                            in_flight_started.remove(&inode);
                            in_flight_progress.remove(&inode);
                            retry_after(&mut pending, inode, Duration::from_secs(60));
                        }
                    }
                }
            }

            else => break,
        }
    }
}

/// Queue another attempt, unless a newer change already queued one.
fn retry_after(pending: &mut HashMap<Inode, PendingUpload>, inode: Inode, wait: Duration) {
    let now = tokio::time::Instant::now();
    pending.entry(inode).or_insert(PendingUpload { due_at: now + wait, immediate: false, last_write: now });
}

/// Build a QueueStatus snapshot for the dashboard IPC. Looks up each
/// in-flight inode in the DB to fetch its path and size, then folds in
/// the per-attempt timers, the first-attempt timer, attempt count, and
/// live byte progress.
async fn build_queue_snapshot(
    pending: &HashMap<Inode, PendingUpload>,
    in_flight_started: &HashMap<Inode, Instant>,
    in_flight_first_started: &HashMap<Inode, Instant>,
    attempts: &HashMap<Inode, u32>,
    in_flight_progress: &Arc<DashMap<Inode, u64>>,
    db: &Arc<StateDb>,
) -> QueueStatus {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut in_flight: Vec<ActiveUpload> = Vec::with_capacity(in_flight_started.len());
    for (&inode, &started) in in_flight_started {
        let (path, size) = match db.get_by_inode(inode).await {
            Ok(Some(e)) => (e.remote_path, e.size),
            _ => (String::from("(unknown)"), 0),
        };
        let elapsed = started.elapsed().as_secs() as i64;
        // first_started is preserved across retries; if for some reason
        // it's missing (race with completion), fall back to the current
        // attempt's start.
        let first_elapsed = in_flight_first_started.get(&inode)
            .map(|t| t.elapsed().as_secs() as i64)
            .unwrap_or(elapsed);
        let attempt = attempts.get(&inode).copied().unwrap_or(1);
        // bytes_uploaded = None when the backend hasn't reported any
        // progress yet — distinguishes "0 bytes uploaded" from "we
        // don't know." rclone takes 1s for its first stats tick, so
        // sub-second uploads complete with no progress entry.
        let bytes_uploaded = in_flight_progress.get(&inode)
            .map(|v| *v.value());

        in_flight.push(ActiveUpload {
            inode,
            path,
            size_bytes: size,
            started_at_unix: now - elapsed,
            first_started_unix: now - first_elapsed,
            attempt,
            bytes_uploaded,
        });
    }
    QueueStatus {
        pending: pending.len() as u64,
        in_flight,
        // Health fields are populated by the snapshot consumer
        // (collect_mount_status), which holds the StateDb handle. The
        // queue loop deliberately stays out of the DB read path here so
        // it doesn't add latency to its inner select loop.
        consecutive_failures: 0,
        last_error:           None,
        last_failure_unix:    None,
        busy:                 false,
    }
}

async fn run_upload(
    inode:       Inode,
    mount_id:    u32,
    db:          &Arc<StateDb>,
    backend:     &Arc<dyn Backend>,
    base_store:  &Arc<BaseStore>,
    sync_config: &Arc<SyncConfig>,
    version_retention: u32,
    progress:    mpsc::Sender<u64>,
    ops:         &Arc<RemoteOps>,
    open:        &OpenTable,
) -> Result<Uploaded, SyncError> {
    // Load the job spec from DB
    let entry = db.get_by_inode(inode).await
        .map_err(|e| SyncError::Fatal(e.to_string()))?
        .ok_or_else(|| SyncError::NotFound(format!("inode {inode}")))?;

    // Reserve the path, then look again: a rename may have come in between.
    let Some(_reserved) = ops.begin_upload(inode, &entry.remote_path).await? else {
        return Ok(Uploaded::Blocked);
    };
    // Renames and deletes hold this lock too, so they see either no upload
    // or a claimed one, and we never see a file halfway through a move.
    let lock = open.lock(inode).await;
    let entry = match db.get_by_inode(inode).await? {
        Some(e) if e.remote_path == entry.remote_path => e,
        _ => return Ok(Uploaded::Blocked),
    };

    // Conflict files must not be uploaded through the normal path. One that
    // waits for the user's choice only gets its safety copy refreshed.
    if entry.status == SyncStatus::Conflict {
        if entry.cache_path.is_some() {
            drop(lock);
            super::decisions::refresh_copy(
                inode, db, backend, sync_config.conflict_copy_max_size_bytes(), false, Some(progress)).await?;
            return Ok(Uploaded::Done);
        }
        debug!(inode, "skipping upload of conflict file");
        return Ok(Uploaded::Done);
    }

    // Defense in depth: directories don't have a cache_path so they
    // can't be uploaded, even if a stale row in the DB has them
    // marked dirty. `get_pending_uploads` filters these out at the
    // source, but a write/rename trigger could still hand us an
    // invalid inode. Quietly reset to Cached and move on instead of
    // returning a Fatal that spams desktop notifications.
    if entry.kind != stratosync_core::types::FileKind::File {
        debug!(inode, kind = ?entry.kind, "non-file entry queued for upload — resetting to cached");
        if let Err(e) = db.set_status(inode, SyncStatus::Cached).await {
            warn!(inode, "failed to clear non-file dirty status: {e}");
        }
        return Ok(Uploaded::Done);
    }

    // Defensive: if the row is dirty/uploading but cache_path is NULL,
    // the row is in an inconsistent state (historically reachable via
    // setattr/truncate on a never-hydrated file — fixed in
    // v0.13.0-beta.12 with `set_dirty_with_cache_path`, plus a startup
    // sweep that resets pre-fix rows to `remote`). If a brand-new code
    // path ever regresses into this shape, self-heal here instead of
    // looping forever on the fatal handler (which used to set the row
    // back to `dirty` and fire a desktop notification on every cycle).
    let cache_path = match entry.cache_path.clone() {
        Some(cp) => cp,
        None => {
            warn!(inode, path = %entry.remote_path,
                "skipping upload: dirty but no cache_path — resetting to remote");
            if let Err(e) = db.set_status(inode, SyncStatus::Remote).await {
                warn!(inode, "failed to reset to remote after no-cache-path skip: {e}");
            }
            return Ok(Uploaded::Done);
        }
    };

    // Sibling of the NULL-cache_path case: the row names a cache file
    // that is gone from disk. Returning Fatal here looped forever (the
    // fatal handler resets the row to `dirty`, startup re-queues it).
    // With no local content left, the cloud copy is authoritative —
    // revert to `remote` so the next open() re-hydrates. The revert is
    // conditional on the row still naming this path: if a concurrent
    // rename moved the file, the content still exists, so retry and
    // let the next attempt read the new path.
    if !cache_path.exists() {
        let reverted = db.revert_dirty_with_missing_cache(inode, &cache_path).await
            .map_err(|e| SyncError::Fatal(e.to_string()))?;
        if reverted {
            warn!(inode, path = %entry.remote_path, cache_path = %cache_path.display(),
                "skipping upload: cache file missing — reverted to remote; \
                 next open() re-hydrates from the cloud");
            return Ok(Uploaded::Done);
        }
        return Err(SyncError::Transient(format!(
            "cache file missing and row changed underneath: {}", cache_path.display())));
    }

    // Reject symlinks — prevents uploading arbitrary files via cache dir manipulation
    let file_meta = tokio::fs::symlink_metadata(&cache_path).await
        .map_err(SyncError::Io)?;
    if file_meta.file_type().is_symlink() {
        return Err(SyncError::Fatal(format!("cache file is a symlink: {}", cache_path.display())));
    }

    // Mark as UPLOADING before we start. A write from here on turns the row
    // dirty again, which is how we notice it afterwards.
    if !db.claim_upload(inode).await? {
        debug!(inode, status = ?entry.status, "nothing to upload");
        return Ok(Uploaded::Done);
    }
    drop(lock);

    info!(inode, path = %entry.remote_path, "uploading");
    let size = tokio::fs::metadata(&cache_path).await.map_err(SyncError::Io)?.len();
    let result = backend.upload_with_progress(
        &cache_path,
        &entry.remote_path,
        entry.etag.as_deref(),
        progress,
    ).await;

    let meta = match result {
        Ok(meta) => meta,
        Err(SyncError::Conflict { local, remote }) => {
            // Here, not in the queue loop: this can move gigabytes, and the
            // loop has to keep serving every other file.
            warn!(inode, ?local, ?remote, "upload conflict — invoking resolver");
            let has_git = super::conflict::git_available();
            super::conflict::resolve(
                &entry, db, backend, base_store, sync_config, has_git, open,
            ).await.map_err(|e| SyncError::Transient(format!("conflict resolution: {e:#}")))?;
            return changed_meanwhile(db, inode).await;
        }
        Err(e) => return Err(e),
    };
    if db.get_by_inode(inode).await?.is_some_and(|r| r.status == SyncStatus::Conflict) {
        // Renamed onto the name of a waiting conflict during the upload.
        return Ok(Uploaded::ChangedMeanwhile);
    }
    if db.get_by_inode(inode).await?.is_none() {
        // Replaced while uploading: this is the version the new file replaces.
        // First of all, as the size may differ if rclone read the new file.
        // If a rename is under way, wait until the new row is there.
        let _rename = ops.hold().await;
        db.set_base_etag(mount_id, &entry.remote_path, meta.etag.as_deref()).await?;
        return Ok(Uploaded::Done);
    }
    if meta.size != size && changed_meanwhile(db, inode).await? == Uploaded::Done {
        return Err(SyncError::Transient(format!(
            "cloud has {} bytes after uploading {size}", meta.size)));
    }
    if !db.set_uploaded(inode, meta.size, meta.etag.as_deref(), meta.mtime, meta.size).await? {
        info!(inode, path = %entry.remote_path, "changed during upload; uploading again");
        return Ok(Uploaded::ChangedMeanwhile);
    }

    // Versioning: record the just-uploaded content as a historical
    // snapshot. Best-effort — failure here doesn't roll back the upload.
    let max_size = sync_config.base_max_file_size_bytes().unwrap_or(10 * 1024 * 1024);
    if let Err(e) = super::versioning::capture(
        db, base_store, inode, mount_id, &cache_path,
        meta.size, meta.etag.as_deref(),
        VersionSource::AfterUpload,
        max_size, version_retention,
    ).await {
        warn!(inode, "post-upload version snapshot failed: {e}");
    }

    // Snapshot base version for 3-way merge (best-effort)
    if BaseStore::is_text_mergeable(&cache_path, meta.size, max_size, &sync_config.text_extensions) {
        tokio::spawn(super::base::remember(
            Arc::clone(base_store), Arc::clone(db), mount_id, inode, cache_path.clone()));
    }

    info!(inode, path = %entry.remote_path, "upload ok");
    Ok(Uploaded::Done)
}

async fn changed_meanwhile(db: &StateDb, inode: Inode) -> Result<Uploaded, SyncError> {
    Ok(match db.get_by_inode(inode).await? {
        Some(e) if e.status == SyncStatus::Dirty => Uploaded::ChangedMeanwhile,
        _ => Uploaded::Done,
    })
}

#[cfg(test)]
mod tests {
    //! Unit tests for the bandwidth-scheduling helpers.
    //!
    //! End-to-end dispatcher tests would require injecting a clock for
    //! `chrono::Local::now()`, which the codebase doesn't have abstracted
    //! today. The dispatcher's behavior follows mechanically from
    //! `effective_due_at` + the trigger handling, so we test those at the
    //! unit level and rely on the type system for the wiring.
    use super::*;

    fn window(start: u32, end: u32) -> TransferWindow {
        TransferWindow { start_min: start, end_min: end }
    }

    fn pending(due_in: Duration, immediate: bool) -> PendingUpload {
        PendingUpload {
            due_at: tokio::time::Instant::now() + due_in,
            immediate,
            last_write: tokio::time::Instant::now(),
        }
    }

    #[test]
    fn effective_due_at_immediate_bypasses_window() {
        let now = tokio::time::Instant::now();
        let p = pending(Duration::from_secs(1), true);
        // 1 hour until window opens, but immediate=true should ignore it.
        let got = effective_due_at(&p, Some(window(22 * 60, 6 * 60)), now, 3600);
        assert_eq!(got, p.due_at, "fsync'd entry must fire at its natural due_at");
    }

    #[test]
    fn effective_due_at_no_window_uses_natural_deadline() {
        let now = tokio::time::Instant::now();
        let p = pending(Duration::from_secs(5), false);
        let got = effective_due_at(&p, None, now, 0);
        assert_eq!(got, p.due_at);
    }

    #[test]
    fn effective_due_at_window_open_uses_natural_deadline() {
        let now = tokio::time::Instant::now();
        let p = pending(Duration::from_secs(5), false);
        // Window present and open (secs_until_open == 0).
        let got = effective_due_at(&p, Some(window(0, 24 * 60 - 1)), now, 0);
        assert_eq!(got, p.due_at);
    }

    #[test]
    fn effective_due_at_closed_window_pushes_deadline_to_open_time() {
        let now = tokio::time::Instant::now();
        let p = pending(Duration::from_secs(5), false);
        // Job is naturally due in 5s, but the window opens in 600s.
        // Effective deadline must be the LATER of the two — i.e. window-open.
        let got = effective_due_at(&p, Some(window(22 * 60, 6 * 60)), now, 600);
        let expected = now + Duration::from_secs(600);
        assert_eq!(got, expected, "non-immediate job must wait for window open");
    }

    #[test]
    fn effective_due_at_late_natural_deadline_unchanged_inside_closed_window() {
        let now = tokio::time::Instant::now();
        // Natural debounce expires AFTER the window opens — the job should
        // fire at its natural deadline (the window will already be open).
        let p = pending(Duration::from_secs(1200), false);
        let got = effective_due_at(&p, Some(window(22 * 60, 6 * 60)), now, 600);
        assert_eq!(got, p.due_at, "max() picks the later of natural-due and window-open");
    }

    #[tokio::test]
    async fn secs_until_window_opens_returns_zero_for_no_window() {
        assert_eq!(secs_until_window_opens(None), 0);
    }

    #[tokio::test]
    async fn secs_until_window_opens_returns_zero_for_always_open_window() {
        // 12:00–12:00 is the degenerate "always open" form.
        let w = Some(window(12 * 60, 12 * 60));
        assert_eq!(secs_until_window_opens(w), 0);
    }

    // ── build_queue_snapshot semantics ────────────────────────────────

    use stratosync_core::state::{NewFileEntry, StateDb};
    use stratosync_core::types::{FileKind, SyncStatus};
    use std::path::PathBuf;
    use std::time::SystemTime;

    async fn make_db_with_inode(remote_path: &str, size: u64) -> (Arc<StateDb>, u32, Inode) {
        let db = StateDb::in_memory().unwrap();
        db.migrate().await.unwrap();
        let mount_id = db.upsert_mount(
            "test", "gdrive:/", "/mnt/test", "/tmp/cache",
            5 * 1024 * 1024 * 1024, 60,
        ).await.unwrap();
        let root = db.insert_root(&NewFileEntry {
            mount_id, parent: 0, name: "/".into(), remote_path: "/".into(),
            kind: FileKind::Directory, size: 0, mtime: SystemTime::UNIX_EPOCH,
            etag: None, status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        let inode = db.insert_file(&NewFileEntry {
            mount_id, parent: root,
            name: remote_path.trim_start_matches('/').into(),
            remote_path: remote_path.into(),
            kind: FileKind::File, size, mtime: SystemTime::UNIX_EPOCH,
            etag: None, status: SyncStatus::Uploading,
            cache_path: Some(PathBuf::from("/tmp/cache/x")),
            cache_size: Some(size),
        }).await.unwrap();
        (Arc::new(db), mount_id, inode)
    }

    #[tokio::test]
    async fn snapshot_carries_attempt_and_first_started_for_retry() {
        let (db, _mid, inode) = make_db_with_inode("/big.iso", 50_000_000).await;

        // Simulate: first attempt began ~120s ago, current attempt
        // (after retry) began 10s ago, this is attempt #3, and the
        // backend has reported 5 MiB transferred for the current go.
        let now = Instant::now();
        let mut started = HashMap::new();
        started.insert(inode, now - Duration::from_secs(10));
        let mut first = HashMap::new();
        first.insert(inode, now - Duration::from_secs(120));
        let mut attempts = HashMap::new();
        attempts.insert(inode, 3);
        let progress: Arc<DashMap<Inode, u64>> = Arc::new(DashMap::new());
        progress.insert(inode, 5 * 1024 * 1024);

        let snap = build_queue_snapshot(
            &HashMap::new(), &started, &first, &attempts, &progress, &db,
        ).await;

        assert_eq!(snap.in_flight.len(), 1);
        let up = &snap.in_flight[0];
        assert_eq!(up.inode, inode);
        assert_eq!(up.attempt, 3);
        assert_eq!(up.size_bytes, 50_000_000);
        assert_eq!(up.bytes_uploaded, Some(5 * 1024 * 1024));
        // The current-attempt timer says ~10s elapsed, the first-attempt
        // timer says ~120s. Allow ±2s slop for test scheduling.
        let cur_elapsed   = (up.size_bytes as i64).max(0); // suppress unused on size in case
        let _ = cur_elapsed;
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!((now_unix - up.started_at_unix - 10).abs() <= 2,
                "current-attempt elapsed should be ~10s, got {}",
                now_unix - up.started_at_unix);
        assert!((now_unix - up.first_started_unix - 120).abs() <= 2,
                "first-attempt elapsed should be ~120s, got {}",
                now_unix - up.first_started_unix);
    }

    #[tokio::test]
    async fn snapshot_defaults_attempt_to_one_when_map_is_empty() {
        let (db, _mid, inode) = make_db_with_inode("/x.txt", 100).await;
        let mut started = HashMap::new();
        started.insert(inode, Instant::now());
        let progress: Arc<DashMap<Inode, u64>> = Arc::new(DashMap::new());

        let snap = build_queue_snapshot(
            &HashMap::new(), &started,
            &HashMap::new(),    // first_started missing — fall back path
            &HashMap::new(),    // attempts missing — defaults to 1
            &progress, &db,
        ).await;
        let up = &snap.in_flight[0];
        assert_eq!(up.attempt, 1);
        // first_started falls back to current-attempt start when missing
        assert_eq!(up.first_started_unix, up.started_at_unix);
        assert_eq!(up.bytes_uploaded, None,
            "no progress entry → bytes_uploaded is None, not Some(0)");
    }

    // ── run_upload: dirty row whose cache file vanished ───────────────

    async fn run_upload_for_test(db: &Arc<StateDb>, mount_id: u32, inode: Inode)
        -> Result<Uploaded, SyncError>
    {
        run_upload_with(db, mount_id, inode, &OpenTable::default()).await
    }

    async fn run_upload_with(db: &Arc<StateDb>, mount_id: u32, inode: Inode, open: &OpenTable)
        -> Result<Uploaded, SyncError>
    {
        run_upload_to(Arc::new(stratosync_core::backend::mock::MockBackend::default()),
            db, mount_id, inode, open).await
    }

    async fn run_upload_to(backend: Arc<dyn Backend>, db: &Arc<StateDb>, mount_id: u32,
        inode: Inode, open: &OpenTable) -> Result<Uploaded, SyncError>
    {
        let dir = tempfile::tempdir().unwrap();
        let base_store = Arc::new(BaseStore::new(dir.path().join(".bases")).unwrap());
        let (tx, _rx) = mpsc::channel(8);
        run_upload(
            inode, mount_id, db, &backend, &base_store,
            &Arc::new(SyncConfig::default()), 0, tx,
            &RemoteOps::new(mount_id, Arc::clone(db), Arc::clone(&backend)), open,
        ).await
    }

    /// Saved over (by rename) after the upload measured the file, but before
    /// rclone read it. The cloud then has our own new content, which the next
    /// upload took for someone else's change: a conflict with ourselves.
    #[tokio::test]
    async fn file_replaced_during_upload_leaves_the_right_base() {
        let (db, mid, old) = make_db_with_inode("/doc", 3).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("doc");
        std::fs::write(&cache, b"old").unwrap();
        let root = stratosync_core::types::FUSE_ROOT_INODE;
        db.rename_entry(old, root, "doc", "/doc", Some(&cache)).await.unwrap();
        db.set_status(old, SyncStatus::Dirty).await.unwrap();

        let backend = stratosync_core::backend::mock::MockBackend::default();
        let (started, go) = backend.hold_uploads();
        let (db2, b2) = (Arc::clone(&db), backend.clone());
        let upload = tokio::spawn(async move {
            run_upload_to(Arc::new(b2), &db2, mid, old, &OpenTable::default()).await
        });
        started.notified().await;
        db.delete_entry(old).await.unwrap();
        std::fs::write(&cache, b"newer").unwrap();
        let new = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: root, name: "doc".into(), remote_path: "/doc".into(),
            kind: FileKind::File, size: 5, mtime: SystemTime::now(), etag: Some("before".into()),
            status: SyncStatus::Dirty, cache_path: Some(cache), cache_size: Some(5),
        }).await.unwrap();
        go.notify_one();

        assert_eq!(upload.await.unwrap().unwrap(), Uploaded::Done);
        let row = db.get_by_inode(new).await.unwrap().unwrap();
        assert_eq!((row.etag.as_deref(), row.status), (Some("mock-5"), SyncStatus::Dirty));
    }

    /// The same, but the upload ends in the middle of the rename: the old
    /// row is gone and the new one not there yet.
    #[tokio::test]
    async fn upload_ending_during_a_rename_leaves_the_right_base() {
        let (db, mid, old) = make_db_with_inode("/doc", 3).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("doc");
        std::fs::write(&cache, b"old").unwrap();
        let root = stratosync_core::types::FUSE_ROOT_INODE;
        db.rename_entry(old, root, "doc", "/doc", Some(&cache)).await.unwrap();
        db.set_status(old, SyncStatus::Dirty).await.unwrap();

        let mock = stratosync_core::backend::mock::MockBackend::default();
        let (started, go) = mock.hold_uploads();
        let backend: Arc<dyn Backend> = Arc::new(mock);
        let ops = RemoteOps::new(mid, Arc::clone(&db), Arc::clone(&backend));
        let (db2, ops2, bases) = (Arc::clone(&db), Arc::clone(&ops), dir.path().join(".bases"));
        let upload = tokio::spawn(async move {
            run_upload(old, mid, &db2, &backend, &Arc::new(BaseStore::new(bases).unwrap()),
                &Arc::new(SyncConfig::default()), 0, mpsc::channel(8).0, &ops2, &OpenTable::default()).await
        });
        started.notified().await;
        let renaming = ops.hold().await;
        assert_eq!(db.take_entry(old).await.unwrap(), None);
        go.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let new = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: root, name: "doc".into(), remote_path: "/doc".into(),
            kind: FileKind::File, size: 5, mtime: SystemTime::now(), etag: Some("before".into()),
            status: SyncStatus::Dirty, cache_path: Some(cache), cache_size: Some(5),
        }).await.unwrap();
        drop(renaming);

        assert_eq!(upload.await.unwrap().unwrap(), Uploaded::Done);
        assert_eq!(db.get_by_inode(new).await.unwrap().unwrap().etag.as_deref(), Some("mock-3"));
    }

    /// A rename moves the local file and then updates the row. An upload
    /// starting in between saw "local file missing" and dropped the edit.
    #[tokio::test]
    async fn upload_waits_for_a_rename_in_progress() {
        let (db, mid, inode) = make_db_with_inode("/a", 1).await;
        db.set_status(inode, SyncStatus::Dirty).await.unwrap(); // its cache file doesn't exist
        let open = Arc::new(OpenTable::default());
        let renaming = open.lock(inode).await;
        let (db2, open2) = (Arc::clone(&db), Arc::clone(&open));
        let upload = tokio::spawn(async move { run_upload_with(&db2, mid, inode, &open2).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(db.get_by_inode(inode).await.unwrap().unwrap().status, SyncStatus::Dirty);
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("b");
        std::fs::write(&new, b"x").unwrap();
        db.rename_entry(inode, stratosync_core::types::FUSE_ROOT_INODE, "b", "/b", Some(&new)).await.unwrap();
        drop(renaming);
        assert_eq!(upload.await.unwrap().unwrap(), Uploaded::Blocked, "must start over with the new name");
        assert_eq!(db.get_by_inode(inode).await.unwrap().unwrap().status, SyncStatus::Dirty);
    }

    /// Live failure: three 1 GB gdrive videos sat `dirty` for five weeks
    /// with a cache_path whose file was gone. Every daemon restart
    /// re-queued them and every attempt returned
    /// `Fatal("cache file missing")`, whose handler set the row back to
    /// `dirty` — a permanent loop. With no local content, the cloud copy
    /// is authoritative: self-heal to `remote` and report success.
    #[tokio::test]
    async fn run_upload_reverts_dirty_row_whose_cache_file_is_missing() {
        let (db, mid, inode) = make_db_with_inode("/gone.mov", 1_000).await;
        // make_db_with_inode points cache_path at /tmp/cache/x, which
        // does not exist. Flip to dirty, matching the stuck rows.
        db.set_status(inode, SyncStatus::Dirty).await.unwrap();
        assert!(!PathBuf::from("/tmp/cache/x").exists(), "test precondition");

        let r = run_upload_for_test(&db, mid, inode).await;
        assert!(r.is_ok(), "missing cache file must self-heal, not fatal: {r:?}");

        let e = db.get_by_inode(inode).await.unwrap().unwrap();
        assert_eq!(e.status, SyncStatus::Remote);
        assert_eq!(e.cache_path, None);
    }

    #[tokio::test]
    async fn snapshot_reports_zero_bytes_when_progress_is_explicitly_zero() {
        // Distinguishes "we just inserted the progress entry, no bytes
        // moved yet" from "no progress reporting at all (sub-second
        // upload, mock backend, etc)."
        let (db, _mid, inode) = make_db_with_inode("/x.txt", 100).await;
        let mut started = HashMap::new();
        started.insert(inode, Instant::now());
        let progress: Arc<DashMap<Inode, u64>> = Arc::new(DashMap::new());
        progress.insert(inode, 0);

        let snap = build_queue_snapshot(
            &HashMap::new(), &started,
            &HashMap::new(), &HashMap::new(),
            &progress, &db,
        ).await;
        assert_eq!(snap.in_flight[0].bytes_uploaded, Some(0));
    }
}
