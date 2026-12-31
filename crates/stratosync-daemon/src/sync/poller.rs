/// RemotePoller — detects remote changes and updates the local file index.
///
/// Supports two modes:
/// - **Full listing** (default): fetches the full remote listing via rclone,
///   diffs against the DB snapshot using ETags and a generation counter.
/// - **Delta (change token)**: uses provider-specific APIs (e.g. Google Drive
///   Changes) to fetch only what changed since the last poll.
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, error, info, warn};

use stratosync_core::{
    backend::Backend, base_store::BaseStore, ipc::PollerStatus,
    state::{StateDb, VersionSource}, types::*, GlobSet, RemoteMetadata,
};

/// How long the cloud may take to list something we just uploaded.
const JUST_CHANGED_SECS: i64 = 120;

/// How the last listing of the whole mount went.
#[derive(Default)]
struct FullListing { not_before: Option<Instant>, error: Option<String> }

/// Would this path lead out of the mount, or not be a valid file name?
fn is_unsafe(meta: &RemoteMetadata) -> bool {
    unsafe_path(&meta.path) || meta.name.contains('/')
}

pub fn unsafe_path(path: &str) -> bool {
    path.contains('\0') || path.split('/').any(|part| part == ".." || part == ".")
}

/// Delete our copy of something that is gone in the cloud.
async fn remove_local_copy(path: &std::path::Path) {
    if let Err(e) = tokio::fs::remove_file(path).await {
        if e.kind() != std::io::ErrorKind::NotFound { warn!(?path, "removing local copy: {e}"); }
    }
}

/// What the kernel must look up again: an inode, or a name inside a folder.
pub type Stale = (Inode, Option<String>);
pub type Forget = Arc<dyn Fn(Vec<Stale>) + Send + Sync>;

pub struct RemotePoller {
    mount_id:      u32,
    db:            Arc<StateDb>,
    backend:       Arc<dyn Backend>,
    poll_interval: Duration,
    state:         Arc<RwLock<PollerStatus>>,
    ignore:        Arc<GlobSet>,
    base_store:    Arc<BaseStore>,
    /// File size cap for version snapshots — files larger than this are
    /// not snapshotted, to keep the version cache bounded.
    version_max_size:  u64,
    /// `0` disables versioning. Otherwise: keep this many history rows
    /// per inode.
    version_retention: u32,
    /// Path to the on-disk cache root. Needed so we can drop stale
    /// header-cache files when the poller detects a remote change.
    cache_dir:     std::path::PathBuf,
    listing:       Mutex<FullListing>,
    forget:        Forget,
}

impl RemotePoller {
    pub fn new(
        mount_id:      u32,
        db:            Arc<StateDb>,
        backend:       Arc<dyn Backend>,
        poll_interval: Duration,
        ignore:        Arc<GlobSet>,
        base_store:    Arc<BaseStore>,
        version_max_size:  u64,
        version_retention: u32,
        cache_dir:     std::path::PathBuf,
    ) -> Self {
        let mode = if backend.supports_delta() { "delta" } else { "full-listing" };
        let state = Arc::new(RwLock::new(PollerStatus {
            mode: mode.to_string(),
            current_interval_secs: poll_interval.as_secs(),
            ..Default::default()
        }));
        Self {
            mount_id, db, backend, poll_interval, state, ignore,
            base_store, version_max_size, version_retention, cache_dir,
            listing: Default::default(),
            forget: Arc::new(|_| {}),
        }
    }

    /// Call this with everything the kernel may have cached that a change in
    /// the cloud made outdated. Otherwise it keeps serving the old state for
    /// a while, including names that lead to entries we no longer have.
    pub fn on_stale(mut self, forget: Forget) -> Self {
        self.forget = forget;
        self
    }

    async fn forget(&self, stale: Vec<Stale>) -> Result<()> {
        if stale.is_empty() { return Ok(()); }
        let forget = Arc::clone(&self.forget);
        Ok(tokio::task::spawn_blocking(move || forget(stale)).await?)
    }

    /// A path as the kernel knows it: a name in a folder.
    async fn kernel_entry(&self, path: &str) -> Result<Vec<Stale>> {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("/", path));
        Ok(self.db.get_by_remote_path(self.mount_id, dir).await?
            .map_or(vec![], |d| vec![(d.inode, None), (d.inode, Some(name.to_owned()))]))
    }

    /// Expose a handle to the live poller state so the IPC server can
    /// snapshot it without going through the poller's task.
    pub fn state_handle(&self) -> Arc<RwLock<PollerStatus>> {
        Arc::clone(&self.state)
    }

    /// Run the poll loop forever. Call from a dedicated tokio task.
    pub async fn run(self) {
        let use_delta = self.backend.supports_delta();
        let mode = if use_delta { "delta" } else { "full-listing" };
        info!(mount_id = self.mount_id, interval = ?self.poll_interval, mode, "remote poller started");

        let base_interval = self.poll_interval;
        let mut current_interval = base_interval;
        let mut consecutive_failures: u32 = 0;
        let mut first_run = true;

        loop {
            // Poll immediately on first run so the directory tree is
            // populated before the user navigates.
            if first_run {
                first_run = false;
            } else {
                tokio::time::sleep(current_interval).await;
            }
            let result = if use_delta {
                self.poll_once_delta().await
            } else {
                self.poll_once().await
            };
            match result {
                Ok(()) => {
                    if consecutive_failures > 0 {
                        info!(mount_id = self.mount_id, "poll recovered after {} failures", consecutive_failures);
                        current_interval = base_interval;
                        consecutive_failures = 0;
                    }
                    let problem = self.listing.lock().await.error.clone();
                    self.update_state(
                        problem, current_interval, consecutive_failures,
                    ).await;
                }
                Err(e) => {
                    consecutive_failures += 1;
                    if consecutive_failures >= 10 {
                        error!(
                            mount_id = self.mount_id,
                            failures = consecutive_failures,
                            "remote sync halted after {consecutive_failures} consecutive failures; \
                             check rclone auth and network connectivity: {e}"
                        );
                    } else if consecutive_failures >= 3 {
                        // Exponential backoff: double interval, cap at 10 minutes
                        current_interval = (current_interval * 2).min(Duration::from_secs(600));
                        warn!(
                            mount_id = self.mount_id,
                            failures = consecutive_failures,
                            next_in = ?current_interval,
                            "poll failed, backing off: {e}"
                        );
                    } else {
                        warn!(mount_id = self.mount_id, "poll error: {e}");
                    }
                    self.update_state(
                        Some(format!("{e:#}")), current_interval, consecutive_failures,
                    ).await;
                }
            }
        }
    }

    /// Record a poll result (success or failure) into the shared state so
    /// the dashboard can display it.
    async fn update_state(
        &self,
        error: Option<String>,
        interval: Duration,
        failures: u32,
    ) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64).unwrap_or(0);
        let next = now + interval.as_secs() as i64;
        let mut s = self.state.write().await;
        s.last_poll_unix = Some(now);
        s.next_poll_unix = Some(next);
        s.consecutive_failures = failures;
        s.current_interval_secs = interval.as_secs();
        s.last_error = error;
    }

    /// List the whole mount if that is due, but not over and over: it can
    /// take many minutes. Failing is no reason to ignore reported changes
    /// meanwhile, so it is shown in the status instead.
    async fn full_listing_if_due(&self) -> Result<()> {
        if !self.db.full_listing_due(self.mount_id).await? { return Ok(()); }
        let mut state = self.listing.lock().await;
        if state.not_before.is_some_and(|t| t > Instant::now()) { return Ok(()); }
        info!(mount_id = self.mount_id, "listing the whole mount; this can take a while");
        let wait = match self.poll_once().await {
            Ok(()) => {
                self.db.set_full_listing_due(self.mount_id, false).await?;
                info!(mount_id = self.mount_id, "full listing done");
                state.error = None;
                1800
            }
            Err(e) => {
                error!(mount_id = self.mount_id, "full listing failed, will retry; the index may be out of date: {e:#}");
                state.error = Some(format!("full listing failed, will retry: {e:#}"));
                300
            }
        };
        state.not_before = Some(Instant::now() + Duration::from_secs(wait));
        Ok(())
    }

    async fn poll_once(&self) -> Result<()> {
        debug!(mount_id = self.mount_id, "polling remote");

        // ── Phase 1: Fetch remote listing and DB snapshot ────────────────────
        // What we change from here on may be missing from the listing, or
        // still be in it. Don't let that undo our own work.
        let listing_started = SystemTime::now().duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64).unwrap_or(0);
        let deleting_before = self.db.active_tombstones(self.mount_id).await?;
        let remote_result = self.backend.list_recursive("/").await;
        let remote_files = remote_result?;

        const MAX_POLL_ENTRIES: usize = 500_000;
        if remote_files.len() > MAX_POLL_ENTRIES {
            anyhow::bail!(
                "remote listing has {} entries (limit {}); consider selective sync",
                remote_files.len(), MAX_POLL_ENTRIES,
            );
        }

        let db_snapshot = self.db.snapshot_remote_index(self.mount_id).await?;
        let generation = self.db.get_poll_generation(self.mount_id).await? + 1;

        // Load active tombstones for filtering
        let mut tombstones = self.db.active_tombstones(self.mount_id).await?;
        tombstones.extend(deleting_before);

        // ── Phase 2: Diff remote against DB ──────────────────────────────────
        let mut to_upsert: Vec<&RemoteMetadata> = Vec::new();
        let mut unchanged_inodes: Vec<Inode> = Vec::new();
        let mut new_ids: Vec<(String, String)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut skipped_tombstoned = 0usize;
        let mut skipped_unsafe = 0usize;
        let mut skipped_ignored = 0usize;

        for meta in &remote_files {
            // Safety: skip path traversal and null bytes
            if is_unsafe(meta) {
                skipped_unsafe += 1;
                continue;
            }
            // Google Drive allows several files of one name; show the first.
            if !seen.insert(meta.path.as_str()) {
                warn!(path = %meta.path, "several items with this name; showing only one");
                continue;
            }

            // Skip conflict files stored under the conflict namespace.
            // These are tracked in the DB from creation and must not be
            // re-imported as regular files.
            if meta.path.starts_with(CONFLICT_PREFIX) {
                continue;
            }

            // Skip tombstoned paths
            if tombstones.iter().any(|t| meta.path == *t || meta.path.starts_with(&format!("{t}/"))) {
                skipped_tombstoned += 1;
                continue;
            }

            // Selective sync: never index entries matching ignore_patterns.
            // If an entry was already indexed before the pattern was added,
            // bump its generation so phase-3 delete_stale_entries doesn't
            // wipe it. Ignore rules prevent NEW indexing, never retroactively
            // unindex (matches gitignore behavior; reversible).
            if self.ignore.is_match(&meta.path) {
                if let Some(snap) = db_snapshot.get(&meta.path) {
                    unchanged_inodes.push(snap.inode);
                }
                skipped_ignored += 1;
                continue;
            }

            match db_snapshot.get(&meta.path) {
                Some(snap) if snap.local_change_at >= listing_started => {
                    unchanged_inodes.push(snap.inode);
                }
                Some(snap) => {
                    // Entry exists in DB — check if content changed
                    if snap.etag.as_deref() == meta.etag.as_deref()
                        && snap.size == meta.size
                    {
                        // Unchanged — just bump the generation
                        if let Some(id) = meta.item_id.as_ref().filter(|id| snap.item_id.as_ref() != Some(id)) {
                            new_ids.push((meta.path.clone(), id.clone()));
                        }
                        unchanged_inodes.push(snap.inode);
                    } else {
                        // Changed — needs upsert
                        to_upsert.push(meta);
                    }
                }
                None => {
                    // New entry — needs upsert
                    to_upsert.push(meta);
                }
            }
        }

        // ── Phase 2.5: Version-history snapshots ─────────────────────────────
        // Capture pre-replace snapshots for entries that are about to be
        // overwritten by a remote change. Only files currently in `Cached`
        // status have meaningful local content to preserve — Dirty/Uploading
        // produce conflict files via the existing conflict path, and
        // Hydrating/Remote have no committed local content yet.
        if self.version_retention > 0 {
            for meta in &to_upsert {
                let Some(snap) = db_snapshot.get(&meta.path) else { continue };
                if snap.status != SyncStatus::Cached { continue; }
                // Look up the cache_path for this inode. We don't have it in
                // the snapshot (only inode/etag/size/status are there); a
                // single-row fetch is fine — this branch is rare.
                let entry = match self.db.get_by_inode(snap.inode).await {
                    Ok(Some(e)) => e,
                    Ok(None) => continue,
                    Err(e) => return Err(e),
                };
                let Some(cp) = entry.cache_path.as_deref() else { continue };
                if let Err(e) = super::versioning::capture(
                    &self.db, &self.base_store,
                    snap.inode, self.mount_id, cp,
                    entry.size, entry.etag.as_deref(),
                    VersionSource::BeforePoll,
                    self.version_max_size, self.version_retention,
                ).await {
                    warn!(inode = snap.inode, "version snapshot failed: {e}");
                }
            }
        }

        // ── Phase 3: Apply changes ───────────────────────────────────────────

        // Sort upserts by path length (parent directories before children)
        to_upsert.sort_by_key(|m| m.path.len());

        // Cache path → inode for parent resolution
        // Pre-populate from DB snapshot so unchanged dirs resolve correctly
        let mut path_to_inode: HashMap<String, Inode> = db_snapshot.iter()
            .map(|(path, snap)| (path.clone(), snap.inode))
            .collect();

        let old_paths: HashMap<&str, &str> = db_snapshot.iter()
            .filter_map(|(path, snap)| Some((snap.item_id.as_deref()?, path.as_str()))).collect();
        let entry = |known: &HashMap<String, Inode>, path: &str| -> Vec<Stale> {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            let dir = if dir.is_empty() { Some(FUSE_ROOT_INODE) } else { known.get(dir).copied() };
            dir.map_or(vec![], |d| vec![(d, None), (d, Some(name.to_owned()))])
        };
        let mut stale: Vec<Stale> = Vec::new();
        let mut skipped_bad: Vec<&str> = Vec::new();

        for meta in &to_upsert {
            let kind = if meta.is_dir { FileKind::Directory } else { FileKind::File };

            let parent = match meta.path.rfind('/') {
                Some(idx) => {
                    let parent_path = &meta.path[..idx];
                    match path_to_inode.get(parent_path) {
                        Some(i) => *i,
                        // Left out itself, for example by an ignore rule.
                        None => {
                            if !self.ignore.is_match(parent_path) {
                                warn!(path = %meta.path, "left out: its folder is missing from the listing");
                            }
                            continue;
                        }
                    }
                }
                None => FUSE_ROOT_INODE,
            };

            // Full-poll path also goes through the ID-aware upsert.
            // Generation sweep already prunes stale rows here, so the
            // immediate win is smaller than in delta mode, but we
            // still want item_id populated when the backend supplies
            // one (Google Drive file IDs, etc.) so a later switch to
            // delta-mode for that backend doesn't see NULLs.
            let inode = self.db.upsert_remote_file_by_id_or_path(
                self.mount_id, parent, &meta.name, &meta.path,
                kind, meta.size, meta.mtime, meta.etag.as_deref(),
                meta.item_id.as_deref(),
                generation,
            ).await;
            let inode = match inode {
                Ok(inode) => inode,
                // Don't throw away the whole listing for one item.
                Err(e) if stratosync_core::state::is_bad_change(&e) => {
                    error!(path = %meta.path, "skipping a listed item that can't be applied: {e:#}");
                    let old = meta.item_id.as_deref().and_then(|id| old_paths.get(id)).copied();
                    // Still in the cloud, so not to be removed below.
                    unchanged_inodes.extend(old.into_iter().chain([meta.path.as_str()])
                        .filter_map(|p| db_snapshot.get(p)).map(|s| s.inode));
                    skipped_bad.push(meta.path.as_str());
                    continue;
                }
                Err(e) => return Err(e),
            };

            // Drop any pre-fetched header for this inode — the
            // remote content just changed, so the cached bytes are
            // stale. The next reader will fetch fresh ones (or fall
            // through to a range download).
            crate::fuse::header_cache::invalidate_header(&self.cache_dir, inode).await;

            if let Some(old) = meta.item_id.as_deref().and_then(|id| old_paths.get(id)).filter(|p| **p != meta.path) {
                stale.extend(entry(&path_to_inode, old));
            }
            if path_to_inode.insert(meta.path.clone(), inode) != Some(inode) {
                stale.extend(entry(&path_to_inode, &meta.path));
            }
            stale.push((inode, None));
        }

        // Bump generation for unchanged entries (single transaction)
        self.db.batch_mark_generation(&unchanged_inodes, generation).await?;

        // Detect and remove entries absent from remote listing
        let deleted = self.db.delete_stale_entries_before(
            self.mount_id, generation, listing_started,
        ).await?;
        for (_, path, _) in &deleted { stale.extend(entry(&path_to_inode, path)); }
        self.forget(stale).await?;
        if !deleted.is_empty() {
            for &(inode, ref path, ref cache_path) in &deleted {
                info!(inode, path = %path, "remote deletion detected");
                // Clean up local cache file if present
                if let Some(cp) = cache_path { remove_local_copy(cp).await; }
                // And the header file, if any.
                crate::fuse::header_cache::invalidate_header(&self.cache_dir, inode).await;
            }
        }

        // After removing what is gone: an old row may still hold the id.
        self.db.set_item_ids(self.mount_id, &new_ids).await?;

        // Save generation for next poll
        self.db.set_poll_generation(self.mount_id, generation).await?;

        // Clean up expired tombstones
        self.db.cleanup_expired_tombstones().await?;

        if skipped_unsafe > 0 {
            warn!(skipped_unsafe, "entries skipped due to unsafe paths");
        }

        // Mark all directories as listed — safe after a full recursive listing
        // since the complete tree is present in the DB. This prevents FUSE
        // readdir from redundantly calling backend.list() for every directory.
        match self.db.batch_mark_dirs_listed(self.mount_id).await {
            Ok(n) if n > 0 => debug!(n, "directories marked as listed after full poll"),
            Ok(_) => {}
            Err(e) => warn!("batch_mark_dirs_listed failed: {e}"),
        }
        for path in skipped_bad { self.db.relist_parent(self.mount_id, path).await?; }

        debug!(
            mount_id    = self.mount_id,
            total       = remote_files.len(),
            changed     = to_upsert.len(),
            unchanged   = unchanged_inodes.len(),
            deleted     = deleted.len(),
            tombstoned  = skipped_tombstoned,
            ignored     = skipped_ignored,
            "poll complete"
        );
        Ok(())
    }

    /// Start following changes from now on. What happened before, only a full
    /// listing can tell. The token comes first, so that changes made during
    /// the listing are not missed.
    async fn restart_change_feed(&self) -> Result<String> {
        self.db.set_full_listing_due(self.mount_id, true).await?;
        let start = self.backend.get_start_token().await
            .map_err(|e| anyhow::anyhow!("get_start_token: {e}"))?;
        self.db.set_change_token(self.mount_id, &start).await?;
        self.listing.lock().await.not_before = None;
        info!(mount_id = self.mount_id, "following changes from now on");
        Ok(start)
    }

    /// Delta poll: fetch only changes since the last token.
    /// Falls back to full listing on first run or when the token expires.
    async fn poll_once_delta(&self) -> Result<()> {
        debug!(mount_id = self.mount_id, "polling remote (delta mode)");

        let token = match self.db.get_change_token(self.mount_id).await? {
            Some(t) => t,
            None => self.restart_change_feed().await?,
        };
        self.full_listing_if_due().await?;

        // Fetch changes since the stored token
        let (changes, next_token) = match self.backend.changes_since(&token).await {
            Ok(result) => result,
            Err(SyncError::TokenExpired) => {
                warn!(mount_id = self.mount_id, "change token expired; falling back to full listing");
                self.restart_change_feed().await?;
                return self.full_listing_if_due().await;
            }
            Err(e) => return Err(anyhow::anyhow!("changes_since: {e}")),
        };

        if changes.is_empty() {
            debug!(mount_id = self.mount_id, "delta poll: no changes");
            self.db.set_change_token(self.mount_id, &next_token).await?;
            return Ok(());
        }

        // Load tombstones for filtering
        let tombstones = self.db.active_tombstones(self.mount_id).await?;

        let mut added = 0usize;
        let mut deleted = 0usize;
        // Changes to paths our own work is still pending on are left out.
        // Keeping the old token makes the cloud send them again next time.
        let mut postponed = 0usize;
        let ours = |path: &str| tombstones.iter()
            .any(|t| path.strip_prefix(t.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')));

        let total = changes.len();
        let mut round = changes;
        loop {
        let before = round.len();
        // Reported before the folder they are in: try again after the rest.
        let mut waiting: Vec<RemoteMetadata> = Vec::new();
        let mut relist: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for change in &round {
            match change {
                RemoteChange::Relist { dir, item_id } => {
                    relist.entry(dir.clone()).or_default().push(item_id.clone());
                }
                RemoteChange::Unresolved { what } => {
                    warn!(mount_id = self.mount_id, "{what}: can't tell what changed; a full listing will");
                    self.db.set_full_listing_due(self.mount_id, true).await?;
                }
                RemoteChange::Added { meta } | RemoteChange::Modified { meta, .. } => {
                    // Skip conflict namespace
                    if meta.path.starts_with(CONFLICT_PREFIX) {
                        continue;
                    }

                    if ours(&meta.path) {
                        postponed += 1;
                        continue;
                    }

                    // Safety: skip path traversal and null bytes
                    if is_unsafe(meta) {
                        warn!(path = %meta.path, "skipping entry with unsafe path");
                        continue;
                    }

                    // Selective sync: never insert ignored entries. Delta
                    // mode has no generation sweep, so a plain skip is fine.
                    if self.ignore.is_match(&meta.path) {
                        continue;
                    }

                    let parent = match meta.path.rsplit_once('/') {
                        None => FUSE_ROOT_INODE,
                        Some((dir, _)) => match self.db.get_by_remote_path(self.mount_id, dir).await? {
                            Some(dir) => dir.inode,
                            None => { waiting.push(meta.clone()); continue; }
                        },
                    };

                    // What is there now, and where we have this item now.
                    let there = self.db.get_by_remote_path(self.mount_id, &meta.path).await?;
                    let unchanged = there.as_ref().is_some_and(|e| e.etag == meta.etag && e.size == meta.size);
                    let there_inode = there.as_ref().map(|e| e.inode);
                    let mut stale = match self.db.find_deleted_remote(self.mount_id, "", meta.item_id.as_deref()).await? {
                        Some(old) if old.path != meta.path => self.kernel_entry(&old.path).await?,
                        _ => vec![],
                    };

                    // Versioning: snapshot pre-replace content if the
                    // existing entry was cached (same logic as full poll).
                    if self.version_retention > 0 {
                        if let Some(entry) = there.filter(|e| e.status == SyncStatus::Cached) {
                            if let Some(cp) = entry.cache_path.as_deref() {
                                if let Err(e) = super::versioning::capture(
                                    &self.db, &self.base_store,
                                    entry.inode, self.mount_id, cp,
                                    entry.size, entry.etag.as_deref(),
                                    VersionSource::BeforePoll,
                                    self.version_max_size, self.version_retention,
                                ).await {
                                    warn!(inode = entry.inode, "version snapshot failed (delta): {e}");
                                }
                            }
                        }
                    }

                    let kind = if meta.is_dir {
                        FileKind::Directory
                    } else {
                        FileKind::File
                    };

                    // Use the item-ID-aware upsert so renames update
                    // the existing row in place instead of leaving a
                    // stale path behind. OneDrive delta always sends a
                    // stable item ID; falling back to the path match is
                    // a no-op for fresh data and back-compat for any
                    // pre-v0.13 row that hasn't been touched yet.
                    let inode = match self.db.upsert_remote_file_by_id_or_path(
                        self.mount_id, parent, &meta.name, &meta.path,
                        kind, meta.size, meta.mtime, meta.etag.as_deref(),
                        meta.item_id.as_deref(),
                        0, // generation is not used in delta mode
                    ).await {
                        Ok(inode) => inode,
                        // Failing here would repeat on every poll and stop
                        // all syncing from the cloud. List the folder anew.
                        Err(e) if stratosync_core::state::is_bad_change(&e) => {
                            error!(path = %meta.path, "skipping a cloud change that can't be applied: {e:#}");
                            self.db.relist_parent(self.mount_id, &meta.path).await?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };

                    if there_inode != Some(inode) { stale.extend(self.kernel_entry(&meta.path).await?); }
                    if !unchanged { stale.push((inode, None)); }
                    self.forget(stale).await?;

                    // Drop any cached header — content may have changed.
                    crate::fuse::header_cache::invalidate_header(&self.cache_dir, inode).await;

                    added += 1;
                }
                RemoteChange::Deleted { path, item_id } => {
                    let Some(row) = self.db
                        .find_deleted_remote(self.mount_id, path, item_id.as_deref()).await?
                    else { continue };
                    if ours(&row.path) {
                        postponed += 1;
                        continue;
                    }
                    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
                    let age = now - row.local_change_at;
                    // We changed it ourselves, so this may be about the item
                    // our version replaced. Ask what is there now. Not needed
                    // once a poll has recorded our version's own id; asking
                    // about each file would make bulk deletions very slow.
                    if row.local_change_at > 0 && (!row.by_id || age < 600) {
                        let there = if row.is_dir {
                            self.backend.list(&row.path).await.map(|_| ())
                        } else {
                            self.backend.stat(&row.path).await.map(|_| ())
                        };
                        match there {
                            Ok(()) => {
                                self.db.clear_item_id(row.inode).await?;
                                continue;
                            }
                            Err(SyncError::NotFound(_)) => {
                                // A fresh upload may just not be listed yet.
                                if age < JUST_CHANGED_SECS {
                                    postponed += 1;
                                    continue;
                                }
                            }
                            Err(e) => return Err(anyhow::anyhow!("checking deletion of {:?}: {e}", row.path)),
                        }
                    }
                    let stale = self.kernel_entry(&row.path).await?;
                    let removed = self.db.remove_remote_tree(row.inode).await?;
                    self.forget(stale).await?;
                    for (inode, path, cache_path) in removed {
                        info!(inode, path = %path, "remote deletion detected (delta)");
                        if let Some(cp) = cache_path {
                            remove_local_copy(&cp).await;
                        }
                        crate::fuse::header_cache::invalidate_header(&self.cache_dir, inode).await;
                        deleted += 1;
                    }
                }
            }
        }

        if relist.is_empty() && waiting.len() == before {
            // Their folder is not in the index. It will be, with everything
            // in it, once the closest folder we do have is opened.
            for meta in &waiting {
                let mut path = meta.path.as_str();
                while let Some((dir, _)) = path.rsplit_once('/') {
                    if self.db.get_by_remote_path(self.mount_id, dir).await?.is_some() { break; }
                    path = dir;
                }
                debug!(path = %meta.path, "folder unknown; will list {path:?} when needed");
                self.db.relist_parent(self.mount_id, path).await?;
                // It is no longer where we had it.
                if let Some(row) = self.db.find_deleted_remote(self.mount_id, "", meta.item_id.as_deref()).await? {
                    let stale = self.kernel_entry(&row.path).await?;
                    let removed = self.db.remove_remote_tree(row.inode).await?;
                    self.forget(stale).await?;
                    for (_, _, cache_path) in removed {
                        if let Some(cp) = cache_path { remove_local_copy(&cp).await; }
                    }
                }
            }
            break;
        }
        for (dir, ids) in relist {
            match self.backend.list(&dir).await {
                Ok(items) => waiting.extend(items.into_iter()
                    .filter(|m| m.item_id.as_ref().is_some_and(|id| ids.contains(id)))
                    .map(|m| RemoteMetadata { path: crate::fuse::write_ops::join_remote(&dir, &m.name), ..m })),
                Err(SyncError::NotFound(_)) => debug!(dir, "folder to list is gone again"),
                Err(e) => return Err(anyhow::anyhow!("listing {dir:?}: {e}")),
            }
        }
        if waiting.is_empty() { break; }
        round = waiting.into_iter().map(|meta| RemoteChange::Added { meta }).collect();
        }

        if postponed == 0 {
            self.db.set_change_token(self.mount_id, &next_token).await?;
        } else {
            debug!(mount_id = self.mount_id, postponed, "asking for these changes again later");
        }

        // Clean up expired tombstones
        self.db.cleanup_expired_tombstones().await?;

        debug!(
            mount_id = self.mount_id,
            total_changes = total,
            added,
            deleted,
            "delta poll complete"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stratosync_core::{
        backend::mock::MockBackend,
        state::NewFileEntry,
        types::{FileKind, SyncStatus},
        GlobSetBuilder,
    };

    async fn setup(patterns: &[&str]) -> (Arc<StateDb>, u32, MockBackend, Arc<GlobSet>) {
        let db = Arc::new(StateDb::in_memory().unwrap());
        db.migrate().await.unwrap();
        let mount_id = db
            .upsert_mount("test", "mock:/", "/mnt/test", "/tmp/cache", 5 << 30, 60)
            .await
            .unwrap();
        db.insert_root(&NewFileEntry {
            mount_id, parent: 0,
            name: "/".into(), remote_path: "/".into(),
            kind: FileKind::Directory, size: 0,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let mut b = GlobSetBuilder::new();
        for p in patterns {
            b.add(stratosync_core::Glob::new(p).unwrap());
        }
        let ignore = Arc::new(b.build().unwrap());

        (db, mount_id, MockBackend::default(), ignore)
    }

    fn poller(
        mount_id: u32,
        db: Arc<StateDb>,
        backend: MockBackend,
        ignore: Arc<GlobSet>,
    ) -> RemotePoller {
        poller_with_versioning(mount_id, db, backend, ignore, 0)
    }

    fn poller_with_versioning(
        mount_id: u32,
        db: Arc<StateDb>,
        backend: MockBackend,
        ignore: Arc<GlobSet>,
        retention: u32,
    ) -> RemotePoller {
        let backend: Arc<dyn Backend> = Arc::new(backend);
        let bs_dir = tempfile::tempdir().unwrap().keep();
        let bs = Arc::new(BaseStore::new(bs_dir).unwrap());
        let cache_dir = tempfile::tempdir().unwrap().keep();
        RemotePoller::new(
            mount_id, db, backend, Duration::from_secs(60), ignore,
            bs, 10 * 1024 * 1024, retention, cache_dir,
        )
    }

    #[tokio::test]
    async fn poll_skips_ignored_remote_files() {
        let (db, mid, backend, ignore) = setup(&["*.log", "node_modules/**"]).await;

        backend.seed_file("keep.txt", b"hi");
        backend.seed_file("noisy.log", b"trace");
        backend.seed_file("node_modules/lib.js", b"x");
        backend.seed_dir("node_modules");
        backend.seed_dir("src");
        backend.seed_file("src/main.rs", b"fn main(){}");

        let p = poller(mid, Arc::clone(&db), backend, ignore);
        p.poll_once().await.unwrap();

        // Non-ignored files indexed
        assert!(db.get_by_remote_path(mid, "keep.txt").await.unwrap().is_some());
        assert!(db.get_by_remote_path(mid, "src/main.rs").await.unwrap().is_some());

        // Ignored files not indexed
        assert!(db.get_by_remote_path(mid, "noisy.log").await.unwrap().is_none());
        assert!(db.get_by_remote_path(mid, "node_modules/lib.js").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn poll_preserves_already_indexed_entries_that_newly_match() {
        // Regression guard: phase-3 delete_stale_entries would otherwise wipe
        // entries that we silently dropped from the upsert/unchanged sets.
        // Pre-seed the DB with a file, then add an ignore pattern that matches
        // it and run a poll. The entry must survive.

        let (db, mid, backend, _) = setup(&[]).await;

        // First pass: index legacy.log normally.
        backend.seed_file("legacy.log", b"old");
        backend.seed_file("kept.txt", b"keep");
        let p1 = {
            let b = backend.clone();
            poller(mid, Arc::clone(&db), b, Arc::new(GlobSet::empty()))
        };
        p1.poll_once().await.unwrap();
        let before = db.get_by_remote_path(mid, "legacy.log").await.unwrap();
        assert!(before.is_some(), "legacy.log should be indexed by first poll");
        let before_inode = before.unwrap().inode;

        // Second pass: ignore *.log. legacy.log must still be in the DB
        // (preserve-on-ignore), inode unchanged. kept.txt also still there.
        let mut b = GlobSetBuilder::new();
        b.add(stratosync_core::Glob::new("*.log").unwrap());
        let ignore = Arc::new(b.build().unwrap());
        let p2 = poller(mid, Arc::clone(&db), backend, ignore);
        p2.poll_once().await.unwrap();

        let after = db.get_by_remote_path(mid, "legacy.log").await.unwrap();
        assert!(after.is_some(), "legacy.log must NOT be wiped by stale-sweep");
        assert_eq!(after.unwrap().inode, before_inode, "inode must not change");
        assert!(db.get_by_remote_path(mid, "kept.txt").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn poll_captures_version_before_replacing_cached_file() {
        // First poll indexes the file. We then force the entry into Cached
        // state with a real cache file on disk, modify the remote (changing
        // size/etag), and re-poll. The pre-replace snapshot should land in
        // version_history and the blob should exist in BaseStore.
        let (db, mid, backend, ignore) = setup(&[]).await;

        // Stage the cache file ourselves so the entry is plausibly Cached.
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_path = cache_dir.path().join("doc.txt");
        std::fs::write(&cache_path, b"the original content").unwrap();

        backend.seed_file("doc.txt", b"the original content");
        let bs_dir = tempfile::tempdir().unwrap().keep();
        let bs = Arc::new(BaseStore::new(bs_dir.clone()).unwrap());
        let backend_arc: Arc<dyn Backend> = Arc::new(backend.clone());
        let cache_root = tempfile::tempdir().unwrap().keep();
        let p = RemotePoller::new(
            mid, Arc::clone(&db), backend_arc, Duration::from_secs(60),
            Arc::clone(&ignore), Arc::clone(&bs), 10 * 1024 * 1024, 5,
            cache_root,
        );
        p.poll_once().await.unwrap();

        // Mark the indexed entry as Cached with our staged cache file.
        let entry = db.get_by_remote_path(mid, "doc.txt").await.unwrap().unwrap();
        db.set_cached(entry.inode, &cache_path,
            "the original content".len() as u64,
            entry.etag.as_deref(), std::time::SystemTime::now(),
            "the original content".len() as u64,
        ).await.unwrap();

        // Remote changes — size & etag now differ.
        backend.modify_file("doc.txt", b"DIFFERENT REMOTE CONTENT NOW");
        p.poll_once().await.unwrap();

        // The OLD cache content should be in version_history.
        let history = db.list_version_history(entry.inode).await.unwrap();
        assert_eq!(history.len(), 1, "exactly one snapshot — pre-replace");
        assert_eq!(history[0].source, VersionSource::BeforePoll);
        assert_eq!(history[0].file_size, "the original content".len() as u64);

        // And the blob should exist on disk under the BaseStore.
        let blob_path = bs.object_path(&history[0].object_hash);
        assert!(blob_path.exists(), "version blob must be on disk");
        let body = std::fs::read(&blob_path).unwrap();
        assert_eq!(body, b"the original content");
    }

    #[tokio::test]
    async fn poll_skips_version_capture_when_retention_zero() {
        // With retention=0, the poller must NOT capture a snapshot even
        // when a Cached file is being replaced. (Default behavior for
        // mounts that haven't opted into versioning.)
        let (db, mid, backend, ignore) = setup(&[]).await;

        let cache_dir = tempfile::tempdir().unwrap();
        let cache_path = cache_dir.path().join("doc.txt");
        std::fs::write(&cache_path, b"original").unwrap();

        backend.seed_file("doc.txt", b"original");
        let p = poller_with_versioning(mid, Arc::clone(&db),
            backend.clone(), Arc::clone(&ignore), 0); // retention=0
        p.poll_once().await.unwrap();

        let entry = db.get_by_remote_path(mid, "doc.txt").await.unwrap().unwrap();
        db.set_cached(entry.inode, &cache_path, 8, entry.etag.as_deref(),
            std::time::SystemTime::now(), 8).await.unwrap();

        backend.modify_file("doc.txt", b"changed");
        p.poll_once().await.unwrap();

        let history = db.list_version_history(entry.inode).await.unwrap();
        assert!(history.is_empty(), "retention=0 must skip capture entirely");
    }

    #[tokio::test]
    async fn poll_does_not_re_index_ignored_after_remote_modification() {
        let (db, mid, backend, ignore) = setup(&["*.log"]).await;

        backend.seed_file("trace.log", b"v1");
        let p = poller(mid, Arc::clone(&db), backend.clone(), Arc::clone(&ignore));
        p.poll_once().await.unwrap();
        assert!(db.get_by_remote_path(mid, "trace.log").await.unwrap().is_none());

        backend.modify_file("trace.log", b"v2-now-bigger");
        p.poll_once().await.unwrap();
        assert!(
            db.get_by_remote_path(mid, "trace.log").await.unwrap().is_none(),
            "modification of an ignored remote must not insert it"
        );
    }

    // ── Delta-mode rename detection (v0.13 milestone 1) ────────────────────

    #[tokio::test]
    async fn delta_rename_updates_existing_row_in_place() {
        // The exact scenario v0.12.3 self-healed: OneDrive emits
        // Modified-with-new-path for a renamed file (and its parent
        // dir) without a paired Deleted-old-path event. With the new
        // ID-aware upsert, the existing row's remote_path moves in
        // place — the inode survives, no stale row is left behind, no
        // hydration self-heal is needed.
        use stratosync_core::types::{RemoteChange, RemoteMetadata};

        let (db, mid, backend, _) = setup(&[]).await;
        backend.enable_delta();

        // Pre-seed the DB with the file at its OLD path AND tell the
        // backend that's the current state (so the initial poll
        // converges before our rename test).
        backend.seed_dir("old-parent");
        backend.seed_file_with_id(
            "old-parent/big.iso", b"contents",
            Some("od-id-iso"),
        );
        // Boostrap delta — first poll consumes a start token, then
        // we'll feed a rename event.
        let p = poller(mid, Arc::clone(&db), backend.clone(), Arc::new(GlobSet::empty()));
        p.poll_once().await.unwrap();
        db.set_change_token(mid, "mock-bootstrap").await.unwrap();
        db.set_full_listing_due(mid, false).await.unwrap();

        // Verify the bootstrap state.
        let before = db.get_by_remote_path(mid, "old-parent/big.iso").await
            .unwrap().expect("file must be indexed at the old path after bootstrap");
        let inode_before = before.inode;

        // Now simulate the rename: backend emits Modified-with-new-path
        // (the bug is that there's no Deleted for the old path).
        backend.push_change(modified("new-parent", "od-id-dir", true));
        backend.push_change(RemoteChange::Modified {
            old_etag: None,
            meta: RemoteMetadata {
                path:      "new-parent/big.iso".into(),
                name:      "big.iso".into(),
                size:      8,
                mtime:     SystemTime::UNIX_EPOCH,
                is_dir:    false,
                etag:      Some("mock-8".into()),
                checksum:  None,
                mime_type: None,
                item_id:   Some("od-id-iso".into()),
            },
        });

        p.poll_once_delta().await.unwrap();

        // The OLD row must NOT survive — that was the bug. The NEW
        // path must point to the SAME inode (proving in-place rename).
        assert!(db.get_by_remote_path(mid, "old-parent/big.iso").await.unwrap().is_none(),
            "stale row at old path must be gone");
        let after = db.get_by_remote_path(mid, "new-parent/big.iso").await
            .unwrap().expect("renamed file must be indexed at the new path");
        assert_eq!(after.inode, inode_before,
            "rename detected by item_id must preserve the inode");
    }

    #[tokio::test]
    async fn delta_delete_by_item_id_handles_renamed_then_deleted() {
        // The robustness fix from milestone 3. Sequence:
        //   1. Initial state: file at /old-name.txt with item_id "od-id-tmp"
        //   2. Delta event 1 (Modified): same item moved to /new-name.txt
        //   3. Delta event 2 (Deleted): for the same item, but the
        //      backend includes the item_id; the path it carries may
        //      be stale (whichever path the backend last knew). Without
        //      ID-based delete, our path-based match would miss the row
        //      because the row's remote_path is now "new-name.txt".
        //   ⇒ With ID-based delete, we find and remove the right row.
        use stratosync_core::types::{RemoteChange, RemoteMetadata};

        let (db, mid, backend, _) = setup(&[]).await;
        backend.enable_delta();
        backend.seed_file_with_id("old-name.txt", b"x", Some("od-id-tmp"));
        let p = poller(mid, Arc::clone(&db), backend.clone(), Arc::new(GlobSet::empty()));
        p.poll_once().await.unwrap();
        db.set_change_token(mid, "mock-bootstrap").await.unwrap();
        db.set_full_listing_due(mid, false).await.unwrap();

        let inode_before = db.get_by_remote_path(mid, "old-name.txt").await
            .unwrap().expect("file indexed").inode;

        // Rename then delete in the same delta page.
        backend.push_change(RemoteChange::Modified {
            old_etag: None,
            meta: RemoteMetadata {
                path:      "new-name.txt".into(),
                name:      "new-name.txt".into(),
                size:      1,
                mtime:     SystemTime::UNIX_EPOCH,
                is_dir:    false,
                etag:      Some("mock-1".into()),
                checksum:  None,
                mime_type: None,
                item_id:   Some("od-id-tmp".into()),
            },
        });
        backend.push_change(RemoteChange::Deleted {
            // The backend may report whichever path it last knew. Pass
            // the OLD path here on purpose — the test asserts that
            // ID-based matching saves us when the path is stale.
            path:    "old-name.txt".into(),
            item_id: Some("od-id-tmp".into()),
        });

        p.poll_once_delta().await.unwrap();

        // No row remains at either path — the item is gone, regardless
        // of which path the delete event carried.
        assert!(db.get_by_inode(inode_before).await.unwrap().is_none(),
            "the item's row must be deleted via item_id match");
        assert!(db.get_by_remote_path(mid, "new-name.txt").await.unwrap().is_none(),
            "no stale row should remain at the new path either");
    }

    // ── Delta events against rows we changed ourselves ──────────────────

    fn new_row(mid: u32, parent: Inode, path: &str, kind: FileKind, status: SyncStatus) -> NewFileEntry {
        let local = status != SyncStatus::Remote;
        NewFileEntry {
            mount_id: mid, parent, name: path.rsplit('/').next().unwrap().into(), remote_path: path.into(),
            kind, size: 1, mtime: SystemTime::UNIX_EPOCH, etag: Some("e".into()), status,
            cache_path: local.then(|| format!("/nonexistent/{path}").into()), cache_size: local.then_some(1),
        }
    }

    fn modified(path: &str, id: &str, is_dir: bool) -> RemoteChange {
        RemoteChange::Modified { old_etag: None, meta: stratosync_core::types::RemoteMetadata {
            path: path.into(), name: path.rsplit('/').next().unwrap().into(), size: 1,
            mtime: SystemTime::UNIX_EPOCH, is_dir, etag: Some("e2".into()), checksum: None,
            mime_type: None, item_id: Some(id.into()),
        } }
    }
    fn deleted(path: &str, id: &str) -> RemoteChange {
        RemoteChange::Deleted { path: path.into(), item_id: Some(id.into()) }
    }

    async fn delta_setup() -> (Arc<StateDb>, u32, MockBackend, RemotePoller) {
        let (db, mid, backend, ignore) = setup(&[]).await;
        backend.enable_delta();
        db.set_change_token(mid, "t0").await.unwrap();
        db.set_full_listing_due(mid, false).await.unwrap();
        let p = poller(mid, Arc::clone(&db), backend.clone(), ignore);
        (db, mid, backend, p)
    }

    /// Saving by rename replaces an item; the event for the old one must
    /// not remove the new file at the same path, in either order.
    #[tokio::test]
    async fn delta_delete_of_a_replaced_item_keeps_the_new_file() {
        for old_first in [true, false] {
            let (db, mid, backend, p) = delta_setup().await;
            db.insert_file(&new_row(mid, FUSE_ROOT_INODE, "doc", FileKind::File, SyncStatus::Cached)).await.unwrap();
            backend.seed_file("doc", b"new");
            let mut events = vec![deleted("doc", "old-id"), modified("doc", "new-id", false)];
            if !old_first { events.reverse(); }
            for e in events { backend.push_change(e); }
            p.poll_once_delta().await.unwrap();
            assert!(db.get_by_remote_path(mid, "doc").await.unwrap().is_some(), "old_first={old_first}");
        }
    }

    #[tokio::test]
    async fn delta_folder_deletion_removes_contents_but_keeps_unsaved_files() {
        let (db, mid, backend, p) = delta_setup().await;
        for (dir, status) in [("a", SyncStatus::Cached), ("b", SyncStatus::Dirty)] {
            backend.push_change(modified(dir, dir, true));
            p.poll_once_delta().await.unwrap();
            let d = db.get_by_remote_path(mid, dir).await.unwrap().unwrap().inode;
            db.insert_file(&new_row(mid, d, &format!("{dir}/f"), FileKind::File, status)).await.unwrap();
            db.insert_file(&new_row(mid, d, &format!("{dir}/g"), FileKind::File, SyncStatus::Cached)).await.unwrap();
            db.touch_local_change_at(mid, 0).await.unwrap();
            backend.push_change(deleted(dir, dir));
            p.poll_once_delta().await.expect("a deleted folder must not break polling");
        }
        let exists = |path: &'static str| { let db = Arc::clone(&db); async move { db.get_by_remote_path(mid, path).await.unwrap().is_some() } };
        assert!(!exists("a").await && !exists("a/f").await && !exists("b/g").await);
        assert!(exists("b").await && exists("b/f").await, "unsaved edit was dropped");
    }

    /// Skipping a change because our own work on that path is pending must
    /// not lose it: ask for it again next time.
    #[tokio::test]
    async fn delta_token_waits_for_changes_skipped_over_pending_work() {
        let (db, mid, backend, p) = delta_setup().await;
        db.push_remote_op(mid, "rename", "x", Some("y")).await.unwrap();
        backend.push_change(modified("y", "id", false));
        backend.push_change(modified("other", "id2", false));
        p.poll_once_delta().await.unwrap();
        assert_eq!(db.get_change_token(mid).await.unwrap().as_deref(), Some("t0"));
        assert!(db.get_by_remote_path(mid, "other").await.unwrap().is_some(), "other changes still apply");
        let op = db.pending_remote_ops(mid, 1).await.unwrap()[0].id;
        db.complete_queue_job(op).await.unwrap();
        backend.push_change(modified("y", "id", false));
        p.poll_once_delta().await.unwrap();
        assert_ne!(db.get_change_token(mid).await.unwrap().as_deref(), Some("t0"));
    }

    #[tokio::test]
    async fn delta_rename_onto_an_unsaved_file_keeps_the_edit() {
        let (db, mid, backend, p) = delta_setup().await;
        backend.push_change(modified("theirs", "z", false));
        p.poll_once_delta().await.unwrap();
        let mine = db.insert_file(&new_row(mid, FUSE_ROOT_INODE, "mine", FileKind::File, SyncStatus::Dirty)).await.unwrap();
        backend.push_change(modified("mine", "z", false));
        p.poll_once_delta().await.unwrap();
        let e = db.get_by_remote_path(mid, "mine").await.unwrap().unwrap();
        assert_eq!((e.inode, e.status), (mine, SyncStatus::Dirty));
        assert!(db.get_by_remote_path(mid, "theirs").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delta_folder_rename_moves_the_paths_inside() {
        let (db, mid, backend, p) = delta_setup().await;
        backend.push_change(modified("d", "d-id", true));
        p.poll_once_delta().await.unwrap();
        let d = db.get_by_remote_path(mid, "d").await.unwrap().unwrap().inode;
        let f = db.insert_file(&new_row(mid, d, "d/f", FileKind::File, SyncStatus::Cached)).await.unwrap();
        backend.push_change(modified("e", "d-id", true));
        p.poll_once_delta().await.unwrap();
        assert_eq!(db.get_by_inode(f).await.unwrap().unwrap().remote_path, "e/f");
    }

    #[tokio::test]
    async fn full_poll_folder_deletion_does_not_break_polling() {
        let (db, mid, backend, ignore) = setup(&[]).await;
        let d = db.insert_file(&new_row(mid, FUSE_ROOT_INODE, "d", FileKind::Directory, SyncStatus::Remote)).await.unwrap();
        db.insert_file(&new_row(mid, d, "d/f", FileKind::File, SyncStatus::Dirty)).await.unwrap();
        db.insert_file(&new_row(mid, d, "d/g", FileKind::File, SyncStatus::Cached)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await; // rows are "changed now"
        poller(mid, Arc::clone(&db), backend, ignore).poll_once().await.expect("poll");
        assert!(db.get_by_remote_path(mid, "d/g").await.unwrap().is_none());
        assert!(db.get_by_remote_path(mid, "d/f").await.unwrap().is_some());
    }

    /// Two folders swap places by name while both contain `f` and `sub/g`.
    #[tokio::test]
    async fn delta_folder_renamed_over_another_merges_without_losing_edits() {
        for (theirs, ours) in [(SyncStatus::Cached, SyncStatus::Cached), (SyncStatus::Cached, SyncStatus::Dirty),
                               (SyncStatus::Dirty, SyncStatus::Cached), (SyncStatus::Dirty, SyncStatus::Dirty)] {
            let (db, mid, backend, p) = delta_setup().await;
            for (dir, status) in [("old", theirs), ("new", ours)] {
                backend.push_change(modified(dir, dir, true));
                backend.push_change(modified(&format!("{dir}/sub"), &format!("{dir}-sub"), true));
                p.poll_once_delta().await.unwrap();
                for (parent, name) in [(dir.to_string(), "f"), (format!("{dir}/sub"), "g")] {
                    let d = db.get_by_remote_path(mid, &parent).await.unwrap().unwrap().inode;
                    db.insert_file(&new_row(mid, d, &format!("{parent}/{name}"), FileKind::File, status)).await.unwrap();
                }
            }
            backend.push_change(modified("new", "old", true));
            p.poll_once_delta().await.expect("must not break polling");
            assert_ne!(db.get_change_token(mid).await.unwrap().as_deref(), Some("t0"));

            assert!(db.get_by_remote_path(mid, "old").await.unwrap().is_none());
            for (dir, name) in [("new", "f"), ("new/sub", "g")] {
                let d = db.get_by_remote_path(mid, dir).await.unwrap().unwrap();
                let kids = db.list_children(mid, d.inode).await.unwrap();
                let dirty = kids.iter().filter(|k| k.status == SyncStatus::Dirty).count();
                let want = [theirs, ours].iter().filter(|s| **s == SyncStatus::Dirty).count();
                assert_eq!(dirty, want, "unsaved files in {dir} ({theirs:?}, {ours:?})");
                assert!(kids.iter().any(|k| k.name == name));
                assert!(kids.iter().all(|k| k.remote_path == format!("{dir}/{}", k.name)), "{kids:?}");
            }
        }
    }

    /// A change that can't be stored must not hold up all later ones.
    #[tokio::test]
    async fn delta_impossible_change_is_skipped() {
        let (db, mid, backend, p) = delta_setup().await;
        backend.push_change(modified("a", "a", true));
        backend.push_change(modified("a/b", "b", true));
        p.poll_once_delta().await.unwrap();
        db.set_change_token(mid, "t0").await.unwrap();
        backend.push_change(modified("a/b/a", "a", true)); // into itself
        backend.push_change(modified("later", "l", false));
        p.poll_once_delta().await.expect("skip it");
        assert!(db.get_by_remote_path(mid, "later").await.unwrap().is_some());
        assert_ne!(db.get_change_token(mid).await.unwrap().as_deref(), Some("t0"));
    }

    async fn paths(db: &StateDb, mid: u32) -> Vec<String> {
        let mut v: Vec<_> = db.snapshot_remote_index(mid).await.unwrap().into_keys().filter(|p| p != "/" && !p.is_empty()).collect();
        v.sort();
        v
    }

    /// Never put something in the top folder because its own is unknown.
    #[tokio::test]
    async fn delta_child_reported_before_or_without_its_folder() {
        let (db, mid, backend, p) = delta_setup().await;
        backend.push_change(modified("a/b/f", "f", false));
        backend.push_change(modified("a/b", "b", true));
        backend.push_change(modified("a", "a", true));
        backend.push_change(modified("moved", "m", false));
        p.poll_once_delta().await.unwrap();
        backend.push_change(modified("a/lost/x/moved", "m", false));
        backend.push_change(modified("a/lost/x/g", "g", false));
        backend.push_change(modified("wait...what.txt", "w", false));
        p.poll_once_delta().await.unwrap();
        assert_eq!(paths(&db, mid).await, ["a", "a/b", "a/b/f", "wait...what.txt"]);
        let a = db.get_by_remote_path(mid, "a").await.unwrap().unwrap();
        assert!(a.dir_listed.is_none(), "must be listed when opened, to find a/lost");
        assert_ne!(db.get_change_token(mid).await.unwrap().as_deref(), Some("t0"));
    }

    /// A Google document's name for us is only known from a listing.
    #[tokio::test]
    async fn delta_relist_takes_the_name_from_the_listing() {
        let (db, mid, backend, p) = delta_setup().await;
        backend.seed_file_with_id("Letter.docx", b"", Some("doc-id"));
        backend.seed_file("other", b"x");
        backend.push_change(RemoteChange::Relist { dir: "/".into(), item_id: "doc-id".into() });
        backend.push_change(RemoteChange::Relist { dir: "/".into(), item_id: "hidden".into() });
        p.poll_once_delta().await.unwrap();
        assert_eq!(paths(&db, mid).await, ["Letter.docx"]);
    }

    /// A failed full listing stays due and visible; changes still arrive.
    #[tokio::test]
    async fn full_listing_stays_due_until_it_succeeds() {
        let (db, mid, backend, p) = delta_setup().await;
        db.set_full_listing_due(mid, true).await.unwrap();
        backend.seed_file("missed", b"x");
        backend.fail_on("/");
        backend.push_change(modified("new", "n", false));
        p.poll_once_delta().await.unwrap();
        assert_eq!(paths(&db, mid).await, ["new"]);
        assert!(db.full_listing_due(mid).await.unwrap());
        assert!(p.listing.lock().await.error.is_some());

        backend.clear_failures();
        backend.seed_file_with_id("new", b"x", Some("n"));
        p.listing.lock().await.not_before = None;
        p.poll_once_delta().await.unwrap();
        assert_eq!(paths(&db, mid).await, ["missed", "new"]);
        assert!(!db.full_listing_due(mid).await.unwrap());
        assert!(p.listing.lock().await.error.is_none());
        // Ids of rows that were already there and unchanged.
        db.set_item_ids(mid, &[("new".into(), "other".into())]).await.unwrap();
        db.set_full_listing_due(mid, true).await.unwrap();
        p.listing.lock().await.not_before = None;
        p.poll_once_delta().await.unwrap();
        assert_eq!(db.get_item_id(db.get_by_remote_path(mid, "new").await.unwrap().unwrap().inode).await.unwrap().as_deref(), Some("n"));
    }

    /// `a/b` moved onto `a`: the item must not vanish with what it replaces.
    #[tokio::test]
    async fn delta_folder_takes_the_place_of_the_folder_it_was_in() {
        for (status, want) in [(SyncStatus::Cached, vec!["a", "a/b", "a/b/x", "a/f"]),
                               (SyncStatus::Dirty, vec!["a", "a/b", "a/b/x", "a/f", "a/mine"])] {
            let (db, mid, backend, p) = delta_setup().await;
            for (path, id) in [("a", "A"), ("a/b", "B"), ("a/b/b", "BB")] { backend.push_change(modified(path, id, true)); }
            backend.push_change(modified("a/b/f", "F", false));
            backend.push_change(modified("a/b/b/x", "X", false));
            p.poll_once_delta().await.unwrap();
            let a = db.get_by_remote_path(mid, "a").await.unwrap().unwrap().inode;
            db.insert_file(&new_row(mid, a, "a/mine", FileKind::File, status)).await.unwrap();
            let b = db.get_by_remote_path(mid, "a/b").await.unwrap().unwrap().inode;

            backend.push_change(modified("a", "B", true));
            p.poll_once_delta().await.unwrap();
            assert_eq!(paths(&db, mid).await, want, "{status:?}");
            let a = db.get_by_remote_path(mid, "a").await.unwrap().unwrap();
            assert_eq!((a.inode, a.parent), (b, FUSE_ROOT_INODE));
        }
    }

    /// The kernel must not keep names that lead to rows we no longer have.
    #[tokio::test]
    async fn kernel_is_told_what_changed_in_the_cloud() {
        for full in [false, true] {
            let (db, mid, backend, p) = delta_setup().await;
            let told: Arc<std::sync::Mutex<Vec<Stale>>> = Default::default();
            let log = Arc::clone(&told);
            let p = p.on_stale(Arc::new(move |s| log.lock().unwrap().extend(s)));
            let had = |i: Inode, n: Option<&str>| told.lock().unwrap().contains(&(i, n.map(str::to_owned)));
            backend.push_change(modified("deep", "D", true));
            backend.push_change(modified("gone", "G", false));
            backend.push_change(modified("edited", "E", false));
            backend.push_change(modified("same", "S", false));
            p.poll_once_delta().await.unwrap();
            // Found by a listing before its rename was reported.
            db.upsert_remote_file_by_id_or_path(mid, FUSE_ROOT_INODE, "shallow", "shallow", FileKind::Directory,
                0, SystemTime::now(), None, None, 0).await.unwrap();
            let inode = |path: &'static str| { let db = Arc::clone(&db); async move {
                db.get_by_remote_path(mid, path).await.unwrap().unwrap().inode } };
            let (edited, same) = (inode("edited").await, inode("same").await);
            told.lock().unwrap().clear();

            if full {
                let list = [("shallow", "D"), ("edited", "E"), ("same", "S")];
                for (path, id) in list { backend.seed_file_with_id(path, b"longer than before", Some(id)); }
                let row = db.get_by_remote_path(mid, "same").await.unwrap().unwrap();
                backend.set_etag_and_size("same", row.etag, row.size);
                p.poll_once().await.unwrap();
            } else {
                backend.push_change(modified("shallow", "D", true));
                backend.push_change(deleted("", "G"));
                let RemoteChange::Modified { mut meta, old_etag } = modified("edited", "E", false) else { panic!() };
                meta.etag = Some("new".into());
                backend.push_change(RemoteChange::Modified { meta, old_etag });
                backend.push_change(modified("same", "S", false));
                p.poll_once_delta().await.unwrap();
            }
            for name in ["deep", "shallow", "gone"] { assert!(had(FUSE_ROOT_INODE, Some(name)), "{name}, full={full}"); }
            assert!(had(FUSE_ROOT_INODE, None) && had(edited, None), "full={full}");
            assert!(!had(same, None) && !had(FUSE_ROOT_INODE, Some("same")), "full={full}");
        }
    }

    /// Listing a huge drive takes an hour: one odd row must not waste it.
    #[tokio::test]
    async fn full_poll_skips_what_cannot_be_applied() {
        let (db, mid, backend, p) = delta_setup().await;
        let dir = db.insert_file(&new_row(mid, FUSE_ROOT_INODE, "Songs", FileKind::Directory, SyncStatus::Remote)).await.unwrap();
        let mut odd = new_row(mid, dir, "x", FileKind::File, SyncStatus::Remote);
        odd.remote_path = "songs/x".into();
        db.insert_file(&odd).await.unwrap();
        db.touch_local_change_at(mid, 0).await.unwrap();
        backend.seed_dir("Songs");
        for f in ["Songs/x", "Songs/y", "other"] { backend.seed_file(f, b"1"); }

        p.poll_once().await.unwrap();
        for f in ["Songs/y", "other"] { assert!(db.get_by_remote_path(mid, f).await.unwrap().is_some(), "{f}"); }
        // Shown the next time the folder is opened.
        assert!(db.get_by_inode(dir).await.unwrap().unwrap().dir_listed.is_none());
        p.poll_once().await.unwrap();
        assert!(db.get_by_remote_path(mid, "Songs/x").await.unwrap().is_some());
    }
}
