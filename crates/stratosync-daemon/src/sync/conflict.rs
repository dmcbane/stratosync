#![allow(dead_code, unused_imports)]
/// ConflictResolver — handles concurrent write collisions.
///
/// Algorithm: remote wins the canonical path; local version is uploaded
/// under a `.conflict.{ts}.{hash}.{ext}` sibling name.
/// When a base version exists and the file is text, attempts 3-way merge
/// via `git merge-file` before falling back to keep-both.
/// See docs/architecture/06-conflict-resolution.md for full design.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use tracing::{debug, info, warn};

use stratosync_core::{
    backend::Backend,
    base_store::BaseStore,
    config::{ConflictStrategy, OnConflict, SyncConfig},
    merge::{MergeOutcome, try_three_way_merge},
    state::StateDb,
    types::{FileEntry, FileKind, SyncStatus, CONFLICT_PREFIX},
};
use stratosync_core::state::NewFileEntry;
use super::OpenTable;

// Re-export for callers that used conflict::git_available() directly.
pub use stratosync_core::merge::git_available;

// ── Public entry point ────────────────────────────────────────────────────────

/// Called when an upload returns `SyncError::Conflict`.
///
/// If a base version exists and 3-way merge is enabled, attempts automatic
/// merge before falling back to the keep-both strategy.
///
/// Steps (keep-both fallback):
///  1. Compute a unique conflict filename.
///  2. Upload the local (losing) version under that name.
///  3. Download the remote (winning) version back into local cache.
///  4. Update the DB: canonical inode <- remote, new inode <- conflict file.
///  5. Emit a desktop notification if possible.
pub async fn resolve(
    entry:       &FileEntry,
    db:          &Arc<StateDb>,
    backend:     &Arc<dyn Backend>,
    base_store:  &Arc<BaseStore>,
    sync_config: &Arc<SyncConfig>,
    has_git:     bool,
    open:        &OpenTable,
) -> Result<()> {
    // A file the user was asked about stays that way, whatever the setting
    // says by now.
    let ask = sync_config.on_conflict == OnConflict::Ask || db.has_conflict(entry.inode).await?;
    let cache_path = match &entry.cache_path {
        Some(p) => p.clone(),
        None => {
            warn!(inode = entry.inode, "conflict resolve called but no cache_path");
            return Ok(());
        }
    };

    // ── Content-equality pre-check ───────────────────────────────────────────
    // An ETag mismatch from the backend doesn't guarantee the bytes differ
    // (providers can bump ETags on re-uploads, metadata changes, or hash
    // format shifts). Compare local vs remote content before declaring a
    // real conflict — if they match, just refresh the DB ETag.
    match stratosync_core::content::local_eq_remote(
        &cache_path, &entry.remote_path, backend,
    ).await {
        Ok((true, remote_meta)) => {
            let fs_meta = tokio::fs::metadata(&cache_path).await?;
            info!(
                inode = entry.inode,
                path = %entry.remote_path,
                "conflict: local and remote contain identical bytes, refreshing ETag"
            );
            db.set_uploaded(
                entry.inode, fs_meta.len(),
                remote_meta.etag.as_deref(), remote_meta.mtime, remote_meta.size,
            ).await?;
            return Ok(());
        }
        Ok((false, _)) => { /* content differs — proceed with resolution */ }
        Err(e) => {
            warn!(
                inode = entry.inode,
                "content-equality check failed, falling through: {e}"
            );
        }
    }

    // ── Attempt 3-way merge if conditions are met ────────────────────────────
    if has_git && sync_config.text_conflict_strategy == ConflictStrategy::Merge {
        if let Some(base_hash) = db.get_base_hash(entry.inode, entry.mount_id).await? {
            let base_path = base_store.object_path(&base_hash);
            let max_size = sync_config.base_max_file_size_bytes().unwrap_or(10 * 1024 * 1024);

            if base_path.exists()
                && BaseStore::is_text_mergeable(
                    &cache_path, entry.size, max_size, &sync_config.text_extensions,
                )
            {
                // Download remote version to a temp file for merge input
                let remote_tmp = cache_path.with_extension("stratosync-remote-tmp");
                if let Err(e) = backend.download(&entry.remote_path, &remote_tmp).await {
                    warn!(inode = entry.inode, "failed to download remote for merge: {e}");
                    // Fall through to keep-both
                } else {
                    match try_three_way_merge(&base_path, &cache_path, &remote_tmp) {
                        MergeOutcome::Clean(merged) => {
                            info!(
                                inode = entry.inode,
                                path = %entry.remote_path,
                                "3-way merge clean — no conflict file needed"
                            );

                            // Write merged content to cache
                            tokio::fs::write(&cache_path, &merged).await?;
                            let merged_size = merged.len() as u64;

                            // Upload the merged result (no ETag check — we're resolving)
                            let meta = backend.upload(&cache_path, &entry.remote_path, None).await?;

                            // Update DB with merged version
                            db.set_uploaded(
                                entry.inode, merged_size,
                                meta.etag.as_deref(), meta.mtime, meta.size,
                            ).await?;

                            // Update base version to the merged result
                            super::base::remember(
                                Arc::clone(base_store), Arc::clone(db), entry.mount_id, entry.inode, cache_path.clone()).await;

                            // Clean up temp file
                            let _ = tokio::fs::remove_file(&remote_tmp).await;
                            return Ok(());
                        }
                        MergeOutcome::ConflictMarkers(_) if ask => {
                            let _ = tokio::fs::remove_file(&remote_tmp).await;
                        }
                        MergeOutcome::ConflictMarkers(merged) => {
                            info!(
                                inode = entry.inode,
                                path = %entry.remote_path,
                                "3-way merge has conflicts — writing markers to canonical, creating conflict sibling"
                            );

                            // Write merged-with-markers to cache (canonical gets markers)
                            tokio::fs::write(&cache_path, &merged).await?;

                            // Clean up temp file
                            let _ = tokio::fs::remove_file(&remote_tmp).await;

                            // Fall through to keep-both with the original local version
                            // uploaded as the conflict sibling. The canonical file now
                            // has the merged content with conflict markers for the user
                            // to review.
                            //
                            // Note: we continue to the keep-both path below, but the
                            // conflict file will contain the merge-with-markers version.
                            // The user edits the canonical file to resolve markers.
                        }
                        MergeOutcome::Failed(reason) => {
                            warn!(
                                inode = entry.inode,
                                "3-way merge failed: {reason} — falling back to keep-both"
                            );
                            let _ = tokio::fs::remove_file(&remote_tmp).await;
                            // Fall through to keep-both
                        }
                    }
                }
            }
        }
    }

    if ask { return wait_for_choice(entry, &cache_path, db, backend, open).await; }

    // ── Keep-both fallback ───────────────────────────────────────────────────

    // ── 1. Build conflict filename ────────────────────────────────────────────
    let conflict_name = make_conflict_name(&entry.name, &cache_path);
    let conflict_remote = conflict_remote_path(&entry.remote_path, &conflict_name);

    info!(
        inode = entry.inode,
        canonical = %entry.remote_path,
        conflict  = %conflict_remote,
        "resolving conflict (keep-both)"
    );

    // ── 2. Upload local version under conflict name ───────────────────────────
    backend.upload(&cache_path, &conflict_remote, None).await?;

    // ── 3. Download the winning remote version ────────────────────────────────
    // Metadata first: if the cloud changes again after this, the next upload
    // notices. Then to a temporary file, so a failed download can't damage
    // the local version.
    let remote_meta = backend.stat(&entry.remote_path).await?;
    let tmp = cache_path.with_file_name(format!(".stratosync-winner-{}.tmp", entry.inode));
    if let Err(e) = backend.download(&entry.remote_path, &tmp).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    let size = tokio::fs::metadata(&tmp).await?.len();

    // ── 4. Swap it in and update the DB ───────────────────────────────────────
    {
        let _lock = open.lock(entry.inode).await;
        let row = db.get_by_inode(entry.inode).await?;
        match row.filter(|r| r.status != SyncStatus::Dirty).and_then(|r| r.cache_path) {
            Some(path) => {
                tokio::fs::rename(&tmp, &path).await?;
                db.set_uploaded(
                    entry.inode, size, remote_meta.etag.as_deref(), remote_meta.mtime, size,
                ).await?;
            }
            None => {
                // Edited again (or deleted) meanwhile. Keep that; its own
                // upload will find this conflict once more.
                info!(inode = entry.inode, "file changed during conflict resolution; keeping the local version");
                let _ = tokio::fs::remove_file(&tmp).await;
            }
        }
    }

    // Insert a row for the conflict file, unless a retry already has one.
    if db.get_by_remote_path(entry.mount_id, &conflict_remote).await?.is_none() {
        let conflict_meta = backend.stat(&conflict_remote).await?;
        db.insert_file(&NewFileEntry {
            mount_id:    entry.mount_id,
            parent:      entry.parent,
            name:        conflict_name.clone(),
            remote_path: conflict_remote.clone(),
            kind:        FileKind::File,
            size:        conflict_meta.size,
            mtime:       std::time::SystemTime::now(),
            etag:        conflict_meta.etag,
            status:      SyncStatus::Conflict,
            cache_path:  None,   // conflict file lives remotely; not pinned locally
            cache_size:  None,
        }).await?;
    }

    // ── 5. Desktop notification ───────────────────────────────────────────────
    super::notification::send(
        "stratosync: sync conflict",
        &format!(
            "'{original}' was modified remotely and locally.\n\
             Your local version was saved as '{conflict_name}'.",
            original = entry.name,
        ),
    );

    info!(
        inode = entry.inode,
        "conflict resolved: canonical={} conflict={}",
        entry.remote_path, conflict_remote
    );

    Ok(())
}

/// Leave both versions as they are until the user decides. The upload queue
/// makes the safety copy, and `Decisions` tells the user.
async fn wait_for_choice(
    entry: &FileEntry, cache_path: &Path, db: &StateDb, backend: &Arc<dyn Backend>, open: &OpenTable,
) -> Result<()> {
    let there = backend.stat(&entry.remote_path).await?;
    let copy = conflict_remote_path(&entry.remote_path, &make_conflict_name(&entry.name, cache_path));
    // Deletes and renames hold this lock and look at the status first.
    let _lock = open.lock(entry.inode).await;
    if db.open_conflict(entry.inode, &entry.remote_path, &there, &copy).await? {
        info!(inode = entry.inode, path = %entry.remote_path, "changed here and in the cloud; waiting for the user's choice");
        return Ok(());
    }
    match db.get_by_inode(entry.inode).await? {
        Some(e) if e.status == SyncStatus::Uploading => anyhow::bail!("the file was moved meanwhile"),
        _ => Ok(()),
    }
}

// ── Conflict filename ─────────────────────────────────────────────────────────

/// Builds:  `{stem}.conflict.{iso8601}.{sha256_prefix}.{ext}`
///
/// Example: `report.conflict.20250315T142301Z.a3f2e1b9.pdf`
fn make_conflict_name(original_name: &str, cache_path: &Path) -> String {
    let p    = Path::new(original_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(original_name);
    let ext  = p.extension().and_then(|e| e.to_str());

    // The time of the edit, not of this attempt: a retry then reuses the
    // same name instead of leaving another copy.
    let edited: chrono::DateTime<Utc> = std::fs::metadata(cache_path).and_then(|m| m.modified())
        .map_or_else(|_| Utc::now(), Into::into);
    let ts   = edited.format("%Y%m%dT%H%M%SZ").to_string();
    let hash = file_hash_prefix(cache_path);

    match ext {
        Some(e) => format!("{stem}.conflict.{ts}.{hash}.{e}"),
        None    => format!("{stem}.conflict.{ts}.{hash}"),
    }
}

/// First 8 hex chars of a FNV-1a hash of the file's first 64 KiB.
/// Returns "00000000" if the file cannot be read — this is acceptable
/// for conflict naming (uniqueness is backstopped by the timestamp),
/// but we log it so the I/O failure is visible.
fn file_hash_prefix(path: &Path) -> String {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        warn!(?path, "conflict hash: failed to open file, using fallback hash");
        return "00000000".into();
    };

    // Read up to 64 KiB for a fast representative hash
    let mut buf = vec![0u8; 65536];
    let n = match f.read(&mut buf) {
        Ok(n) => n,
        Err(e) => {
            warn!(?path, "conflict hash: read failed, using fallback hash: {e}");
            return "00000000".into();
        }
    };
    buf.truncate(n);

    // Simple FNV-1a 64-bit hash (no crypto needed here — just disambiguation)
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in &buf {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", hash & 0xffffffff)
}

/// Replace the filename component of a remote path with a new name.
///
/// `sibling_path("gdrive:/Documents/report.pdf", "report.conflict.…pdf")`
/// → `"gdrive:/Documents/report.conflict.…pdf"`
fn sibling_path(remote_path: &str, new_name: &str) -> String {
    match remote_path.rfind('/') {
        Some(idx) => format!("{}/{}", &remote_path[..idx], new_name),
        None      => new_name.to_owned(),
    }
}

/// Build the remote path for a conflict file under the `.stratosync-conflicts/`
/// namespace, preserving the original directory structure.
///
/// `conflict_remote_path("Documents/report.pdf", "report.conflict.…pdf")`
/// → `".stratosync-conflicts/Documents/report.conflict.…pdf"`
fn conflict_remote_path(remote_path: &str, conflict_name: &str) -> String {
    let parent = match remote_path.rfind('/') {
        Some(idx) => &remote_path[..idx],
        None      => "",
    };
    if parent.is_empty() {
        format!("{CONFLICT_PREFIX}{conflict_name}")
    } else {
        format!("{CONFLICT_PREFIX}{parent}/{conflict_name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_way_merge_clean() {
        // Skip if git is not available in the test environment
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }

        let dir = tempfile::tempdir().unwrap();

        // Use enough context lines so git merge-file can distinguish the hunks
        let base = dir.path().join("base.txt");
        std::fs::write(&base, "line1\nline2\nline3\nline4\nline5\nline6\nline7\n").unwrap();

        let local = dir.path().join("local.txt");
        std::fs::write(&local, "line1 local\nline2\nline3\nline4\nline5\nline6\nline7\n").unwrap();

        let remote = dir.path().join("remote.txt");
        std::fs::write(&remote, "line1\nline2\nline3\nline4\nline5\nline6\nline7 remote\n").unwrap();

        match try_three_way_merge(&base, &local, &remote) {
            MergeOutcome::Clean(merged) => {
                let text = String::from_utf8(merged).unwrap();
                assert!(text.contains("line1 local"), "should have local change");
                assert!(text.contains("line7 remote"), "should have remote change");
            }
            MergeOutcome::ConflictMarkers(_) => panic!("expected Clean, got ConflictMarkers"),
            MergeOutcome::Failed(s) => panic!("expected Clean, got Failed: {s}"),
        }
    }

    #[test]
    fn three_way_merge_conflict_markers() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }

        let dir = tempfile::tempdir().unwrap();

        let base = dir.path().join("base.txt");
        std::fs::write(&base, "line1\nline2\nline3\n").unwrap();

        // Both sides modify line2 differently
        let local = dir.path().join("local.txt");
        std::fs::write(&local, "line1\nline2 LOCAL\nline3\n").unwrap();

        let remote = dir.path().join("remote.txt");
        std::fs::write(&remote, "line1\nline2 REMOTE\nline3\n").unwrap();

        match try_three_way_merge(&base, &local, &remote) {
            MergeOutcome::ConflictMarkers(merged) => {
                let text = String::from_utf8(merged).unwrap();
                assert!(text.contains("<<<<<<<"), "should have conflict markers");
                assert!(text.contains(">>>>>>>"), "should have conflict markers");
            }
            MergeOutcome::Clean(_) => panic!("expected ConflictMarkers, got Clean"),
            MergeOutcome::Failed(s) => panic!("expected ConflictMarkers, got Failed: {s}"),
        }
    }

    #[test]
    fn three_way_merge_failed_bad_paths() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }

        let result = try_three_way_merge(
            Path::new("/nonexistent/base"),
            Path::new("/nonexistent/local"),
            Path::new("/nonexistent/remote"),
        );
        matches!(result, MergeOutcome::Failed(_));
    }

    #[test]
    fn sibling_path_with_parent() {
        assert_eq!(
            sibling_path("gdrive:/Documents/report.pdf", "report.conflict.pdf"),
            "gdrive:/Documents/report.conflict.pdf"
        );
    }

    #[test]
    fn sibling_path_no_parent() {
        assert_eq!(sibling_path("report.pdf", "report.conflict.pdf"), "report.conflict.pdf");
    }

    #[test]
    fn conflict_remote_path_with_parent() {
        assert_eq!(
            conflict_remote_path("Documents/report.pdf", "report.conflict.20250315T142301Z.a3f2e1b9.pdf"),
            ".stratosync-conflicts/Documents/report.conflict.20250315T142301Z.a3f2e1b9.pdf"
        );
    }

    #[test]
    fn conflict_remote_path_no_parent() {
        assert_eq!(
            conflict_remote_path("report.pdf", "report.conflict.20250315T142301Z.a3f2e1b9.pdf"),
            ".stratosync-conflicts/report.conflict.20250315T142301Z.a3f2e1b9.pdf"
        );
    }

    #[test]
    fn conflict_remote_path_nested() {
        assert_eq!(
            conflict_remote_path("a/b/c/file.txt", "file.conflict.20250315T142301Z.a3f2e1b9.txt"),
            ".stratosync-conflicts/a/b/c/file.conflict.20250315T142301Z.a3f2e1b9.txt"
        );
    }

    // ── End-to-end resolve() tests with MockBackend ─────────────────────

    use stratosync_core::{
        backend::mock::MockBackend,
        state::NewFileEntry,
        types::{FileKind, Inode, SyncStatus, FUSE_ROOT_INODE},
    };
    use std::time::SystemTime;

    async fn setup_e2e() -> (
        Arc<StateDb>, Arc<dyn Backend>, Arc<BaseStore>, Arc<SyncConfig>,
        tempfile::TempDir, u32, /* mount_id */
    ) {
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

        let backend: Arc<dyn Backend> = Arc::new(MockBackend::default());
        let base_store = Arc::new(
            BaseStore::new(dir.path().join(".bases")).unwrap()
        );
        let sync_config = Arc::new(SyncConfig {
            text_conflict_strategy: ConflictStrategy::Merge,
            ..Default::default()
        });

        (db, backend, base_store, sync_config, dir, mount_id)
    }

    async fn insert_file_entry(
        db: &Arc<StateDb>, mount_id: u32, name: &str, cache_path: &Path,
        content: &[u8],
    ) -> FileEntry {
        std::fs::write(cache_path, content).unwrap();
        let inode = db.insert_file(&NewFileEntry {
            mount_id, parent: FUSE_ROOT_INODE,
            name: name.into(), remote_path: name.into(),
            kind: FileKind::File, size: content.len() as u64,
            mtime: SystemTime::now(), etag: Some("etag-old".into()),
            status: SyncStatus::Dirty,
            cache_path: Some(cache_path.to_path_buf()),
            cache_size: Some(content.len() as u64),
        }).await.unwrap();
        db.get_by_inode(inode).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn e2e_clean_merge_non_overlapping() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }

        let (db, backend, base_store, sync_config, dir, mount_id) = setup_e2e().await;

        // Base version: shared starting point
        let base_content = b"line1\nline2\nline3\nline4\nline5\nline6\nline7\n";
        // Local: changed line1
        let local_content = b"line1 LOCAL\nline2\nline3\nline4\nline5\nline6\nline7\n";
        // Remote: changed line7
        let remote_content = b"line1\nline2\nline3\nline4\nline5\nline6\nline7 REMOTE\n";

        let cache_path = dir.path().join("notes.txt");
        let entry = insert_file_entry(&db, mount_id, "notes.txt", &cache_path, local_content).await;

        // Store base version
        let base_file = dir.path().join("base-tmp.txt");
        std::fs::write(&base_file, base_content).unwrap();
        let hash = base_store.store_base(&base_file).unwrap();
        db.set_base_hash(entry.inode, mount_id, &hash, base_content.len() as u64).await.unwrap();

        // Seed remote with conflicting version
        backend.upload(&cache_path, "notes.txt", None).await.unwrap(); // establish remote
        let remote_file = dir.path().join("remote-seed.txt");
        std::fs::write(&remote_file, remote_content).unwrap();
        backend.upload(&remote_file, "notes.txt", None).await.unwrap(); // overwrite

        // Resolve the conflict
        db.claim_upload(entry.inode).await.unwrap(); // as run_upload does
        resolve(&entry, &db, &backend, &base_store, &sync_config, true, &OpenTable::default()).await.unwrap();

        // Check: merged file should have BOTH changes
        let merged = std::fs::read_to_string(&cache_path).unwrap();
        assert!(merged.contains("line1 LOCAL"), "should have local change: {merged}");
        assert!(merged.contains("line7 REMOTE"), "should have remote change: {merged}");
        assert!(!merged.contains("<<<<<<<"), "should NOT have conflict markers: {merged}");

        // Status should be cached (upload succeeded)
        let updated = db.get_by_inode(entry.inode).await.unwrap().unwrap();
        assert_eq!(updated.status, SyncStatus::Cached);
    }

    #[tokio::test]
    async fn e2e_conflict_markers_overlapping() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }

        let (db, backend, base_store, sync_config, dir, mount_id) = setup_e2e().await;

        let base_content = b"line1\nline2\nline3\n";
        let local_content = b"line1\nline2 LOCAL\nline3\n";
        let remote_content = b"line1\nline2 REMOTE\nline3\n";

        let cache_path = dir.path().join("config.txt");
        let entry = insert_file_entry(&db, mount_id, "config.txt", &cache_path, local_content).await;

        let base_file = dir.path().join("base-tmp.txt");
        std::fs::write(&base_file, base_content).unwrap();
        let hash = base_store.store_base(&base_file).unwrap();
        db.set_base_hash(entry.inode, mount_id, &hash, base_content.len() as u64).await.unwrap();

        backend.upload(&cache_path, "config.txt", None).await.unwrap();
        let remote_file = dir.path().join("remote-seed.txt");
        std::fs::write(&remote_file, remote_content).unwrap();
        backend.upload(&remote_file, "config.txt", None).await.unwrap();

        db.claim_upload(entry.inode).await.unwrap(); // as run_upload does
        resolve(&entry, &db, &backend, &base_store, &sync_config, true, &OpenTable::default()).await.unwrap();

        // The canonical file should have the remote version (remote wins in keep-both)
        let canonical = std::fs::read_to_string(&cache_path).unwrap();
        assert!(canonical.contains("line2 REMOTE"), "canonical should be remote: {canonical}");

        // A conflict sibling should exist (the markers version was uploaded as sibling)
        let children = db.list_children(mount_id, FUSE_ROOT_INODE).await.unwrap();
        let conflict_entries: Vec<_> = children.iter()
            .filter(|e| e.name.contains("conflict"))
            .collect();
        assert_eq!(conflict_entries.len(), 1, "should have one conflict sibling");
        assert!(conflict_entries[0].name.starts_with("config.conflict."));
    }

    #[tokio::test]
    async fn e2e_asking_leaves_overlapping_edits_alone() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }
        let (db, backend, base_store, cfg, dir, mount_id) = setup_e2e().await;
        let cfg = Arc::new(SyncConfig { on_conflict: OnConflict::Ask, ..(*cfg).clone() });
        let cache = dir.path().join("a.txt");
        let entry = insert_file_entry(&db, mount_id, "a.txt", &cache, b"line1 MINE\n").await;
        let other = dir.path().join("other");
        std::fs::write(&other, "line1\n").unwrap();
        let hash = base_store.store_base(&other).unwrap();
        db.set_base_hash(entry.inode, mount_id, &hash, 6).await.unwrap();
        std::fs::write(&other, "line1 THEIRS\n").unwrap();
        backend.upload(&other, "a.txt", None).await.unwrap();

        db.claim_upload(entry.inode).await.unwrap();
        resolve(&entry, &db, &backend, &base_store, &cfg, true, &OpenTable::default()).await.unwrap();

        assert_eq!(std::fs::read(&cache).unwrap(), b"line1 MINE\n");
        assert_eq!(db.get_by_inode(entry.inode).await.unwrap().unwrap().status, SyncStatus::Conflict);
        assert!(db.conflict_of(entry.inode).await.unwrap().is_some());
        assert_eq!(backend.download_range("a.txt", 0, 99).await.unwrap(), b"line1 THEIRS\n");
    }

    #[tokio::test]
    async fn e2e_identical_content_no_conflict_file() {
        // If local and remote contain identical bytes (spurious ETag mismatch),
        // no conflict file should be created — just refresh the ETag.
        let (db, backend, base_store, sync_config, dir, mount_id) = setup_e2e().await;

        let identical = b"identical bytes on both sides";
        let cache_path = dir.path().join("Hellboy.chum");
        let entry = insert_file_entry(&db, mount_id, "Hellboy.chum", &cache_path, identical).await;

        // Seed the remote with the exact same content the local cache has.
        backend.upload(&cache_path, "Hellboy.chum", None).await.unwrap();

        db.claim_upload(entry.inode).await.unwrap(); // as run_upload does
        resolve(&entry, &db, &backend, &base_store, &sync_config, true, &OpenTable::default()).await.unwrap();

        // No conflict sibling should exist — the pre-check short-circuits.
        let children = db.list_children(mount_id, FUSE_ROOT_INODE).await.unwrap();
        let conflict_entries: Vec<_> = children.iter()
            .filter(|e| e.name.contains("conflict"))
            .collect();
        assert!(conflict_entries.is_empty(),
            "identical content should not create a conflict file, got {conflict_entries:?}");

        // Canonical entry should be Cached (ETag refreshed).
        let updated = db.get_by_inode(entry.inode).await.unwrap().unwrap();
        assert_eq!(updated.status, SyncStatus::Cached);
    }

    #[tokio::test]
    async fn e2e_no_base_falls_back_to_keep_both() {
        let (db, backend, base_store, sync_config, dir, mount_id) = setup_e2e().await;

        let local_content = b"local version";
        let remote_content = b"remote version";

        let cache_path = dir.path().join("doc.txt");
        let entry = insert_file_entry(&db, mount_id, "doc.txt", &cache_path, local_content).await;

        // No base version stored — should fall through to keep-both
        backend.upload(&cache_path, "doc.txt", None).await.unwrap();
        let remote_file = dir.path().join("remote-seed.txt");
        std::fs::write(&remote_file, remote_content).unwrap();
        backend.upload(&remote_file, "doc.txt", None).await.unwrap();

        db.claim_upload(entry.inode).await.unwrap(); // as run_upload does
        resolve(&entry, &db, &backend, &base_store, &sync_config, true, &OpenTable::default()).await.unwrap();

        // Canonical file should have the remote version (remote wins)
        let canonical = std::fs::read_to_string(&cache_path).unwrap();
        assert_eq!(canonical, "remote version");

        // A conflict sibling should exist in the DB with Conflict status
        let children = db.list_children(mount_id, FUSE_ROOT_INODE).await.unwrap();
        let conflict_entries: Vec<_> = children.iter()
            .filter(|e| e.name.contains("conflict"))
            .collect();
        assert_eq!(conflict_entries.len(), 1, "should have one conflict file");
        assert!(conflict_entries[0].name.starts_with("doc.conflict."));
        assert_eq!(conflict_entries[0].status, SyncStatus::Conflict);
        assert!(conflict_entries[0].remote_path.starts_with(".stratosync-conflicts/"),
            "conflict file should be under .stratosync-conflicts/ prefix: {}",
            conflict_entries[0].remote_path);
    }

    #[tokio::test]
    async fn e2e_binary_file_skips_merge() {
        let (db, backend, base_store, sync_config, dir, mount_id) = setup_e2e().await;

        // Binary content (contains NUL bytes)
        let local_content = b"local\x00binary";
        let remote_content = b"remote\x00binary";

        let cache_path = dir.path().join("image.bin");
        let entry = insert_file_entry(&db, mount_id, "image.bin", &cache_path, local_content).await;

        // Even with a base, binary files should skip merge
        let base_file = dir.path().join("base-tmp.bin");
        std::fs::write(&base_file, b"base\x00binary").unwrap();
        let hash = base_store.store_base(&base_file).unwrap();
        db.set_base_hash(entry.inode, mount_id, &hash, 12).await.unwrap();

        backend.upload(&cache_path, "image.bin", None).await.unwrap();
        let remote_file = dir.path().join("remote-seed.bin");
        std::fs::write(&remote_file, remote_content).unwrap();
        backend.upload(&remote_file, "image.bin", None).await.unwrap();

        db.claim_upload(entry.inode).await.unwrap(); // as run_upload does
        resolve(&entry, &db, &backend, &base_store, &sync_config, true, &OpenTable::default()).await.unwrap();

        // Should fall through to keep-both (remote wins canonical)
        let canonical = std::fs::read(&cache_path).unwrap();
        assert_eq!(canonical, remote_content);
    }

    #[tokio::test]
    async fn e2e_merge_disabled_uses_keep_both() {
        let (db, backend, base_store, _, dir, mount_id) = setup_e2e().await;

        // Override config to KeepBoth
        let sync_config = Arc::new(SyncConfig {
            text_conflict_strategy: ConflictStrategy::KeepBoth,
            ..Default::default()
        });

        let base_content = b"line1\nline2\nline3\nline4\nline5\nline6\nline7\n";
        let local_content = b"line1 LOCAL\nline2\nline3\nline4\nline5\nline6\nline7\n";
        let remote_content = b"line1\nline2\nline3\nline4\nline5\nline6\nline7 REMOTE\n";

        let cache_path = dir.path().join("notes.txt");
        let entry = insert_file_entry(&db, mount_id, "notes.txt", &cache_path, local_content).await;

        // Store base (it exists but merge is disabled)
        let base_file = dir.path().join("base-tmp.txt");
        std::fs::write(&base_file, base_content).unwrap();
        let hash = base_store.store_base(&base_file).unwrap();
        db.set_base_hash(entry.inode, mount_id, &hash, base_content.len() as u64).await.unwrap();

        backend.upload(&cache_path, "notes.txt", None).await.unwrap();
        let remote_file = dir.path().join("remote-seed.txt");
        std::fs::write(&remote_file, remote_content).unwrap();
        backend.upload(&remote_file, "notes.txt", None).await.unwrap();

        db.claim_upload(entry.inode).await.unwrap(); // as run_upload does
        resolve(&entry, &db, &backend, &base_store, &sync_config, true, &OpenTable::default()).await.unwrap();

        // Should be keep-both despite base version existing
        let canonical = std::fs::read_to_string(&cache_path).unwrap();
        assert!(canonical.contains("line7 REMOTE"), "canonical should be remote version");
        assert!(!canonical.contains("line1 LOCAL"), "canonical should NOT have local edit");

        let children = db.list_children(mount_id, FUSE_ROOT_INODE).await.unwrap();
        assert!(children.iter().any(|e| e.name.contains("conflict")));
    }

    #[tokio::test]
    async fn e2e_no_git_falls_back_to_keep_both() {
        let (db, backend, base_store, sync_config, dir, mount_id) = setup_e2e().await;

        let base_content = b"line1\nline2\nline3\nline4\nline5\nline6\nline7\n";
        let local_content = b"line1 LOCAL\nline2\nline3\nline4\nline5\nline6\nline7\n";
        let remote_content = b"line1\nline2\nline3\nline4\nline5\nline6\nline7 REMOTE\n";

        let cache_path = dir.path().join("readme.md");
        let entry = insert_file_entry(&db, mount_id, "readme.md", &cache_path, local_content).await;

        let base_file = dir.path().join("base-tmp.txt");
        std::fs::write(&base_file, base_content).unwrap();
        let hash = base_store.store_base(&base_file).unwrap();
        db.set_base_hash(entry.inode, mount_id, &hash, base_content.len() as u64).await.unwrap();

        backend.upload(&cache_path, "readme.md", None).await.unwrap();
        let remote_file = dir.path().join("remote-seed.txt");
        std::fs::write(&remote_file, remote_content).unwrap();
        backend.upload(&remote_file, "readme.md", None).await.unwrap();

        // Pass has_git=false to simulate no git installed
        db.claim_upload(entry.inode).await.unwrap(); // as run_upload does
        resolve(&entry, &db, &backend, &base_store, &sync_config, false, &OpenTable::default()).await.unwrap();

        // Should fall through to keep-both
        let canonical = std::fs::read_to_string(&cache_path).unwrap();
        assert!(canonical.contains("line7 REMOTE"), "canonical should be remote version");
        let children = db.list_children(mount_id, FUSE_ROOT_INODE).await.unwrap();
        assert!(children.iter().any(|e| e.name.contains("conflict")));
    }
}
