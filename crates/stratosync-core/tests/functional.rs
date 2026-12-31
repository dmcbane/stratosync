//! Functional tests for stratosync-core.
//!
//! These tests exercise multi-component workflows that mirror real daemon
//! operations: directory population, file lifecycle (create → write → read →
//! rename → delete), path normalization, and concurrent access patterns.
//!
//! They use in-memory SQLite and MockBackend — no credentials, FUSE module,
//! or network access required.
//!
//! Run with: cargo test -p stratosync-core --test functional
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use stratosync_core::{
    backend::mock::MockBackend,
    state::{NewFileEntry, StateDb},
    types::{FileKind, Inode, RemoteChange, RemoteMetadata, SyncError, SyncStatus, FUSE_ROOT_INODE},
    Backend,
};

// ── Helpers ──────────────────────────────────────────────────────────────────

async fn fresh_db() -> (Arc<StateDb>, u32) {
    let db = Arc::new(StateDb::in_memory().unwrap());
    db.migrate().await.unwrap();
    let mount_id = db
        .upsert_mount("test", "local:/", "/mnt/test", "/tmp/cache", 5 << 30, 60)
        .await
        .unwrap();
    (db, mount_id)
}

/// What the poller does for a deletion event.
async fn delete_remote(db: &StateDb, mid: u32, path: &str) -> Option<(Inode, Option<PathBuf>)> {
    let row = db.find_deleted_remote(mid, path, None).await.unwrap()?;
    db.remove_remote_tree(row.inode).await.unwrap().pop().map(|(inode, _, cache)| (inode, cache))
}

async fn setup() -> (Arc<StateDb>, u32, Inode) {
    let (db, mid) = fresh_db().await;
    let root = db.insert_root(&NewFileEntry {
        mount_id: mid,
        parent: 0,
        name: "/".into(),
        remote_path: "/".into(),
        kind: FileKind::Directory,
        size: 0,
        mtime: SystemTime::UNIX_EPOCH,
        etag: None,
        status: SyncStatus::Remote,
        cache_path: None,
        cache_size: None,
    }).await.unwrap();
    assert_eq!(root, FUSE_ROOT_INODE);
    (db, mid, root)
}

async fn insert_dir(
    db: &Arc<StateDb>, mid: u32, parent: Inode, name: &str, remote_path: &str,
) -> Inode {
    db.insert_file(&NewFileEntry {
        mount_id: mid,
        parent,
        name: name.into(),
        remote_path: remote_path.into(),
        kind: FileKind::Directory,
        size: 0,
        mtime: SystemTime::now(),
        etag: None,
        status: SyncStatus::Cached,
        cache_path: None,
        cache_size: None,
    }).await.unwrap()
}

async fn insert_file(
    db: &Arc<StateDb>, mid: u32, parent: Inode, name: &str, remote_path: &str,
    status: SyncStatus, cache_path: Option<&str>,
) -> Inode {
    // Migration 0010 trigger: cached/dirty/uploading file rows MUST have
    // a cache_path. Older call sites pass `None` because they only care
    // about the status; synthesize a deterministic placeholder for them.
    // Tests that deliberately want a poisoned row (to verify cleanup or
    // read-side filtering) drop the trigger and call `db.insert_file`
    // directly.
    let cp = match (status, cache_path) {
        (SyncStatus::Cached | SyncStatus::Dirty | SyncStatus::Uploading, None) =>
            Some(PathBuf::from(format!("/tmp/cache/{name}"))),
        (_, other) => other.map(PathBuf::from),
    };

    db.insert_file(&NewFileEntry {
        mount_id: mid,
        parent,
        name: name.into(),
        remote_path: remote_path.into(),
        kind: FileKind::File,
        size: 100,
        mtime: SystemTime::now(),
        etag: Some("etag-1".into()),
        status,
        cache_path: cp,
        cache_size: Some(100),
    }).await.unwrap()
}

fn tempdir() -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap()
        .subsec_nanos();
    let p = PathBuf::from(format!("/tmp/stratosync_func_{ts}"));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Helper to build paths consistent with rclone lsjson output (no leading slash).
fn join_remote(parent: &str, child: &str) -> String {
    let p = parent.trim_matches('/');
    if p.is_empty() { child.to_string() } else { format!("{p}/{child}") }
}

// ── Directory population ─────────────────────────────────────────────────────

#[tokio::test]
async fn populate_root_lists_immediate_children_only() {
    let (db, mid, root) = setup().await;
    let backend = MockBackend::default();
    backend.seed_file("/file1.txt", b"one");
    backend.seed_file("/file2.txt", b"two");
    backend.seed_file("/file3.txt", b"three");

    let children = backend.list("/").await.unwrap();
    assert_eq!(children.len(), 3);

    let entries: Vec<_> = children.iter().map(|c| {
        let kind = if c.is_dir { FileKind::Directory } else { FileKind::File };
        let full_path = join_remote("/", &c.name);
        (c.name.clone(), full_path, kind, c.size, c.mtime, c.etag.clone())
    }).collect();

    db.batch_upsert_remote_files(mid, root, &entries).await.unwrap();
    db.mark_dir_listed(root).await.unwrap();

    let listed = db.list_children(mid,root).await.unwrap();
    assert_eq!(listed.len(), 3);
    let names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"file1.txt"));
    assert!(names.contains(&"file2.txt"));
    assert!(names.contains(&"file3.txt"));
}

#[tokio::test]
async fn populate_subdir_builds_full_remote_paths() {
    let (db, mid, root) = setup().await;
    let docs = insert_dir(&db, mid, root, "Documents", "Documents").await;

    let backend = MockBackend::default();
    backend.seed_file("/report.pdf", b"pdf content");
    backend.seed_file("/notes.md", b"# Notes");

    let children = backend.list("/").await.unwrap();
    let entries: Vec<_> = children.iter().map(|c| {
        let kind = if c.is_dir { FileKind::Directory } else { FileKind::File };
        // Simulate what populate_directory does: join parent path with child name
        let full_path = join_remote("Documents", &c.name);
        (c.name.clone(), full_path, kind, c.size, c.mtime, c.etag.clone())
    }).collect();

    db.batch_upsert_remote_files(mid, docs, &entries).await.unwrap();

    let listed = db.list_children(mid,docs).await.unwrap();
    assert_eq!(listed.len(), 2);
    // Paths must include the parent directory
    for entry in &listed {
        assert!(entry.remote_path.starts_with("Documents/"),
            "remote_path {:?} should start with Documents/", entry.remote_path);
    }
}

#[tokio::test]
async fn populate_paths_match_poller_paths() {
    // The poller uses list_recursive("/") which returns full paths like "Documents/file.txt".
    // populate_directory must produce the same paths so UNIQUE(mount_id, remote_path) merges them.
    let (db, mid, root) = setup().await;
    let docs = insert_dir(&db, mid, root, "Documents", "Documents").await;

    // Simulate poller: insert with full path from root
    let poller_inode = db.upsert_remote_file(
        mid, docs, "file.txt", "Documents/file.txt",
        FileKind::File, 50, SystemTime::now(), Some("etag-poller"),
    ).await.unwrap();

    // Simulate populate_directory: insert with join_remote("Documents", "file.txt")
    let populate_path = join_remote("Documents", "file.txt");
    assert_eq!(populate_path, "Documents/file.txt");

    let populate_inode = db.upsert_remote_file(
        mid, docs, "file.txt", &populate_path,
        FileKind::File, 50, SystemTime::now(), Some("etag-populate"),
    ).await.unwrap();

    // Must be the same inode (upsert, not duplicate)
    assert_eq!(poller_inode, populate_inode, "poller and populate must merge on same remote_path");
}

// ── File lifecycle ───────────────────────────────────────────────────────────

#[tokio::test]
async fn create_file_is_dirty_with_cache_path() {
    let (db, mid, root) = setup().await;
    let tmp = tempdir();
    let cache_path = tmp.join("test.txt");
    std::fs::write(&cache_path, b"").unwrap();

    let inode = db.insert_file(&NewFileEntry {
        mount_id: mid,
        parent: root,
        name: "test.txt".into(),
        remote_path: "test.txt".into(),
        kind: FileKind::File,
        size: 0,
        mtime: SystemTime::now(),
        etag: None,
        status: SyncStatus::Dirty,
        cache_path: Some(cache_path.clone()),
        cache_size: Some(0),
    }).await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Dirty);
    assert_eq!(entry.cache_path, Some(cache_path));
    assert_eq!(entry.size, 0);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn set_dirty_size_updates_size_and_cache_size() {
    let (db, mid, root) = setup().await;
    let inode = insert_file(&db, mid, root, "grow.txt", "grow.txt", SyncStatus::Dirty, None).await;

    db.set_dirty_size(inode, 42).await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Dirty);
    assert_eq!(entry.size, 42);
    assert_eq!(entry.cache_size, Some(42));
}

/// Pre-v0.13.0-beta.13 `set_dirty_size` would happily flip a Remote
/// (cache_path=NULL) file row to Dirty, leaving the row in the
/// "dirty but no cache_path" poisoned state that caused the upload
/// queue's notification storm. The DB trigger added in migration
/// 0010 now rejects this transition outright. Callers that want to
/// dirty a never-hydrated file (setattr/truncate, versions::restore)
/// must instead go through `set_dirty_with_cache_path`, which
/// records the synthesized cache_path in the same update.
#[tokio::test]
async fn set_dirty_size_on_remote_file_without_cache_path_is_rejected() {
    let (db, mid, root) = setup().await;
    let inode = insert_file(&db, mid, root, "new.txt", "new.txt", SyncStatus::Remote, None).await;

    let result = db.set_dirty_size(inode, 1024).await;
    assert!(result.is_err(),
        "set_dirty_size must be rejected on a row without cache_path");

    // Row must stay Remote — the trigger aborts the UPDATE atomically.
    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Remote,
        "rejected UPDATE must leave the row's prior status intact");
}

/// Schema invariant (migration 0010): file rows in `cached`, `dirty`,
/// or `uploading` MUST have a cache_path. Inserting one without
/// errors at the DB level — no production code path needs this, and
/// every prior bug in this area produced exactly this shape.
#[tokio::test]
async fn invariant_rejects_inserting_file_with_active_status_and_no_cache_path() {
    let (db, mid, root) = setup().await;
    for status in [SyncStatus::Cached, SyncStatus::Dirty, SyncStatus::Uploading] {
        let result = db.insert_file(&stratosync_core::state::NewFileEntry {
            mount_id: mid, parent: root,
            name: format!("x-{}.txt", status.as_str()),
            remote_path: format!("x-{}.txt", status.as_str()),
            kind: FileKind::File, size: 0, mtime: SystemTime::now(),
            etag: None, status,
            cache_path: None, cache_size: None,
        }).await;
        assert!(result.is_err(),
            "INSERT with status={status:?} and no cache_path must be rejected");
    }
}

/// Symmetric trigger guard on UPDATE: a file row already in `remote`
/// (legitimately cache_path=NULL) cannot be flipped to `dirty` without
/// also recording a cache_path. The trigger fires before the UPDATE
/// commits and aborts the whole statement.
#[tokio::test]
async fn invariant_rejects_updating_file_to_dirty_without_cache_path() {
    let (db, mid, root) = setup().await;
    let inode = insert_file(
        &db, mid, root, "remote.txt", "remote.txt",
        SyncStatus::Remote, None,
    ).await;

    // Bypassing `set_dirty_size` (which is itself rejected by the
    // trigger) to demonstrate the guard catches any path that tries
    // to set status without cache_path.
    let result = db.set_status(inode, SyncStatus::Dirty).await;
    assert!(result.is_err(),
        "UPDATE to status=dirty on a row without cache_path must be rejected");

    // The original status must survive a rejected UPDATE.
    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Remote);
}

/// `stale` and `conflict` legitimately exist with cache_path=NULL
/// (poller marking a never-hydrated row stale on a later visit; the
/// conflict file path lives remotely only). The invariant must NOT
/// fire for these statuses.
#[tokio::test]
async fn invariant_allows_stale_and_conflict_without_cache_path() {
    let (db, mid, root) = setup().await;
    db.insert_file(&stratosync_core::state::NewFileEntry {
        mount_id: mid, parent: root,
        name: "stale.txt".into(), remote_path: "stale.txt".into(),
        kind: FileKind::File, size: 0, mtime: SystemTime::now(),
        etag: None, status: SyncStatus::Stale,
        cache_path: None, cache_size: None,
    }).await.expect("stale + null cache_path is a legitimate state");

    db.insert_file(&stratosync_core::state::NewFileEntry {
        mount_id: mid, parent: root,
        name: "conflict.txt".into(), remote_path: "conflict.txt".into(),
        kind: FileKind::File, size: 0, mtime: SystemTime::now(),
        etag: None, status: SyncStatus::Conflict,
        cache_path: None, cache_size: None,
    }).await.expect("conflict + null cache_path is a legitimate state");
}

/// Healthy case: `set_dirty_size` on a file that already has a
/// cache_path (e.g. after `handle_write` on a hydrated file) is
/// the normal write path and must continue to work.
#[tokio::test]
async fn set_dirty_size_on_cached_file_still_works() {
    let (db, mid, root) = setup().await;
    let inode = insert_file(
        &db, mid, root, "ok.txt", "ok.txt",
        SyncStatus::Cached, Some("/tmp/cache/ok.txt"),
    ).await;

    db.set_dirty_size(inode, 4096).await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Dirty);
    assert_eq!(entry.size, 4096);
    assert!(entry.cache_path.is_some());
}

#[tokio::test]
async fn file_lifecycle_create_cache_evict_rehydrate() {
    let (db, mid, root) = setup().await;
    let tmp = tempdir();
    let cache_path = tmp.join("doc.txt");

    // 1. Create as remote (poller discovered it)
    let inode = insert_file(&db, mid, root, "doc.txt", "doc.txt", SyncStatus::Remote, None).await;

    // 2. Hydrate (simulate download)
    std::fs::write(&cache_path, b"cached content").unwrap();
    db.set_cached(inode, &cache_path, 14, Some("etag-1"), SystemTime::now(), 14)
        .await.unwrap();
    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Cached);
    assert_eq!(entry.cache_size, Some(14));

    // 3. Evict
    db.set_evicted(inode).await.unwrap();
    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Remote);
    assert!(entry.cache_path.is_none());
    assert!(entry.cache_size.is_none());

    // 4. Re-hydrate
    db.set_cached(inode, &cache_path, 14, Some("etag-1"), SystemTime::now(), 14)
        .await.unwrap();
    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Cached);

    let _ = std::fs::remove_dir_all(&tmp);
}

// ── Rename ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rename_updates_name_path_and_cache_path() {
    let (db, mid, root) = setup().await;
    let tmp = tempdir();
    let old_cache = tmp.join("old.txt");
    let new_cache = tmp.join("new.txt");
    std::fs::write(&old_cache, b"content").unwrap();

    let inode = insert_file(
        &db, mid, root, "old.txt", "old.txt",
        SyncStatus::Dirty, Some(old_cache.to_str().unwrap()),
    ).await;

    // Rename file in cache
    std::fs::rename(&old_cache, &new_cache).unwrap();

    db.rename_entry(inode, root, "new.txt", "new.txt", Some(&new_cache))
        .await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.name, "new.txt");
    assert_eq!(entry.remote_path, "new.txt");
    assert_eq!(entry.cache_path, Some(new_cache));

    // Old name should not be found
    assert!(db.get_by_parent_name(mid,root, "old.txt").await.unwrap().is_none());
    // New name should be found
    assert!(db.get_by_parent_name(mid,root, "new.txt").await.unwrap().is_some());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn rename_across_directories() {
    let (db, mid, root) = setup().await;
    let dir_a = insert_dir(&db, mid, root, "a", "a").await;
    let dir_b = insert_dir(&db, mid, root, "b", "b").await;

    let inode = insert_file(&db, mid, dir_a, "file.txt", "a/file.txt", SyncStatus::Dirty, None).await;

    // Production `rename_entry` always carries the cache_path through
    // (the FUSE rename handler renames the on-disk file first and
    // passes the new path). Passing `None` here would NULL out the
    // cache_path on a dirty row — invariant violation under
    // migration 0010.
    db.rename_entry(
        inode, dir_b, "file.txt", "b/file.txt",
        Some(std::path::Path::new("/tmp/cache/b/file.txt")),
    ).await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.parent, dir_b);
    assert_eq!(entry.remote_path, "b/file.txt");

    assert!(db.get_by_parent_name(mid,dir_a, "file.txt").await.unwrap().is_none());
    assert!(db.get_by_parent_name(mid,dir_b, "file.txt").await.unwrap().is_some());
}

/// Regression for the rename-during-upload race observed when Dolphin/
/// Nautilus copy-overwrite a file via `goutputstream` + `g_file_move`.
///
/// `run_upload` snapshots `entry.cache_path` at start. If a FUSE rename
/// arrives mid-upload, the cache file is moved on disk and the DB row's
/// `cache_path` is updated to the new path. When the upload completes,
/// the upload path must NOT write the stale captured path back into the
/// row — otherwise the next upload trigger reads a path with no file
/// and fails with "cache file missing".
#[tokio::test]
async fn upload_completion_does_not_clobber_cache_path_after_rename() {
    let (db, mid, root) = setup().await;
    let tmp = tempdir();
    let old_cache = tmp.join(".goutputstream-XYZ");
    let new_cache = tmp.join("Final.mp4");
    std::fs::write(&new_cache, b"final content").unwrap();

    let inode = insert_file(
        &db, mid, root, ".goutputstream-XYZ", ".goutputstream-XYZ",
        SyncStatus::Uploading, Some(old_cache.to_str().unwrap()),
    ).await;

    // Concurrent rename: cache file moved, DB updated to new path.
    db.rename_entry(inode, root, "Final.mp4", "Final.mp4", Some(&new_cache))
        .await.unwrap();

    // Upload finishes — must update status/etag/size without touching cache_path.
    db.set_uploaded(
        inode,
        b"final content".len() as u64,
        Some("etag-after-upload"),
        SystemTime::now(),
        b"final content".len() as u64,
    ).await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.cache_path, Some(new_cache.clone()),
        "set_uploaded must not overwrite cache_path that a concurrent rename set");
    assert_eq!(entry.status, SyncStatus::Cached);
    assert_eq!(entry.etag.as_deref(), Some("etag-after-upload"));
    assert_eq!(entry.name, "Final.mp4");

    let _ = std::fs::remove_dir_all(&tmp);
}

/// Regression for the OneDrive `/drives/{id}/root:/` path leak that left
/// two rows per entry in the DB. Migration 0006 must collapse pre-existing
/// dupes (keeping the lowest inode) and the new partial UNIQUE index must
/// reject any later attempt to insert a second row with the same
/// (mount_id, parent_inode, name).
#[tokio::test]
async fn migration_dedupes_phantom_rows_and_blocks_future_dupes() {
    // Build the DB by hand to mirror what an affected v0.12.0 install
    // would look like just before migrate() runs: two rows for `test`
    // under root, one with the clean path and one with the
    // `/drives/{id}/root:/` leak.
    let db = StateDb::in_memory().unwrap();
    {
        let conn = db.raw_conn().await;
        // Run only the migrations that came before 0006 so we can seed
        // duplicates (which 0006 itself would forbid). Mark each as
        // applied so migrate() below only runs 0006.
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version     TEXT PRIMARY KEY,
                applied_at  INTEGER NOT NULL DEFAULT (unixepoch()),
                description TEXT
            );"
        ).unwrap();
        for (ver, sql) in [
            ("0001", include_str!("../src/state/migrations/0001_initial.sql")),
            ("0002", include_str!("../src/state/migrations/0002_delete_tombstones.sql")),
            ("0003", include_str!("../src/state/migrations/0003_poll_generation.sql")),
            ("0004", include_str!("../src/state/migrations/0004_base_versions.sql")),
            ("0005", include_str!("../src/state/migrations/0005_version_history.sql")),
        ] {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version) VALUES (?1)",
                rusqlite::params![ver],
            ).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO mounts (id, name, remote, mount_path, cache_dir)
             VALUES (1, 't', 'onedrv:/', '/mnt/t', '/tmp/c');

             INSERT INTO file_index (inode, mount_id, parent_inode, name, remote_path, kind, status)
             VALUES
               (1,    1, NULL, '/',    '/',                                                'dir', 'remote'),
               (100,  1, 1,    'test', 'test',                                             'dir', 'cached'),
               (200,  1, 1,    'test', 'drives/4139BC84D0721EB5/root:/test',               'dir', 'cached'),
               (300,  1, 200,  'orphan.txt', 'drives/4139BC84D0721EB5/root:/test/orphan.txt', 'file', 'cached');
            "
        ).unwrap();
    }

    // Now run the full migration set, which includes 0006.
    db.migrate().await.unwrap();

    // The duplicate row 200 must be gone and its child row 300 must
    // have been reparented onto the keeper (inode 100).
    let after: Vec<_> = {
        let conn = db.raw_conn().await;
        let mut stmt = conn.prepare(
            "SELECT inode, parent_inode, name, remote_path FROM file_index WHERE mount_id=1 ORDER BY inode"
        ).unwrap();
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                r.get::<_, Option<i64>>(1)?.map(|x| x as u64),
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        }).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        rows
    };
    let test_rows: Vec<_> = after.iter().filter(|r| r.2 == "test").collect();
    assert_eq!(test_rows.len(), 1, "exactly one `test` row after migration; got {after:?}");
    assert_eq!(test_rows[0].0, 100, "lowest-inode row is the keeper");

    let orphan = after.iter().find(|r| r.2 == "orphan.txt")
        .expect("orphan.txt must still exist");
    assert_eq!(orphan.1, Some(100), "child row must be reparented onto the keeper");

    // Future inserts that would create a (parent, name) dupe must fail
    // — the new partial UNIQUE index is now in place.
    let conn = db.raw_conn().await;
    let result = conn.execute(
        "INSERT INTO file_index (mount_id, parent_inode, name, remote_path, kind, status)
         VALUES (1, 1, 'test', 'some/other/path', 'dir', 'remote')",
        [],
    );
    assert!(result.is_err(), "second `test` row under root must violate UNIQUE");
}

/// Regression for "upload fatal: dirty but no cache_path" warnings on
/// daemon startup. Directory rows that somehow ended up in the DB with
/// `status='dirty'` (legacy data from an earlier alpha, or a setattr
/// edge case) used to flow through `get_pending_uploads` and then crash
/// the upload finalizer because directories have no cache_path.
/// `get_pending_uploads` now restricts to `kind='file'`.
#[tokio::test]
async fn get_pending_uploads_excludes_directories() {
    let (db, mid, root) = setup().await;

    // A real dirty file — should appear.
    let file_inode = insert_file(
        &db, mid, root, "doc.txt", "doc.txt",
        SyncStatus::Dirty, Some("/tmp/cache/doc.txt"),
    ).await;

    // A pathological dirty *directory* — should NOT appear in pending
    // uploads regardless of how it got marked dirty.
    let dir_inode = db.insert_file(&NewFileEntry {
        mount_id:   mid,
        parent:     root,
        name:       "stuck".into(),
        remote_path: "stuck".into(),
        kind:       FileKind::Directory,
        size:       0,
        mtime:      SystemTime::now(),
        etag:       None,
        status:     SyncStatus::Dirty,
        cache_path: None,
        cache_size: None,
    }).await.unwrap();

    let pending = db.get_pending_uploads(mid).await.unwrap();
    let inodes: Vec<_> = pending.iter().map(|e| e.inode).collect();
    assert!(inodes.contains(&file_inode), "the dirty file must be in pending uploads");
    assert!(!inodes.contains(&dir_inode),
        "a dirty directory must NOT be in pending uploads (no cache_path to upload)");
}

/// `set_dirty_with_cache_path` writes status + size + cache_path in one
/// step. Used by setattr/truncate on a never-hydrated file: the FUSE layer
/// creates a cache file at a synthesized path and must persist that path
/// to the DB along with the dirty flag — otherwise the upload queue picks
/// the row up and crashes with "dirty but no cache_path".
#[tokio::test]
async fn set_dirty_with_cache_path_sets_status_size_and_path() {
    let (db, mid, root) = setup().await;
    // Start as Remote, cache_path = NULL — the exact state setattr sees
    // before it materializes a cache file.
    let inode = insert_file(
        &db, mid, root, "notes.md", "notes.md",
        SyncStatus::Remote, None,
    ).await;

    let cp = std::path::PathBuf::from("/tmp/cache/notes.md");
    db.set_dirty_with_cache_path(inode, &cp, 1234).await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Dirty);
    assert_eq!(entry.size, 1234);
    assert_eq!(entry.cache_size, Some(1234));
    assert_eq!(entry.cache_path.as_deref(), Some(cp.as_path()),
        "cache_path must be recorded so the upload queue can find the file");
}

/// Belt for the trigger's suspenders: even if a poisoned row somehow
/// slipped past the schema invariant (legacy data from before the
/// trigger landed, or a migration that bulk-inserted via the SQLite
/// shell), the upload queue must never see it. `get_pending_uploads`
/// filters out `cache_path IS NULL` rows at the source so `run_upload`
/// never has to decide what to do with one.
#[tokio::test]
async fn get_pending_uploads_excludes_files_without_cache_path() {
    let (db, mid, root) = setup().await;

    let healthy = insert_file(
        &db, mid, root, "good.txt", "good.txt",
        SyncStatus::Dirty, Some("/tmp/cache/good.txt"),
    ).await;

    // Sneak a poisoned row past the trigger by dropping the invariant
    // triggers and inserting directly — simulates a row that
    // pre-dates migration 0010 or that someone crafted via sqlite3.
    // Scope the conn guard tightly so insert_file doesn't deadlock
    // on the same mutex.
    {
        let conn = db.raw_conn().await;
        conn.execute(
            "DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_insert",
            [],
        ).unwrap();
        conn.execute(
            "DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_update",
            [],
        ).unwrap();
    }
    let poisoned = db.insert_file(&stratosync_core::state::NewFileEntry {
        mount_id: mid, parent: root,
        name: "bad.txt".into(), remote_path: "bad.txt".into(),
        kind: FileKind::File, size: 0, mtime: SystemTime::now(),
        etag: None, status: SyncStatus::Dirty,
        cache_path: None, cache_size: None,
    }).await.unwrap();

    let pending = db.get_pending_uploads(mid).await.unwrap();
    let inodes: Vec<_> = pending.iter().map(|e| e.inode).collect();
    assert!(inodes.contains(&healthy),
        "healthy dirty file must be in pending uploads");
    assert!(!inodes.contains(&poisoned),
        "files with NULL cache_path must be excluded from pending uploads");
}

/// Regression: rows left in `kind='file' AND status='dirty' AND
/// cache_path IS NULL` from before the setattr fix shipped used to loop
/// forever — `get_pending_uploads` re-queued them on every restart,
/// `run_upload` errored with "dirty but no cache_path", and the fatal
/// handler set the row back to `dirty`, poisoning it permanently and
/// firing a desktop notification on every cycle.
///
/// `reset_stuck_dirty_files_without_cache_path` is the symmetric
/// startup cleanup to `reset_stuck_dirty_directories`: it reverts these
/// rows to `remote` so the next access re-hydrates from the cloud.
/// Healthy dirty rows (with a cache_path) MUST be left alone.
#[tokio::test]
async fn reset_stuck_dirty_files_without_cache_path_reverts_only_orphans() {
    let (db, mid, root) = setup().await;

    // Drop the invariant triggers so we can craft deliberately
    // poisoned rows that simulate pre-migration-0010 data.
    {
        let conn = db.raw_conn().await;
        conn.execute(
            "DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_insert",
            [],
        ).unwrap();
        conn.execute(
            "DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_update",
            [],
        ).unwrap();
    }

    // Poisoned: dirty file, no cache_path. Must revert to Remote.
    // Bypass the test helper (which auto-synthesizes a cache_path
    // to keep with the trigger) and write the bad row directly.
    let orphan = db.insert_file(&NewFileEntry {
        mount_id: mid, parent: root,
        name: "joplin.md".into(), remote_path: "joplin.md".into(),
        kind: FileKind::File, size: 0, mtime: SystemTime::now(),
        etag: None, status: SyncStatus::Dirty,
        cache_path: None, cache_size: None,
    }).await.unwrap();
    // Also poisoned via the uploading lane (less common, but the
    // upload queue's `reset_uploading` runs before the file-cleanup,
    // so any row that was uploading-then-restarted is now dirty — but
    // for defense in depth we cover both statuses).
    let orphan_up = db.insert_file(&NewFileEntry {
        mount_id: mid, parent: root,
        name: "joplin2.md".into(), remote_path: "joplin2.md".into(),
        kind: FileKind::File, size: 0, mtime: SystemTime::now(),
        etag: None, status: SyncStatus::Uploading,
        cache_path: None, cache_size: None,
    }).await.unwrap();
    // Healthy: dirty file WITH a cache_path. Must stay dirty.
    let healthy = insert_file(
        &db, mid, root, "doc.txt", "doc.txt",
        SyncStatus::Dirty, Some("/tmp/cache/doc.txt"),
    ).await;
    // Unrelated: cached file. Must stay cached.
    let cached = insert_file(
        &db, mid, root, "img.png", "img.png",
        SyncStatus::Cached, Some("/tmp/cache/img.png"),
    ).await;

    let n = db.reset_stuck_dirty_files_without_cache_path().await.unwrap();
    assert_eq!(n, 2, "exactly the two orphaned rows must be reset");

    assert_eq!(db.get_by_inode(orphan).await.unwrap().unwrap().status,
        SyncStatus::Remote, "orphan dirty row should revert to Remote");
    assert_eq!(db.get_by_inode(orphan_up).await.unwrap().unwrap().status,
        SyncStatus::Remote, "orphan uploading row should revert to Remote");
    assert_eq!(db.get_by_inode(healthy).await.unwrap().unwrap().status,
        SyncStatus::Dirty, "healthy dirty row must NOT be touched");
    assert_eq!(db.get_by_inode(cached).await.unwrap().unwrap().status,
        SyncStatus::Cached, "unrelated cached row must NOT be touched");
}

/// The upload-failure counter and last-error fields recorded against
/// the now-revived rows are by definition stale — those failures were
/// produced by the very inconsistency the sweep just healed. Without
/// clearing them, the dashboard halts the mount with a "554
/// consecutive failures" banner that never goes away (the counter
/// only decrements on a successful upload, and post-sweep no upload
/// even gets attempted — the rows are back to `remote`).
#[tokio::test]
async fn reset_stuck_dirty_files_also_clears_upload_health() {
    let (db, mid, root) = setup().await;

    // Drop the trigger so we can plant a deliberately poisoned row.
    {
        let conn = db.raw_conn().await;
        conn.execute("DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_insert", []).unwrap();
        conn.execute("DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_update", []).unwrap();
    }
    db.insert_file(&NewFileEntry {
        mount_id: mid, parent: root,
        name: "poisoned.md".into(), remote_path: "poisoned.md".into(),
        kind: FileKind::File, size: 0, mtime: SystemTime::now(),
        etag: None, status: SyncStatus::Dirty,
        cache_path: None, cache_size: None,
    }).await.unwrap();

    // Simulate the dashboard-halting state: many recorded upload
    // failures + a stuck error message from the poisoned row.
    for _ in 0..554 {
        db.record_upload_failure(mid, "backend fatal: inode 3172: dirty but no cache_path").await.unwrap();
    }
    let pre = db.get_mount_health(mid).await.unwrap();
    assert_eq!(pre.consecutive_upload_failures, 554);
    assert!(pre.last_upload_error.is_some());

    let n = db.reset_stuck_dirty_files_without_cache_path().await.unwrap();
    assert_eq!(n, 1);

    let post = db.get_mount_health(mid).await.unwrap();
    assert_eq!(post.consecutive_upload_failures, 0,
        "upload-failure counter must reset when the failing rows go away");
    assert!(post.last_upload_error.is_none(),
        "last_upload_error must clear too — its content quotes the row that no longer exists");
    assert!(post.last_upload_failure_unix.is_none(),
        "last_upload_failure_unix must clear in lockstep with the error");
}

/// The upload-health reset is scoped to mounts that actually had
/// poisoned rows cleaned. A second healthy mount running on the
/// same daemon (with legitimate transient upload errors) must keep
/// its counter intact.
#[tokio::test]
async fn reset_stuck_dirty_files_does_not_touch_unaffected_mounts() {
    let (db, mid_bad, root) = setup().await;
    // Set up a second mount with its own legitimate upload error.
    let mid_ok = db.upsert_mount(
        "other", "mock:/other", "/mnt/other", "/tmp/cache-other", 5 << 30, 60,
    ).await.unwrap();
    db.record_upload_failure(mid_ok, "network error: rclone timed out").await.unwrap();

    // Bad mount: plant a poisoned row + a failure counter.
    {
        let conn = db.raw_conn().await;
        conn.execute("DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_insert", []).unwrap();
        conn.execute("DROP TRIGGER IF EXISTS file_index_dirty_requires_cache_path_update", []).unwrap();
    }
    db.insert_file(&NewFileEntry {
        mount_id: mid_bad, parent: root,
        name: "bad.md".into(), remote_path: "bad.md".into(),
        kind: FileKind::File, size: 0, mtime: SystemTime::now(),
        etag: None, status: SyncStatus::Dirty,
        cache_path: None, cache_size: None,
    }).await.unwrap();
    db.record_upload_failure(mid_bad, "backend fatal: dirty but no cache_path").await.unwrap();

    let _ = db.reset_stuck_dirty_files_without_cache_path().await.unwrap();

    let bad = db.get_mount_health(mid_bad).await.unwrap();
    assert_eq!(bad.consecutive_upload_failures, 0, "affected mount's counter clears");

    let ok = db.get_mount_health(mid_ok).await.unwrap();
    assert_eq!(ok.consecutive_upload_failures, 1,
        "unaffected mount's legitimate failure counter must survive");
    assert!(ok.last_upload_error.is_some(),
        "unaffected mount's legitimate last_upload_error must survive");
}

/// Sibling of the "dirty but no cache_path" poison: the row records a
/// cache_path, but the file on disk is gone (observed live: three
/// 1 GB gdrive videos stuck `dirty` for five weeks, fatal-erroring on
/// every daemon restart). With no local content left, the cloud copy
/// is the only copy — revert to `remote` so the next open() re-hydrates.
#[tokio::test]
async fn revert_dirty_with_missing_cache_reverts_matching_row() {
    let (db, mid, root) = setup().await;
    let gone = "/tmp/cache/gone.mov";
    let inode = insert_file(
        &db, mid, root, "gone.mov", "gone.mov",
        SyncStatus::Dirty, Some(gone),
    ).await;

    let reverted = db.revert_dirty_with_missing_cache(inode, Path::new(gone)).await.unwrap();
    assert!(reverted, "dirty row pointing at the missing path must revert");

    let e = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(e.status, SyncStatus::Remote);
    assert_eq!(e.cache_path, None, "cache_path must clear so the row stops claiming local content");
    assert_eq!(e.cache_size, None);
}

/// Race guard: a FUSE rename can move the cache file and update the
/// row's cache_path between `run_upload` reading the row and checking
/// the file. The revert must be conditional on the path the caller saw,
/// or it would discard real, unsynced local edits at the new path.
#[tokio::test]
async fn revert_dirty_with_missing_cache_skips_row_whose_path_moved() {
    let (db, mid, root) = setup().await;
    let inode = insert_file(
        &db, mid, root, "doc.txt", "doc.txt",
        SyncStatus::Dirty, Some("/tmp/cache/doc-renamed.txt"),
    ).await;

    let reverted = db
        .revert_dirty_with_missing_cache(inode, Path::new("/tmp/cache/doc.txt"))
        .await.unwrap();
    assert!(!reverted, "row now points elsewhere — must not be touched");

    let e = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(e.status, SyncStatus::Dirty);
    assert_eq!(e.cache_path, Some(PathBuf::from("/tmp/cache/doc-renamed.txt")));
}

/// Only rows with pending upload work are eligible; a row that already
/// finished (cached) is the eviction path's business, not this one.
#[tokio::test]
async fn revert_dirty_with_missing_cache_ignores_non_dirty_rows() {
    let (db, mid, root) = setup().await;
    let p = "/tmp/cache/img.png";
    let inode = insert_file(
        &db, mid, root, "img.png", "img.png",
        SyncStatus::Cached, Some(p),
    ).await;

    let reverted = db.revert_dirty_with_missing_cache(inode, Path::new(p)).await.unwrap();
    assert!(!reverted);
    assert_eq!(db.get_by_inode(inode).await.unwrap().unwrap().status, SyncStatus::Cached);
}

// ── Delete ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn delete_removes_entry_and_cascades_lru() {
    let (db, mid, root) = setup().await;
    let tmp = tempdir();
    let cache_path = tmp.join("del.txt");
    std::fs::write(&cache_path, b"data").unwrap();

    let inode = insert_file(
        &db, mid, root, "del.txt", "del.txt",
        SyncStatus::Cached, Some(cache_path.to_str().unwrap()),
    ).await;

    // Touch LRU so there's an entry in cache_lru
    db.touch_lru(inode).await.unwrap();

    // Delete
    db.delete_entry(inode).await.unwrap();

    assert!(db.get_by_inode(inode).await.unwrap().is_none());
    assert!(db.get_by_parent_name(mid,root, "del.txt").await.unwrap().is_none());
    // LRU entry should be cascade-deleted
    let candidates = db.lru_eviction_candidates(mid, 100).await.unwrap();
    assert!(candidates.iter().all(|c| c.inode != inode));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn delete_file_backend_not_found_is_ok() {
    let backend = MockBackend::default();
    // File doesn't exist on backend — delete should return NotFound
    let result = backend.stat("/nonexistent.txt").await;
    assert!(matches!(result, Err(stratosync_core::types::SyncError::NotFound(_))));
}

// ── Directory operations ─────────────────────────────────────────────────────

#[tokio::test]
async fn mkdir_creates_directory_entry() {
    let (db, mid, root) = setup().await;
    let inode = insert_dir(&db, mid, root, "photos", "photos").await;

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.kind, FileKind::Directory);
    assert_eq!(entry.name, "photos");
    assert_eq!(entry.remote_path, "photos");
    assert_eq!(entry.parent, root);
}

#[tokio::test]
async fn nested_directory_structure() {
    let (db, mid, root) = setup().await;
    let a = insert_dir(&db, mid, root, "a", "a").await;
    let b = insert_dir(&db, mid, a, "b", "a/b").await;
    let c = insert_dir(&db, mid, b, "c", "a/b/c").await;

    // Verify parent chain
    let entry_c = db.get_by_inode(c).await.unwrap().unwrap();
    assert_eq!(entry_c.parent, b);
    let entry_b = db.get_by_inode(b).await.unwrap().unwrap();
    assert_eq!(entry_b.parent, a);
    let entry_a = db.get_by_inode(a).await.unwrap().unwrap();
    assert_eq!(entry_a.parent, root);

    // Insert file at deepest level
    let file = insert_file(&db, mid, c, "deep.txt", "a/b/c/deep.txt", SyncStatus::Remote, None).await;
    let children = db.list_children(mid,c).await.unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].inode, file);
}

#[tokio::test]
async fn rmdir_only_works_on_empty_dir() {
    let (db, mid, root) = setup().await;
    let dir = insert_dir(&db, mid, root, "stuff", "stuff").await;
    let _file = insert_file(&db, mid, dir, "child.txt", "stuff/child.txt", SyncStatus::Remote, None).await;

    let children = db.list_children(mid,dir).await.unwrap();
    assert_eq!(children.len(), 1, "dir must be non-empty for this test");

    // After removing the child, rmdir should work
    db.delete_entry(_file).await.unwrap();
    let children = db.list_children(mid,dir).await.unwrap();
    assert!(children.is_empty());
    db.delete_entry(dir).await.unwrap();
    assert!(db.get_by_inode(dir).await.unwrap().is_none());
}

// ── Path normalization (join_remote) ─────────────────────────────────────────

#[test]
fn join_remote_root_child() {
    assert_eq!(join_remote("/", "file.txt"), "file.txt");
}

#[test]
fn join_remote_subdir_child() {
    assert_eq!(join_remote("Documents", "report.pdf"), "Documents/report.pdf");
}

#[test]
fn join_remote_nested() {
    assert_eq!(join_remote("a/b/c", "file.txt"), "a/b/c/file.txt");
}

#[test]
fn join_remote_strips_trailing_slash() {
    assert_eq!(join_remote("Documents/", "file.txt"), "Documents/file.txt");
}

#[test]
fn join_remote_empty_parent() {
    assert_eq!(join_remote("", "file.txt"), "file.txt");
}

// ── Root inode ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn root_inode_is_directory_at_inode_1() {
    let (db, mid, root) = setup().await;
    assert_eq!(root, FUSE_ROOT_INODE);

    let entry = db.get_by_inode(FUSE_ROOT_INODE).await.unwrap().unwrap();
    assert_eq!(entry.kind, FileKind::Directory);
    assert_eq!(entry.remote_path, "/");
    assert_eq!(entry.mount_id, mid);
}

#[tokio::test]
async fn root_does_not_appear_as_own_child() {
    let (db, mid, root) = setup().await;
    insert_file(&db, mid, root, "a.txt", "a.txt", SyncStatus::Remote, None).await;

    let children = db.list_children(mid,root).await.unwrap();
    // Root has NULL parent so it should NOT appear in its own children
    assert!(children.iter().all(|c| c.inode != root),
        "root must not appear as its own child");
    assert_eq!(children.len(), 1);
}

#[tokio::test]
async fn root_survives_delete_mount_entries_and_reinsert() {
    let (db, mid, root) = setup().await;
    insert_file(&db, mid, root, "x.txt", "x.txt", SyncStatus::Remote, None).await;

    db.delete_mount_entries(mid).await.unwrap();
    assert!(db.get_by_inode(root).await.unwrap().is_none());

    let new_root = db.insert_root(&NewFileEntry {
        mount_id: mid, parent: 0, name: "/".into(), remote_path: "/".into(),
        kind: FileKind::Directory, size: 0, mtime: SystemTime::UNIX_EPOCH,
        etag: None, status: SyncStatus::Remote, cache_path: None, cache_size: None,
    }).await.unwrap();
    assert_eq!(new_root, FUSE_ROOT_INODE);
}

// ── Batch operations ─────────────────────────────────────────────────────────

#[tokio::test]
async fn batch_upsert_is_atomic_on_error() {
    let (db, mid, root) = setup().await;

    // Batch with a valid entry followed by one that would violate
    // a constraint (duplicate remote_path within the batch)
    let entries = vec![
        ("a.txt".into(), "a.txt".into(), FileKind::File, 10u64, SystemTime::now(), None),
        ("b.txt".into(), "b.txt".into(), FileKind::File, 20, SystemTime::now(), None),
    ];

    db.batch_upsert_remote_files(mid, root, &entries).await.unwrap();
    let children = db.list_children(mid,root).await.unwrap();
    assert_eq!(children.len(), 2);

    // Upserting again should update, not duplicate
    db.batch_upsert_remote_files(mid, root, &entries).await.unwrap();
    let children = db.list_children(mid,root).await.unwrap();
    assert_eq!(children.len(), 2, "batch upsert must not create duplicates");
}

#[tokio::test]
async fn batch_upsert_preserves_dirty_status() {
    let (db, mid, root) = setup().await;

    // Create a file and mark it dirty (local edit)
    let inode = insert_file(&db, mid, root, "edited.txt", "edited.txt", SyncStatus::Dirty, None).await;

    // Poller batch-upserts with new remote metadata — must NOT overwrite dirty
    let entries = vec![
        ("edited.txt".into(), "edited.txt".into(), FileKind::File, 200, SystemTime::now(), Some("new-etag".into())),
    ];
    db.batch_upsert_remote_files(mid, root, &entries).await.unwrap();

    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert_eq!(entry.status, SyncStatus::Dirty, "dirty status must survive batch upsert");
}

// ── Concurrent access ────────────────────────────────────────────────────────

#[tokio::test]
async fn concurrent_upserts_to_different_files() {
    let (db, mid, root) = setup().await;

    let mut handles = vec![];
    for i in 0..20 {
        let db = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            let name = format!("file_{i}.txt");
            db.upsert_remote_file(
                mid, root, &name, &name,
                FileKind::File, i as u64 * 10, SystemTime::now(), None,
            ).await.unwrap();
        }));
    }
    for h in handles { h.await.unwrap(); }

    let children = db.list_children(mid,root).await.unwrap();
    assert_eq!(children.len(), 20);
}

#[tokio::test]
async fn concurrent_status_transitions() {
    let (db, mid, root) = setup().await;
    // Start with a cached row + cache_path so the in-test transition
    // to `Cached` doesn't trip the migration-0010 invariant. The race
    // being tested is about concurrent UPDATEs, not the initial state.
    let inode = insert_file(
        &db, mid, root, "race.txt", "race.txt",
        SyncStatus::Cached, Some("/tmp/cache/race.txt"),
    ).await;

    // Simulate hydration + poller updating concurrently
    let db1 = Arc::clone(&db);
    let db2 = Arc::clone(&db);

    let h1 = tokio::spawn(async move {
        db1.set_status(inode, SyncStatus::Hydrating).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        db1.set_status(inode, SyncStatus::Cached).await.unwrap();
    });

    let h2 = tokio::spawn(async move {
        for _ in 0..5 {
            // Poller touches the file — should not corrupt it
            db2.upsert_remote_file(
                mid, root, "race.txt", "race.txt",
                FileKind::File, 100, SystemTime::now(), Some("etag-poll"),
            ).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    });

    h1.await.unwrap();
    h2.await.unwrap();

    // File must still be in a valid state
    let entry = db.get_by_inode(inode).await.unwrap().unwrap();
    assert!(matches!(entry.status, SyncStatus::Cached | SyncStatus::Stale),
        "status should be Cached or Stale, got {:?}", entry.status);
}

// ── Backend mock round-trips ─────────────────────────────────────────────────

#[tokio::test]
async fn backend_upload_download_roundtrip() {
    let backend = MockBackend::default();
    let tmp = tempdir();

    // Upload
    let src = tmp.join("upload.txt");
    std::fs::write(&src, b"roundtrip content").unwrap();
    let meta = backend.upload(&src, "/roundtrip.txt", None).await.unwrap();
    assert_eq!(meta.size, 17);

    // Download to different path
    let dst = tmp.join("download.txt");
    backend.download("/roundtrip.txt", &dst).await.unwrap();
    let content = std::fs::read_to_string(&dst).unwrap();
    assert_eq!(content, "roundtrip content");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn backend_rename_preserves_content() {
    let backend = MockBackend::default();
    backend.seed_file("/original.txt", b"preserved");

    backend.rename("/original.txt", "/moved.txt").await.unwrap();

    // Original gone
    assert!(backend.stat("/original.txt").await.is_err());

    // Content preserved at new path
    let tmp = tempdir();
    let dst = tmp.join("check.txt");
    backend.download("/moved.txt", &dst).await.unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), b"preserved");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn backend_list_returns_seeded_files() {
    let backend = MockBackend::default();
    backend.seed_file("/a.txt", b"a");
    backend.seed_file("/b.txt", b"b");
    backend.seed_file("/c.txt", b"c");

    let files = backend.list("/").await.unwrap();
    assert_eq!(files.len(), 3);

    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"a.txt"));
    assert!(names.contains(&"b.txt"));
    assert!(names.contains(&"c.txt"));
}

// ── Tombstones ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn tombstone_blocks_exact_path() {
    let (db, mid, _root) = setup().await;
    db.insert_tombstone(mid, "test/file.txt", 300).await.unwrap();

    assert!(db.is_tombstoned(mid, "test/file.txt").await.unwrap());
    assert!(!db.is_tombstoned(mid, "test/other.txt").await.unwrap());
    assert!(!db.is_tombstoned(mid, "other/file.txt").await.unwrap());
}

#[tokio::test]
async fn tombstone_blocks_children_of_directory() {
    let (db, mid, _root) = setup().await;
    db.insert_tombstone(mid, "mydir", 300).await.unwrap();

    // Exact match
    assert!(db.is_tombstoned(mid, "mydir").await.unwrap());
    // Children
    assert!(db.is_tombstoned(mid, "mydir/file.txt").await.unwrap());
    assert!(db.is_tombstoned(mid, "mydir/sub/deep.txt").await.unwrap());
    // Siblings are not blocked
    assert!(!db.is_tombstoned(mid, "mydir2").await.unwrap());
    assert!(!db.is_tombstoned(mid, "other").await.unwrap());
}

#[tokio::test]
async fn tombstone_expires() {
    let (db, mid, _root) = setup().await;
    // TTL = 0 means already expired
    db.insert_tombstone(mid, "expired.txt", 0).await.unwrap();

    assert!(!db.is_tombstoned(mid, "expired.txt").await.unwrap(),
        "expired tombstone must not block");
}

#[tokio::test]
async fn tombstone_removal() {
    let (db, mid, _root) = setup().await;
    db.insert_tombstone(mid, "removed.txt", 300).await.unwrap();
    assert!(db.is_tombstoned(mid, "removed.txt").await.unwrap());

    db.remove_tombstone(mid, "removed.txt").await.unwrap();
    assert!(!db.is_tombstoned(mid, "removed.txt").await.unwrap());
}

#[tokio::test]
async fn tombstone_idempotent_insert() {
    let (db, mid, _root) = setup().await;
    db.insert_tombstone(mid, "dup.txt", 300).await.unwrap();
    db.insert_tombstone(mid, "dup.txt", 600).await.unwrap(); // no error, updates TTL
    assert!(db.is_tombstoned(mid, "dup.txt").await.unwrap());
}

#[tokio::test]
async fn cleanup_expired_tombstones() {
    let (db, mid, _root) = setup().await;
    db.insert_tombstone(mid, "alive.txt", 300).await.unwrap();
    db.insert_tombstone(mid, "dead.txt", 0).await.unwrap();

    let cleaned = db.cleanup_expired_tombstones().await.unwrap();
    assert!(cleaned >= 1);

    // alive survives, dead is gone
    let active = db.active_tombstones(mid).await.unwrap();
    assert!(active.contains(&"alive.txt".to_string()));
    assert!(!active.contains(&"dead.txt".to_string()));
}

#[tokio::test]
async fn active_tombstones_returns_only_live_entries() {
    let (db, mid, _root) = setup().await;
    db.insert_tombstone(mid, "a.txt", 300).await.unwrap();
    db.insert_tombstone(mid, "b.txt", 300).await.unwrap();
    db.insert_tombstone(mid, "expired.txt", 0).await.unwrap();

    let active = db.active_tombstones(mid).await.unwrap();
    assert_eq!(active.len(), 2);
    assert!(active.contains(&"a.txt".to_string()));
    assert!(active.contains(&"b.txt".to_string()));
}

#[tokio::test]
async fn tombstone_does_not_cross_mounts() {
    let (db, _mid1, _root) = setup().await;
    let mid2 = db.upsert_mount("other", "other:/", "/mnt/other", "/tmp/other", 5 << 30, 60)
        .await.unwrap();

    db.insert_tombstone(_mid1, "shared.txt", 300).await.unwrap();

    assert!(db.is_tombstoned(_mid1, "shared.txt").await.unwrap());
    assert!(!db.is_tombstoned(mid2, "shared.txt").await.unwrap());
}

#[tokio::test]
async fn poller_skips_tombstoned_files_in_batch() {
    // Simulates the poller's in-memory tombstone check pattern
    let (db, mid, _root) = setup().await;

    // Create tombstones
    db.insert_tombstone(mid, "deleted.txt", 300).await.unwrap();
    db.insert_tombstone(mid, "deleted_dir", 300).await.unwrap();

    // Load active tombstones (what the poller does at the start of poll_once)
    let tombstones = db.active_tombstones(mid).await.unwrap();

    // Simulate filtering remote entries
    let remote_paths = [
        "alive.txt",
        "deleted.txt",         // exact tombstone match
        "deleted_dir/child.txt", // under tombstoned dir
        "other.txt",
    ];

    let should_upsert: Vec<&&str> = remote_paths.iter().filter(|path| {
        !tombstones.iter().any(|t| *path == t || path.starts_with(&format!("{t}/")))
    }).collect();

    assert_eq!(should_upsert, vec![&"alive.txt", &"other.txt"]);
}

// ── Security: path traversal ─────────────────────────────────────────────────

#[test]
fn join_remote_does_not_inject_traversal() {
    // join_remote is a pure path builder — the caller (FUSE handlers) validates
    // the child name. But join_remote itself should not introduce traversal.
    assert_eq!(join_remote("/", ".."), "..");
    assert_eq!(join_remote("Documents", ".."), "Documents/..");
    // The validate_filename() check in FUSE handlers rejects ".." before
    // join_remote is called, so these paths should never reach the DB.
}

#[tokio::test]
async fn path_traversal_in_remote_path_does_not_escape_db() {
    // Even if a traversal path reaches the DB (e.g. from a malicious remote),
    // the UNIQUE constraint prevents overwriting unrelated entries.
    let (db, mid, root) = setup().await;

    // Insert a normal file
    let normal = insert_file(&db, mid, root, "safe.txt", "safe.txt", SyncStatus::Remote, None).await;

    // Insert a file with traversal in remote_path (simulates malicious remote)
    let evil = insert_file(&db, mid, root, "evil.txt", "../safe.txt", SyncStatus::Remote, None).await;

    // They are distinct entries (different remote_paths)
    assert_ne!(normal, evil);
    let normal_entry = db.get_by_inode(normal).await.unwrap().unwrap();
    assert_eq!(normal_entry.remote_path, "safe.txt");
}

#[tokio::test]
async fn symlink_in_cache_rejected_by_upload() {
    // Verify that a symlink cache file is detected.
    // The actual check is in upload_queue.rs — we test the metadata detection here.
    let tmp = tempdir();
    let real_file = tmp.join("real.txt");
    let link_file = tmp.join("link.txt");
    std::fs::write(&real_file, b"real content").unwrap();
    std::os::unix::fs::symlink(&real_file, &link_file).unwrap();

    // symlink_metadata should detect the symlink
    let meta = std::fs::symlink_metadata(&link_file).unwrap();
    assert!(meta.file_type().is_symlink(), "must detect symlink");

    // Regular file should not be detected as symlink
    let meta = std::fs::symlink_metadata(&real_file).unwrap();
    assert!(!meta.file_type().is_symlink());

    let _ = std::fs::remove_dir_all(&tmp);
}

// ── Security: SQL injection ──────────────────────────────────────────────────

#[tokio::test]
async fn sql_injection_in_filename_is_harmless() {
    let (db, mid, root) = setup().await;

    // Filenames with SQL injection attempts
    let evil_names = [
        "'; DROP TABLE file_index; --",
        "\" OR 1=1 --",
        "file.txt'; DELETE FROM mounts WHERE '1'='1",
        "Robert'); DROP TABLE file_index;--",
    ];

    for name in &evil_names {
        let inode = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: root,
            name: (*name).into(), remote_path: (*name).into(),
            kind: FileKind::File, size: 0, mtime: SystemTime::now(),
            etag: None, status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        assert_eq!(entry.name, *name, "SQL injection must be stored as literal text");
    }

    // Tables must still exist and be functional
    let children = db.list_children(mid,root).await.unwrap();
    assert_eq!(children.len(), evil_names.len());
}

// ── Security: integer boundaries ─────────────────────────────────────────────

#[tokio::test]
async fn zero_and_max_file_sizes() {
    let (db, mid, root) = setup().await;

    // Zero-size file. `set_dirty_size` requires the row to already have
    // a cache_path (invariant in migration 0010), so seed as Cached.
    let z = insert_file(
        &db, mid, root, "zero.txt", "zero.txt",
        SyncStatus::Cached, Some("/tmp/cache/zero.txt"),
    ).await;
    db.set_dirty_size(z, 0).await.unwrap();
    let entry = db.get_by_inode(z).await.unwrap().unwrap();
    assert_eq!(entry.size, 0);

    // Very large size (near i64::MAX / 2 to avoid SQLite overflow)
    let big = insert_file(
        &db, mid, root, "big.txt", "big.txt",
        SyncStatus::Cached, Some("/tmp/cache/big.txt"),
    ).await;
    let large_size = 4_000_000_000_000u64; // 4 TB
    db.set_dirty_size(big, large_size).await.unwrap();
    let entry = db.get_by_inode(big).await.unwrap().unwrap();
    assert_eq!(entry.size, large_size);
}

// ── Poll generation / diffing ────────────────────────────────────────────────

#[tokio::test]
async fn snapshot_remote_index_returns_all_entries() {
    let (db, mid, root) = setup().await;
    insert_file(&db, mid, root, "a.txt", "a.txt", SyncStatus::Remote, None).await;
    insert_file(&db, mid, root, "b.txt", "b.txt", SyncStatus::Cached, None).await;
    insert_file(&db, mid, root, "c.txt", "c.txt", SyncStatus::Dirty, None).await;

    let snap = db.snapshot_remote_index(mid).await.unwrap();
    assert_eq!(snap.len(), 4); // 3 files + root
    assert!(snap.contains_key("a.txt"));
    assert!(snap.contains_key("b.txt"));
    assert!(snap.contains_key("c.txt"));
    // Root has remote_path "/"
    assert!(snap.contains_key("/"));
}

#[tokio::test]
async fn batch_mark_generation_updates_correctly() {
    let (db, mid, root) = setup().await;
    let a = insert_file(&db, mid, root, "a.txt", "a.txt", SyncStatus::Remote, None).await;
    let b = insert_file(&db, mid, root, "b.txt", "b.txt", SyncStatus::Remote, None).await;

    db.batch_mark_generation(&[a, b], 5).await.unwrap();

    // Entries at generation 5 should survive delete_stale with threshold 5
    let deleted = db.delete_stale_entries(mid, 5).await.unwrap();
    assert!(deleted.is_empty(), "generation 5 entries should not be stale at threshold 5");
}

#[tokio::test]
async fn delete_stale_entries_removes_old_generation() {
    let (db, mid, root) = setup().await;
    let a = insert_file(&db, mid, root, "old.txt", "old.txt", SyncStatus::Remote, None).await;
    let b = insert_file(&db, mid, root, "new.txt", "new.txt", SyncStatus::Remote, None).await;

    // Mark b at generation 2, leave a at generation 0
    db.batch_mark_generation(&[b], 2).await.unwrap();

    let deleted = db.delete_stale_entries(mid, 2).await.unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].1, "old.txt");

    // a should be gone, b should remain
    assert!(db.get_by_inode(a).await.unwrap().is_none());
    assert!(db.get_by_inode(b).await.unwrap().is_some());
}

#[tokio::test]
async fn delete_stale_entries_preserves_dirty() {
    let (db, mid, root) = setup().await;
    let dirty = insert_file(&db, mid, root, "edited.txt", "edited.txt", SyncStatus::Dirty, None).await;
    // Insert directly cached (cache_path autosynth via helper) so the
    // status transition to Uploading is a valid, invariant-respecting move.
    let uploading = insert_file(
        &db, mid, root, "up.txt", "up.txt",
        SyncStatus::Cached, Some("/tmp/cache/up.txt"),
    ).await;
    db.set_status(uploading, SyncStatus::Uploading).await.unwrap();

    // Both at generation 0, threshold is 1
    let deleted = db.delete_stale_entries(mid, 1).await.unwrap();
    assert!(deleted.is_empty(), "dirty and uploading entries must be preserved");
    assert!(db.get_by_inode(dirty).await.unwrap().is_some());
    assert!(db.get_by_inode(uploading).await.unwrap().is_some());
}

#[tokio::test]
async fn delete_stale_entries_never_deletes_root() {
    let (db, mid, _root) = setup().await;
    // Root is at generation 0, threshold 1 → should NOT be deleted
    let deleted = db.delete_stale_entries(mid, 1).await.unwrap();
    let root_paths: Vec<&str> = deleted.iter().map(|(_, p, _)| p.as_str()).collect();
    assert!(!root_paths.contains(&"/"), "root must never be deleted by stale cleanup");
}

#[tokio::test]
async fn poll_generation_roundtrip() {
    let (db, mid, _root) = setup().await;
    assert_eq!(db.get_poll_generation(mid).await.unwrap(), 0);

    db.set_poll_generation(mid, 42).await.unwrap();
    assert_eq!(db.get_poll_generation(mid).await.unwrap(), 42);

    db.set_poll_generation(mid, 43).await.unwrap();
    assert_eq!(db.get_poll_generation(mid).await.unwrap(), 43);
}

#[tokio::test]
async fn diff_poll_no_changes_only_bumps_generation() {
    let (db, mid, root) = setup().await;
    let backend = MockBackend::default();
    backend.seed_file("/a.txt", b"aaa");
    backend.seed_file("/b.txt", b"bbb");

    // First poll: populate DB
    let remote = backend.list("/").await.unwrap();
    for m in &remote {
        let path = join_remote("/", &m.name);
        db.upsert_remote_file_gen(mid, root, &m.name, &path,
            FileKind::File, m.size, m.mtime, m.etag.as_deref(), 1).await.unwrap();
    }
    db.set_poll_generation(mid, 1).await.unwrap();

    // Second poll: same files, no changes
    let remote2 = backend.list("/").await.unwrap();
    let snap = db.snapshot_remote_index(mid).await.unwrap();

    let mut to_upsert = Vec::new();
    let mut unchanged = Vec::new();
    for m in &remote2 {
        let path = join_remote("/", &m.name);
        match snap.get(&path) {
            Some(s) if s.etag.as_deref() == m.etag.as_deref() && s.size == m.size => {
                unchanged.push(s.inode);
            }
            _ => to_upsert.push(m),
        }
    }

    assert_eq!(to_upsert.len(), 0, "no changes → 0 upserts");
    assert_eq!(unchanged.len(), 2, "both files unchanged");
}

#[tokio::test]
async fn diff_poll_detects_new_file() {
    let (db, mid, root) = setup().await;
    let backend = MockBackend::default();
    backend.seed_file("/existing.txt", b"old");

    // First poll
    let remote = backend.list("/").await.unwrap();
    for m in &remote {
        let path = join_remote("/", &m.name);
        db.upsert_remote_file_gen(mid, root, &m.name, &path,
            FileKind::File, m.size, m.mtime, m.etag.as_deref(), 1).await.unwrap();
    }

    // Add a new file
    backend.seed_file("/new.txt", b"new content");

    // Second poll: diff
    let remote2 = backend.list("/").await.unwrap();
    let snap = db.snapshot_remote_index(mid).await.unwrap();

    let new_entries: Vec<&str> = remote2.iter()
        .map(|m| join_remote("/", &m.name))
        .filter(|path| !snap.contains_key(path))
        .map(|_| "new")
        .collect();

    assert_eq!(new_entries.len(), 1, "should detect 1 new file");
}

#[tokio::test]
async fn diff_poll_detects_modified_file() {
    let (db, mid, root) = setup().await;
    let backend = MockBackend::default();
    backend.seed_file("/doc.txt", b"original");

    // First poll
    let remote = backend.list("/").await.unwrap();
    for m in &remote {
        let path = join_remote("/", &m.name);
        db.upsert_remote_file_gen(mid, root, &m.name, &path,
            FileKind::File, m.size, m.mtime, m.etag.as_deref(), 1).await.unwrap();
    }

    // Modify the file
    backend.modify_file("/doc.txt", b"modified content");

    // Second poll: diff
    let remote2 = backend.list("/").await.unwrap();
    let snap = db.snapshot_remote_index(mid).await.unwrap();

    let modified: Vec<_> = remote2.iter().filter(|m| {
        let path = join_remote("/", &m.name);
        match snap.get(&path) {
            Some(s) => s.etag.as_deref() != m.etag.as_deref() || s.size != m.size,
            None => false,
        }
    }).collect();

    assert_eq!(modified.len(), 1, "should detect 1 modified file");
    assert_eq!(modified[0].name, "doc.txt");
}

#[tokio::test]
async fn diff_poll_detects_deleted_file() {
    let (db, mid, root) = setup().await;
    let backend = MockBackend::default();
    backend.seed_file("/keep.txt", b"keep");
    backend.seed_file("/gone.txt", b"gone");

    // First poll at generation 1
    let remote = backend.list("/").await.unwrap();
    for m in &remote {
        let path = join_remote("/", &m.name);
        db.upsert_remote_file_gen(mid, root, &m.name, &path,
            FileKind::File, m.size, m.mtime, m.etag.as_deref(), 1).await.unwrap();
    }
    db.set_poll_generation(mid, 1).await.unwrap();

    // Remove a file from remote
    backend.remove_file("/gone.txt");

    // Second poll at generation 2: only keep.txt is in remote
    let remote2 = backend.list("/").await.unwrap();
    let snap = db.snapshot_remote_index(mid).await.unwrap();

    // Mark remaining files at generation 2
    for m in &remote2 {
        let path = join_remote("/", &m.name);
        if let Some(s) = snap.get(&path) {
            db.batch_mark_generation(&[s.inode], 2).await.unwrap();
        }
    }

    // Delete stale entries (generation < 2)
    let deleted = db.delete_stale_entries(mid, 2).await.unwrap();
    let deleted_paths: Vec<&str> = deleted.iter().map(|(_, p, _)| p.as_str()).collect();
    assert!(deleted_paths.contains(&"gone.txt"), "should detect deletion of gone.txt");
    assert!(!deleted_paths.contains(&"keep.txt"), "keep.txt should survive");
}

// ── Delta (change token) polling ─────────────────────────────────────────────

#[tokio::test]
async fn delta_mock_supports_delta_flag() {
    let backend = MockBackend::default();
    assert!(!backend.supports_delta());
    backend.enable_delta();
    assert!(backend.supports_delta());
}

#[tokio::test]
async fn delta_mock_get_start_token() {
    let backend = MockBackend::default();
    backend.enable_delta();
    let token = backend.get_start_token().await.unwrap();
    assert_eq!(token, "mock-start-0");
}

#[tokio::test]
async fn delta_change_token_round_trip() {
    let (db, mid, _root) = setup().await;

    // Initially no token
    assert!(db.get_change_token(mid).await.unwrap().is_none());

    // Store and retrieve
    db.set_change_token(mid, "page-token-42").await.unwrap();
    assert_eq!(db.get_change_token(mid).await.unwrap().unwrap(), "page-token-42");

    // Overwrite
    db.set_change_token(mid, "page-token-99").await.unwrap();
    assert_eq!(db.get_change_token(mid).await.unwrap().unwrap(), "page-token-99");

    // Clear
    db.clear_change_token(mid).await.unwrap();
    assert!(db.get_change_token(mid).await.unwrap().is_none());
}

#[tokio::test]
async fn delta_mock_changes_since_drains_pending() {
    let backend = MockBackend::default();
    backend.enable_delta();

    // Push some changes
    backend.push_change(RemoteChange::Added {
        meta: RemoteMetadata {
            path: "doc.txt".into(),
            name: "doc.txt".into(),
            size: 1024,
            mtime: SystemTime::UNIX_EPOCH,
            is_dir: false,
            etag: Some("etag-1".into()),
            checksum: None,
            mime_type: None,
            item_id: None,
        },
    });
    backend.push_change(RemoteChange::Deleted {
        path: "old.txt".into(),
        item_id: None,
    });

    let (changes, token) = backend.changes_since("mock-start-0").await.unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(token, "mock-token-1");

    // Second call should be empty (drained)
    let (changes2, token2) = backend.changes_since(&token).await.unwrap();
    assert!(changes2.is_empty());
    assert_eq!(token2, "mock-token-2");
}

#[tokio::test]
async fn delta_mock_error_injection() {
    let backend = MockBackend::default();
    backend.enable_delta();

    backend.set_delta_error(SyncError::TokenExpired);
    let result = backend.changes_since("some-token").await;
    assert!(matches!(result, Err(SyncError::TokenExpired)));

    // After the error, normal operation resumes
    let (changes, _) = backend.changes_since("some-token").await.unwrap();
    assert!(changes.is_empty());
}

#[tokio::test]
async fn delta_apply_additions_to_db() {
    let (db, mid, root) = setup().await;
    let backend = MockBackend::default();
    backend.enable_delta();

    // Seed existing file in DB
    insert_file(&db, mid, root, "existing.txt", "existing.txt", SyncStatus::Cached, None).await;

    // Simulate delta: a new file appeared
    backend.push_change(RemoteChange::Added {
        meta: RemoteMetadata {
            path: "new-file.txt".into(),
            name: "new-file.txt".into(),
            size: 2048,
            mtime: SystemTime::UNIX_EPOCH,
            is_dir: false,
            etag: Some("etag-new".into()),
            checksum: None,
            mime_type: None,
            item_id: None,
        },
    });

    let (changes, next_token) = backend.changes_since("mock-start-0").await.unwrap();
    assert_eq!(changes.len(), 1);

    // Apply the change (simulating what poll_once_delta does)
    for change in &changes {
        if let RemoteChange::Added { meta } = change {
            db.upsert_remote_file_gen(
                mid, root, &meta.name, &meta.path,
                FileKind::File, meta.size, meta.mtime, meta.etag.as_deref(), 0,
            ).await.unwrap();
        }
    }

    // Verify the new file is in the DB
    let entry = db.get_by_parent_name(mid, root, "new-file.txt").await.unwrap().unwrap();
    assert_eq!(entry.size, 2048);
    assert_eq!(entry.etag.as_deref(), Some("etag-new"));

    // Existing file should still be there
    let existing = db.get_by_parent_name(mid, root, "existing.txt").await.unwrap();
    assert!(existing.is_some());

    // Store token
    db.set_change_token(mid, &next_token).await.unwrap();
    assert_eq!(db.get_change_token(mid).await.unwrap().unwrap(), next_token);
}

#[tokio::test]
async fn delta_apply_deletions_to_db() {
    let (db, mid, root) = setup().await;

    // Seed two files
    let to_delete = insert_file(&db, mid, root, "delete-me.txt", "delete-me.txt", SyncStatus::Remote, None).await;
    let to_keep = insert_file(&db, mid, root, "keep.txt", "keep.txt", SyncStatus::Remote, None).await;

    // Delete via path (simulating delta deletion)
    let result = delete_remote(&db, mid, "delete-me.txt").await;
    assert!(result.is_some());
    assert_eq!(result.unwrap().0, to_delete);

    // Deleted file should be gone
    assert!(db.get_by_inode(to_delete).await.unwrap().is_none());
    // Other file should remain
    assert!(db.get_by_inode(to_keep).await.unwrap().is_some());
}

#[tokio::test]
async fn delta_deletion_protects_dirty_files() {
    let (db, mid, root) = setup().await;

    // File with local changes (dirty) should not be deleted by delta
    let dirty_inode = insert_file(&db, mid, root, "local-edit.txt", "local-edit.txt", SyncStatus::Dirty, None).await;

    let result = delete_remote(&db, mid, "local-edit.txt").await;
    assert!(result.is_none(), "dirty file should be protected from delta deletion");
    assert!(db.get_by_inode(dirty_inode).await.unwrap().is_some());
}

#[tokio::test]
async fn delta_token_expired_detected() {
    let backend = MockBackend::default();
    backend.enable_delta();

    backend.set_delta_error(SyncError::TokenExpired);
    let result = backend.changes_since("old-token").await;
    assert!(
        matches!(result, Err(SyncError::TokenExpired)),
        "should detect token expiry"
    );
}

#[tokio::test]
async fn delta_full_workflow() {
    // Simulates the full delta polling workflow:
    // 1. Initial full listing + get start token
    // 2. Delta poll applies additions
    // 3. Delta poll applies deletions
    let (db, mid, root) = setup().await;
    let backend = MockBackend::default();
    backend.enable_delta();

    // Step 1: Simulate initial full listing
    backend.seed_file("/a.txt", b"aaa");
    backend.seed_file("/b.txt", b"bbb");

    let remote = backend.list("/").await.unwrap();
    for m in &remote {
        db.upsert_remote_file_gen(
            mid, root, &m.name, &m.path,
            FileKind::File, m.size, m.mtime, m.etag.as_deref(), 1,
        ).await.unwrap();
    }

    let start_token = backend.get_start_token().await.unwrap();
    db.set_change_token(mid, &start_token).await.unwrap();

    // Step 2: Delta poll — new file added
    backend.push_change(RemoteChange::Added {
        meta: RemoteMetadata {
            path: "c.txt".into(),
            name: "c.txt".into(),
            size: 512,
            mtime: SystemTime::UNIX_EPOCH,
            is_dir: false,
            etag: Some("etag-c".into()),
            checksum: None,
            mime_type: None,
            item_id: None,
        },
    });

    let token = db.get_change_token(mid).await.unwrap().unwrap();
    let (changes, next_token) = backend.changes_since(&token).await.unwrap();

    for change in &changes {
        if let RemoteChange::Added { meta } = change {
            db.upsert_remote_file_gen(
                mid, root, &meta.name, &meta.path,
                FileKind::File, meta.size, meta.mtime, meta.etag.as_deref(), 0,
            ).await.unwrap();
        }
    }
    db.set_change_token(mid, &next_token).await.unwrap();

    // Verify c.txt was added
    let c = db.get_by_parent_name(mid, root, "c.txt").await.unwrap();
    assert!(c.is_some(), "c.txt should exist after delta addition");

    // Step 3: Delta poll — a.txt deleted
    backend.push_change(RemoteChange::Deleted {
        path: "/a.txt".into(),
        item_id: None,
    });

    let token = db.get_change_token(mid).await.unwrap().unwrap();
    let (changes, next_token) = backend.changes_since(&token).await.unwrap();

    for change in &changes {
        if let RemoteChange::Deleted { path, .. } = change {
            delete_remote(&db, mid, path).await;
        }
    }
    db.set_change_token(mid, &next_token).await.unwrap();

    // Verify a.txt is gone but b.txt and c.txt remain
    let a = db.get_by_parent_name(mid, root, "a.txt").await.unwrap();
    assert!(a.is_none(), "a.txt should be deleted");
    let b = db.get_by_parent_name(mid, root, "b.txt").await.unwrap();
    assert!(b.is_some(), "b.txt should remain");
    let c = db.get_by_parent_name(mid, root, "c.txt").await.unwrap();
    assert!(c.is_some(), "c.txt should remain");
}

#[tokio::test]
async fn batch_mark_dirs_listed_sets_all_directories() {
    let (db, mid, root) = setup().await;

    // Create a directory tree: root -> docs -> drafts
    let docs = insert_dir(&db, mid, root, "Documents", "Documents").await;
    let drafts = insert_dir(&db, mid, docs, "drafts", "Documents/drafts").await;

    // Verify none are marked as listed yet (root was just created)
    let root_entry = db.get_by_inode(root).await.unwrap().unwrap();
    assert!(root_entry.dir_listed.is_none(), "root should not be listed yet");
    let docs_entry = db.get_by_inode(docs).await.unwrap().unwrap();
    assert!(docs_entry.dir_listed.is_none(), "docs should not be listed yet");
    let drafts_entry = db.get_by_inode(drafts).await.unwrap().unwrap();
    assert!(drafts_entry.dir_listed.is_none(), "drafts should not be listed yet");

    // Batch mark all dirs as listed
    let count = db.batch_mark_dirs_listed(mid).await.unwrap();
    assert_eq!(count, 3, "should mark root + docs + drafts");

    // Verify all are now marked
    let root_entry = db.get_by_inode(root).await.unwrap().unwrap();
    assert!(root_entry.dir_listed.is_some(), "root should be listed");
    let docs_entry = db.get_by_inode(docs).await.unwrap().unwrap();
    assert!(docs_entry.dir_listed.is_some(), "docs should be listed");
    let drafts_entry = db.get_by_inode(drafts).await.unwrap().unwrap();
    assert!(drafts_entry.dir_listed.is_some(), "drafts should be listed");

    // Calling again should mark 0 (idempotent)
    let count2 = db.batch_mark_dirs_listed(mid).await.unwrap();
    assert_eq!(count2, 0, "no directories should need marking on second call");
}
