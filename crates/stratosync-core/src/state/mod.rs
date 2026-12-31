/// SQLite state database — the daemon's persistent store.
///
/// See docs/architecture/04-state-db.md for full schema documentation.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use tokio::sync::Mutex;
use tracing::{debug, info};

use crate::types::{FileEntry, FileKind, Inode, SyncStatus, FUSE_ROOT_INODE};

mod conflicts;
pub use conflicts::{original_name, Conflict, DETACHED_SECS};
use conflicts::WAITING;

/// Lightweight snapshot of a file_index row for in-memory diffing.
#[derive(Debug, Clone)]
pub struct RemoteSnapshot {
    pub inode:  Inode,
    pub etag:   Option<String>,
    pub size:   u64,
    pub status: SyncStatus,
    pub item_id: Option<String>,
    /// Unix time of our own last change to this row.
    pub local_change_at: i64,
}

// ── DB wrapper ────────────────────────────────────────────────────────────────

/// One listed child of a remote directory:
/// `(name, remote_path, kind, size, mtime, etag)`.
pub type RemoteChildRow = (String, String, FileKind, u64, SystemTime, Option<String>);

/// Thread-safe wrapper around a SQLite connection.
///
/// We use a single writer connection (WAL mode) shared behind a Mutex.
/// Read-heavy paths should use a separate read connection pool (Phase 2).
#[derive(Clone)]
pub struct StateDb {
    conn: Arc<Mutex<Connection>>,
}

impl StateDb {
    /// Open (or create) the database at the given path.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create state dir {parent:?}"))?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("open state DB at {path:?}"))?;

        // Pragmas — must run before any schema work
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous   = NORMAL;
             PRAGMA foreign_keys  = ON;
             PRAGMA busy_timeout  = 5000;
             PRAGMA auto_vacuum   = INCREMENTAL;",
        )?;

        let db = Self { conn: Arc::new(Mutex::new(conn)) };
        Ok(db)
    }

    /// Open an in-memory database (for tests).
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys  = ON;",
        )?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    // ── Migration ────────────────────────────────────────────────────────────

    pub async fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().await;
        run_migrations(&conn)
    }

    // ── Mount CRUD ───────────────────────────────────────────────────────────

    pub async fn upsert_mount(
        &self,
        name:        &str,
        remote:      &str,
        mount_path:  &str,
        cache_dir:   &str,
        cache_quota: u64,
        poll_secs:   u32,
    ) -> Result<u32> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO mounts (name, remote, mount_path, cache_dir, cache_quota, poll_secs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(name) DO UPDATE SET
               remote=excluded.remote,
               mount_path=excluded.mount_path,
               cache_dir=excluded.cache_dir,
               cache_quota=excluded.cache_quota,
               poll_secs=excluded.poll_secs",
            params![name, remote, mount_path, cache_dir, cache_quota as i64, poll_secs],
        )?;
        let id: u32 = conn.query_row(
            "SELECT id FROM mounts WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    pub async fn get_mount_id(&self, name: &str) -> Result<Option<u32>> {
        let conn = self.conn.lock().await;
        let id = conn.query_row(
            "SELECT id FROM mounts WHERE name = ?1",
            params![name],
            |r| r.get(0),
        ).optional()?;
        Ok(id)
    }

    // ── File index: insert / update ──────────────────────────────────────────

    /// Insert the FUSE root directory at inode 1 with NULL parent.
    /// Uses an explicit inode value to avoid self-referencing FK issues
    /// (autoincrement may not start at 1 if the table was previously populated).
    pub async fn insert_root(&self, entry: &NewFileEntry) -> Result<Inode> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT OR REPLACE INTO file_index
               (inode, mount_id, parent_inode, name, remote_path, kind, size, mtime,
                etag, status, cache_path, cache_size)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                FUSE_ROOT_INODE as i64,
                entry.mount_id,
                entry.name,
                entry.remote_path,
                entry.kind.as_str(),
                entry.size as i64,
                to_unix(entry.mtime),
                entry.etag,
                entry.status.as_str(),
                entry.cache_path.as_ref().map(|p| p.to_str()),
                entry.cache_size.map(|s| s as i64),
            ],
        )?;
        Ok(FUSE_ROOT_INODE)
    }

    /// Insert a new file entry. Returns the new inode. A new local file at the
    /// name of a waiting conflict takes that over (status `conflict`).
    pub async fn insert_file(&self, entry: &NewFileEntry) -> Result<Inode> {
        let mut conn = self.conn.lock().await;
        let conn = conn.transaction()?;
        conn.execute(
            "INSERT INTO file_index
               (mount_id, parent_inode, name, remote_path, kind, size, mtime,
                etag, status, cache_path, cache_size, local_change_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, unixepoch())",
            params![
                entry.mount_id,
                entry.parent,
                entry.name,
                entry.remote_path,
                entry.kind.as_str(),
                entry.size as i64,
                to_unix(entry.mtime),
                entry.etag,
                entry.status.as_str(),
                entry.cache_path.as_ref().map(|p| p.to_str()),
                entry.cache_size.map(|s| s as i64),
            ],
        )?;
        let inode = conn.last_insert_rowid() as u64;
        if entry.status == SyncStatus::Dirty { conflicts::adopt(&conn, inode)?; }
        conn.commit()?;
        Ok(inode)
    }

    /// Batch upsert children of a directory in a single transaction.
    /// Much faster than individual upserts (single mutex acquire, single txn).
    pub async fn batch_upsert_remote_files(
        &self,
        mount_id:   u32,
        parent:     Inode,
        entries:    &[RemoteChildRow],
    ) -> Result<()> {
        self.batch_upsert_remote_files_gen(mount_id, parent, entries, 0).await
    }

    /// Store the listing of one folder, requested at `listed_at` (unix time).
    /// Skipped if the folder was renamed meanwhile; rows changed since then
    /// are newer than the listing and keep their state. A full listing
    /// running at the same time will not take these rows for deleted.
    pub async fn store_dir_listing(
        &self, mount_id: u32, dir: &FileEntry, entries: &[RemoteChildRow], listed_at: i64,
    ) -> Result<()> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let same: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM file_index WHERE inode=?1 AND remote_path=?2)",
            params![dir.inode as i64, dir.remote_path], |r| r.get(0),
        )?;
        if !same { return Ok(()); }
        for (name, remote_path, kind, size, mtime, etag) in entries {
            tx.execute(
                "INSERT INTO file_index
                   (mount_id, parent_inode, name, remote_path, kind, size, mtime, etag, status, local_change_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'remote', unixepoch())
                 ON CONFLICT(mount_id, remote_path) DO UPDATE SET
                   parent_inode = excluded.parent_inode, name = excluded.name, kind = excluded.kind,
                   size = excluded.size, mtime = excluded.mtime, etag = excluded.etag,
                   local_change_at = excluded.local_change_at,
                   status = CASE
                     WHEN status IN ('remote','hydrating') THEN status
                     WHEN status = 'cached' AND (etag IS excluded.etag
                          OR (size = excluded.size AND mtime = excluded.mtime
                              AND length(etag) != length(excluded.etag))) THEN status
                     ELSE 'stale'
                   END
                 WHERE local_change_at < ?9 AND status NOT IN ('dirty','uploading','conflict')",
                params![mount_id, dir.inode as i64, name, remote_path, kind.as_str(),
                        *size as i64, to_unix(*mtime), etag.as_deref(), listed_at],
            )?;
        }
        tx.execute("UPDATE file_index SET dir_listed = unixepoch() WHERE inode = ?1", params![dir.inode as i64])?;
        tx.commit()?;
        Ok(())
    }

    /// Batch upsert with explicit poll_generation.
    pub async fn batch_upsert_remote_files_gen(
        &self,
        mount_id:       u32,
        parent:         Inode,
        entries:        &[RemoteChildRow],
        poll_generation: u64,
    ) -> Result<()> {
        // Process in chunks to avoid holding the mutex for too long
        const CHUNK_SIZE: usize = 1000;
        for chunk in entries.chunks(CHUNK_SIZE) {
            let conn = self.conn.lock().await;
            conn.execute_batch("BEGIN")?;
            let result: Result<()> = (|| {
                for (name, remote_path, kind, size, mtime, etag) in chunk {
                    conn.execute(
                        "INSERT INTO file_index
                           (mount_id, parent_inode, name, remote_path, kind, size, mtime, etag, status, poll_generation)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'remote', ?9)
                         ON CONFLICT(mount_id, remote_path) DO UPDATE SET
                           parent_inode    = excluded.parent_inode,
                           name            = excluded.name,
                           kind            = excluded.kind,
                           size  = CASE WHEN status IN ('dirty','uploading','conflict') THEN size  ELSE excluded.size  END,
               mtime = CASE WHEN status IN ('dirty','uploading','conflict') THEN mtime ELSE excluded.mtime END,
               etag  = CASE WHEN status IN ('dirty','uploading','conflict') THEN etag  ELSE excluded.etag  END,
               poll_generation = excluded.poll_generation, status = CASE
                 WHEN status IN ('dirty','uploading','conflict','hydrating') THEN status
                 WHEN status = 'cached' AND (etag IS excluded.etag
                      OR (size = excluded.size AND mtime = excluded.mtime
                          AND length(etag) != length(excluded.etag))) THEN status
                 ELSE 'stale'
               END",
                        params![
                            mount_id, parent as i64, name, remote_path,
                            kind.as_str(), *size as i64, to_unix(*mtime), etag.as_deref(),
                            poll_generation as i64,
                        ],
                    )?;
                }
                Ok(())
            })();
            match &result {
                Ok(()) => conn.execute_batch("COMMIT")?,
                Err(_) => { let _ = conn.execute_batch("ROLLBACK"); }
            }
            result?;
        }
        Ok(())
    }

    /// Upsert by (mount_id, remote_path) — used during remote listing.
    /// Thin wrapper around `upsert_remote_file_by_id_or_path` with no
    /// `item_id`. Kept for back-compat with tests and any caller that
    /// genuinely doesn't have an ID; production poll paths use the
    /// id-aware method directly so renames update in place.
    pub async fn upsert_remote_file(
        &self,
        mount_id:    u32,
        parent:      Inode,
        name:        &str,
        remote_path: &str,
        kind:        FileKind,
        size:        u64,
        mtime:       SystemTime,
        etag:        Option<&str>,
    ) -> Result<Inode> {
        self.upsert_remote_file_by_id_or_path(
            mount_id, parent, name, remote_path,
            kind, size, mtime, etag, None, 0,
        ).await
    }

    /// Upsert with explicit poll_generation. Same back-compat shim
    /// pattern as `upsert_remote_file`.
    pub async fn upsert_remote_file_gen(
        &self,
        mount_id:        u32,
        parent:          Inode,
        name:            &str,
        remote_path:     &str,
        kind:            FileKind,
        size:            u64,
        mtime:           SystemTime,
        etag:            Option<&str>,
        poll_generation: u64,
    ) -> Result<Inode> {
        self.upsert_remote_file_by_id_or_path(
            mount_id, parent, name, remote_path,
            kind, size, mtime, etag, None, poll_generation,
        ).await
    }

    // ── File index: reads ─────────────────────────────────────────────────────

    pub async fn get_by_inode(&self, inode: Inode) -> Result<Option<FileEntry>> {
        let conn = self.conn.lock().await;
        let row = conn.query_row(
            "SELECT inode, mount_id, parent_inode, name, remote_path, kind,
                    size, mtime, etag, status, cache_path, cache_size, dir_listed
             FROM file_index WHERE inode = ?1",
            params![inode as i64],
            row_to_entry,
        ).optional()?;
        Ok(row)
    }

    pub async fn get_by_parent_name(
        &self,
        mount_id: u32,
        parent:   Inode,
        name:     &str,
    ) -> Result<Option<FileEntry>> {
        let conn = self.conn.lock().await;
        conn.query_row(
            "SELECT inode, mount_id, parent_inode, name, remote_path, kind,
                    size, mtime, etag, status, cache_path, cache_size, dir_listed
             FROM file_index WHERE mount_id = ?1 AND parent_inode = ?2 AND name = ?3",
            params![mount_id, parent as i64, name],
            row_to_entry,
        ).optional().map_err(Into::into)
    }

    pub async fn list_children(&self, mount_id: u32, parent: Inode) -> Result<Vec<FileEntry>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT inode, mount_id, parent_inode, name, remote_path, kind,
                    size, mtime, etag, status, cache_path, cache_size, dir_listed
             FROM file_index WHERE mount_id = ?1 AND parent_inode = ?2
             ORDER BY inode ASC",
        )?;
        let rows = stmt.query_map(params![mount_id, parent as i64], row_to_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ── Status transitions ────────────────────────────────────────────────────

    pub async fn set_status(&self, inode: Inode, status: SyncStatus) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index SET status = ?1 WHERE inode = ?2",
            params![status.as_str(), inode as i64],
        )?;
        Ok(())
    }

    /// Mark a file as dirty and update its size (for getattr accuracy after writes).
    /// One that waits for a decision keeps waiting.
    pub async fn set_dirty_size(&self, inode: Inode, size: u64) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            &format!("UPDATE file_index SET status=CASE WHEN {WAITING} THEN status ELSE 'dirty' END,
                                   size=?1, cache_size=?1 WHERE inode=?2"),
            params![size as i64, inode as i64],
        )?;
        conflicts::count_edit(&conn, inode)?;
        Ok(())
    }

    /// Mark a file as dirty and record both its size AND its cache_path
    /// in one atomic update. Used by setattr/truncate when it materializes
    /// a cache file out-of-band on a never-hydrated row: the DB previously
    /// had `cache_path = NULL` and bumping just the dirty flag (via
    /// `set_dirty_size`) would leave the upload queue with no idea where
    /// the on-disk file actually lives, causing a "dirty but no cache_path"
    /// fatal on every poll cycle.
    pub async fn set_dirty_with_cache_path(
        &self, inode: Inode, cache_path: &Path, size: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            &format!("UPDATE file_index
             SET status=CASE WHEN {WAITING} THEN status ELSE 'dirty' END, size=?1, cache_size=?1, cache_path=?2
             WHERE inode=?3"),
            params![size as i64, cache_path.to_string_lossy(), inode as i64],
        )?;
        conflicts::count_edit(&conn, inode)?;
        Ok(())
    }

    pub async fn set_cached(
        &self,
        inode:      Inode,
        cache_path: &Path,
        cache_size: u64,
        etag:       Option<&str>,
        mtime:      SystemTime,
        size:       u64,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index
             SET status='cached', cache_path=?1, cache_size=?2,
                 etag=?3, mtime=?4, size=?5, cache_mtime=unixepoch()
             WHERE inode = ?6",
            params![
                cache_path.to_str(),
                cache_size as i64,
                etag,
                to_unix(mtime),
                size as i64,
                inode as i64,
            ],
        )?;
        // Touch LRU
        conn.execute(
            "INSERT INTO cache_lru (inode, last_access) VALUES (?1, unixepoch())
             ON CONFLICT(inode) DO UPDATE SET last_access=unixepoch()",
            params![inode as i64],
        )?;
        Ok(())
    }

    /// Mark a file as cached after a successful upload. Unlike `set_cached`,
    /// this does NOT touch `cache_path` — the cache file already lives at
    /// the path the row records (or wherever a concurrent FUSE rename has
    /// since moved it to). Overwriting `cache_path` here would lose the
    /// rename's update and leave subsequent uploads pointing at a phantom
    /// path. See `upload_completion_does_not_clobber_cache_path_after_rename`.
    pub async fn set_uploaded(
        &self,
        inode:      Inode,
        cache_size: u64,
        etag:       Option<&str>,
        mtime:      SystemTime,
        size:       u64,
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        // The new etag is recorded either way: it is what the cloud now
        // has. But a write that landed mid-upload flipped the row back to
        // `dirty`; its size must stay, and it must be uploaded again.
        conn.execute(
            "UPDATE file_index
             SET etag=?2, mtime=?3, cache_mtime=unixepoch(), local_change_at=unixepoch(),
                 cache_size = CASE WHEN status='dirty' THEN cache_size ELSE ?1 END,
                 size       = CASE WHEN status='dirty' THEN size       ELSE ?4 END,
                 status     = CASE WHEN status='dirty' THEN status     ELSE 'cached' END
             WHERE inode = ?5 AND status != 'conflict'",
            params![cache_size as i64, etag, to_unix(mtime), size as i64, inode as i64],
        )?;
        conn.execute(
            "INSERT INTO cache_lru (inode, last_access)
             SELECT inode, unixepoch() FROM file_index WHERE inode=?1
             ON CONFLICT(inode) DO UPDATE SET last_access=unixepoch()",
            params![inode as i64],
        )?;
        let dirty = conn.query_row(
            "SELECT status IN ('dirty','conflict') FROM file_index WHERE inode=?1",
            params![inode as i64], |r| r.get(0),
        ).optional()?.unwrap_or(false);
        if !dirty { conflicts::close_uploaded(&conn, inode)?; }
        Ok(!dirty)
    }

    /// Take ownership of downloading this file. False if someone else is
    /// already downloading it, or it has local content.
    pub async fn claim_hydration(&self, inode: Inode) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.execute(
            "UPDATE file_index SET status='hydrating'
             WHERE inode=?1 AND status IN ('remote','stale')",
            params![inode as i64],
        )? > 0)
    }

    /// Give up a download claim. Leaves any other status alone, so a local
    /// write that landed meanwhile stays dirty.
    pub async fn release_hydration(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index
             SET status = CASE WHEN cache_path IS NULL THEN 'remote' ELSE 'stale' END
             WHERE inode=?1 AND status='hydrating'",
            params![inode as i64],
        )?;
        Ok(())
    }

    /// Record a finished download. False if the row is no longer waiting
    /// for one (a local write or a deletion won). If the cloud version
    /// changed while downloading, the row becomes `stale`, not `cached`.
    pub async fn finish_hydration(
        &self, inode: Inode, cache_path: &Path, size: u64, started_with_etag: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "UPDATE file_index
             SET status = CASE WHEN etag IS ?4 THEN 'cached' ELSE 'stale' END,
                 cache_path=?1, cache_size=?2, size=?2, cache_mtime=unixepoch()
             WHERE inode=?3 AND status='hydrating'",
            params![cache_path.to_str(), size as i64, inode as i64, started_with_etag],
        )?;
        if n > 0 {
            conn.execute(
                "INSERT INTO cache_lru (inode, last_access) VALUES (?1, unixepoch())
                 ON CONFLICT(inode) DO UPDATE SET last_access=unixepoch()",
                params![inode as i64],
            )?;
        }
        Ok(n > 0)
    }

    /// Begin uploading. False if there is nothing to upload.
    pub async fn claim_upload(&self, inode: Inode) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.execute(
            "UPDATE file_index SET status='uploading', upload_tried=1
             WHERE inode=?1 AND status IN ('dirty','uploading')",
            params![inode as i64],
        )? > 0)
    }

    pub async fn upload_tried(&self, inode: Inode) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.query_row("SELECT upload_tried FROM file_index WHERE inode=?1",
            params![inode as i64], |r| r.get(0)).optional()?.unwrap_or(false))
    }

    /// Finish an upload attempt that didn't work: `uploading` -> `dirty`.
    pub async fn release_upload(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index SET status='dirty' WHERE inode=?1 AND status='uploading'",
            params![inode as i64],
        )?;
        Ok(())
    }

    /// Give up the local copy of a clean file. False if it isn't clean.
    pub async fn claim_eviction(&self, inode: Inode) -> Result<bool> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "UPDATE file_index
             SET status='remote', cache_path=NULL, cache_size=NULL, cache_mtime=NULL
             WHERE inode=?1 AND status IN ('cached','stale')",
            params![inode as i64],
        )?;
        if n > 0 {
            conn.execute("DELETE FROM cache_lru WHERE inode=?1", params![inode as i64])?;
        }
        Ok(n > 0)
    }

    // ── Pending remote operations ────────────────────────────────────────────
    //
    // Folder creation, deletes and renames are recorded here before they
    // are attempted, so they survive failures and restarts and run in order.

    pub async fn push_remote_op(
        &self, mount_id: u32, op: &str, path: &str, dest: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO sync_queue (mount_id, op, remote_path, remote_dest) VALUES (?1,?2,?3,?4)",
            params![mount_id, op, path, dest],
        )?;
        Ok(())
    }

    /// Oldest first.
    pub async fn pending_remote_ops(&self, mount_id: u32, limit: usize) -> Result<Vec<RemoteOp>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, op, remote_path, remote_dest, attempt, MAX(0, next_attempt - unixepoch())
             FROM sync_queue WHERE mount_id=?1 AND op != 'upload' ORDER BY id LIMIT ?2",
        )?;
        let ops = stmt.query_map(params![mount_id, limit as i64], |r| Ok(RemoteOp {
            id: r.get(0)?, op: r.get(1)?, path: r.get(2)?, dest: r.get(3)?,
            attempt: r.get(4)?, wait_secs: r.get::<_, i64>(5)? as u64,
        }))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ops)
    }

    /// Does an unfinished operation involve this path, a folder above it,
    /// or something inside it?
    pub async fn has_pending_op(&self, mount_id: u32, path: &str) -> Result<bool> {
        Ok(self.pending_remote_ops(mount_id, usize::MAX >> 1).await?
            .iter().any(|o| o.touches(path)))
    }

    /// Mark a renamed file, or files in a renamed folder, for upload.
    /// Used when the cloud turned out not to have the original.
    pub async fn mark_dirty_at(&self, mount_id: u32, path: &str) -> Result<Vec<Inode>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "UPDATE file_index SET status='dirty', etag=NULL
             WHERE mount_id=?1 AND kind='file' AND status='cached' AND cache_path IS NOT NULL
               AND (remote_path=?2 OR substr(remote_path,1,length(?2)+1)=?2||'/')
             RETURNING inode",
        )?;
        let v = stmt.query_map(params![mount_id, path], |r| r.get::<_, i64>(0).map(|i| i as u64))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    /// Another row whose local copy is stored at this path, if any.
    pub async fn cache_path_owner(&self, mount_id: u32, path: &Path) -> Result<Option<Inode>> {
        let conn = self.conn.lock().await;
        conn.query_row(
            "SELECT inode FROM file_index WHERE mount_id=?1 AND cache_path=?2 LIMIT 1",
            params![mount_id, path.to_str()], |r| r.get::<_, i64>(0).map(|i| i as u64),
        ).optional().map_err(Into::into)
    }

    /// Record which cloud version a not yet uploaded file is meant to
    /// replace, so its upload can still notice someone else's change.
    pub async fn set_base_etag(&self, mount_id: u32, path: &str, etag: Option<&str>) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index SET etag=?3 WHERE mount_id=?1 AND remote_path=?2 AND status='dirty'",
            params![mount_id, path, etag],
        )?;
        Ok(())
    }

    /// Set the time of our last change on every row (for tests).
    #[doc(hidden)]
    pub async fn touch_local_change_at(&self, mount_id: u32, at: i64) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute("UPDATE file_index SET local_change_at=?2 WHERE mount_id=?1", params![mount_id, at])?;
        Ok(())
    }

    /// List the folder containing this path again when it is next opened.
    pub async fn relist_parent(&self, mount_id: u32, path: &str) -> Result<()> {
        let parent = path.rsplit_once('/').map_or("/", |(dir, _)| dir);
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index SET dir_listed=NULL WHERE mount_id=?1 AND kind='dir' AND remote_path=?2",
            params![mount_id, parent],
        )?;
        Ok(())
    }

    /// Record that we just changed something at this path in the cloud.
    pub async fn touch_local_change(&self, mount_id: u32, path: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index SET local_change_at=unixepoch()
             WHERE mount_id=?1 AND (remote_path=?2 OR substr(remote_path,1,length(?2)+1)=?2||'/')",
            params![mount_id, path],
        )?;
        Ok(())
    }

    /// Rename a folder: its own row and the paths of everything inside.
    /// `cache_dirs` is the (old, new) cache folder if it moved on disk.
    pub async fn rename_dir(
        &self, mount_id: u32, inode: Inode, new_parent: Inode, new_name: &str,
        old_remote: &str, new_remote: &str, cache_dirs: Option<(&Path, &Path)>,
    ) -> Result<()> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        clear_name(&tx, inode, new_parent, new_name)?;
        tx.execute(
            "UPDATE file_index SET parent_inode=?1, name=?2, remote_path=?3, local_change_at=unixepoch()
             WHERE inode=?4",
            params![new_parent as i64, new_name, new_remote, inode as i64],
        )?;
        if let Some((from, to)) = cache_dirs {
            tx.execute(
                "UPDATE file_index SET cache_path = ?3 || substr(cache_path, length(?2)+1)
                 WHERE mount_id=?1 AND substr(cache_path,1,length(?2)+1)=?2||'/'",
                params![mount_id, from.to_str(), to.to_str()],
            )?;
        }
        tx.execute(
            "UPDATE file_index SET remote_path = ?3 || substr(remote_path, length(?2)+1),
                                   local_change_at=unixepoch()
             WHERE mount_id=?1 AND substr(remote_path,1,length(?2)+1)=?2||'/'",
            params![mount_id, old_remote, new_remote],
        )?;
        tx.commit()?;
        Ok(())
    }


    pub async fn set_evicted(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index
             SET status='remote', cache_path=NULL, cache_size=NULL, cache_mtime=NULL
             WHERE inode = ?1",
            params![inode as i64],
        )?;
        conn.execute(
            "DELETE FROM cache_lru WHERE inode = ?1",
            params![inode as i64],
        )?;
        Ok(())
    }

    /// Revert a `dirty`/`uploading` file row whose cache file has
    /// vanished from disk back to `remote`, so the next open()
    /// re-hydrates from the cloud instead of the upload queue
    /// fatal-erroring on it forever.
    ///
    /// Conditional on the row still pointing at `expected_cache_path`:
    /// a concurrent FUSE rename may have moved the cache file and
    /// updated the row, in which case the content is NOT lost and the
    /// row must be left alone. Returns whether the row was reverted.
    pub async fn revert_dirty_with_missing_cache(
        &self, inode: Inode, expected_cache_path: &Path,
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "UPDATE file_index
             SET status='remote', cache_path=NULL, cache_size=NULL, cache_mtime=NULL
             WHERE inode = ?1
               AND kind = 'file'
               AND status IN ('dirty','uploading')
               AND cache_path = ?2",
            params![inode as i64, expected_cache_path.to_string_lossy()],
        )?;
        if n > 0 {
            conn.execute(
                "DELETE FROM cache_lru WHERE inode = ?1",
                params![inode as i64],
            )?;
        }
        Ok(n > 0)
    }

    pub async fn touch_lru(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO cache_lru (inode, last_access) VALUES (?1, unixepoch())
             ON CONFLICT(inode) DO UPDATE SET last_access=unixepoch()",
            params![inode as i64],
        )?;
        Ok(())
    }

    pub async fn mark_dir_listed(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index SET dir_listed = unixepoch() WHERE inode = ?1",
            params![inode as i64],
        )?;
        Ok(())
    }

    /// Mark all directories in the given mount as listed.
    /// Safe to call after a full `list_recursive("/")` poll, since the
    /// complete tree is present in the DB. Returns the number of
    /// directories marked.
    pub async fn batch_mark_dirs_listed(&self, mount_id: u32) -> Result<u64> {
        let conn = self.conn.lock().await;
        let changed = conn.execute(
            "UPDATE file_index SET dir_listed = unixepoch() \
             WHERE mount_id = ?1 AND kind = 'dir' AND dir_listed IS NULL",
            params![mount_id],
        )?;
        Ok(changed as u64)
    }

    // ── Sync queue ────────────────────────────────────────────────────────────

    pub async fn enqueue_upload(
        &self,
        inode:       Inode,
        mount_id:    u32,
        remote_path: &str,
        known_etag:  Option<&str>,
        priority:    i32,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO sync_queue (inode, mount_id, op, remote_path, known_etag, priority)
             VALUES (?1, ?2, 'upload', ?3, ?4, ?5)
             ON CONFLICT DO NOTHING",
            params![inode as i64, mount_id, remote_path, known_etag, priority],
        )?;
        Ok(())
    }

    pub async fn dequeue_next_upload(&self, mount_id: u32) -> Result<Option<SyncQueueJob>> {
        let conn = self.conn.lock().await;
        let job = conn.query_row(
            "SELECT q.id, q.inode, q.op, q.remote_path, q.remote_dest,
                    q.known_etag, q.priority, q.attempt, f.cache_path
             FROM sync_queue q
             JOIN file_index f ON f.inode = q.inode
             WHERE q.mount_id = ?1
               AND q.op = 'upload'
               AND q.next_attempt <= unixepoch()
             ORDER BY q.priority DESC, q.created_at ASC
             LIMIT 1",
            params![mount_id],
            |r| Ok(SyncQueueJob {
                id:          r.get(0)?,
                inode:       r.get::<_, i64>(1)? as u64,
                op:          r.get(2)?,
                remote_path: r.get(3)?,
                remote_dest: r.get(4)?,
                known_etag:  r.get(5)?,
                priority:    r.get(6)?,
                attempt:     r.get(7)?,
                cache_path:  r.get::<_, Option<String>>(8)?
                               .map(PathBuf::from),
            }),
        ).optional()?;
        Ok(job)
    }

    pub async fn complete_queue_job(&self, job_id: i64) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute("DELETE FROM sync_queue WHERE id = ?1", params![job_id])?;
        Ok(())
    }

    pub async fn fail_queue_job(
        &self,
        job_id:    i64,
        error_msg: &str,
        backoff_s: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE sync_queue
             SET attempt=attempt+1,
                 error_msg=?1,
                 next_attempt=unixepoch()+?2
             WHERE id=?3",
            params![error_msg, backoff_s as i64, job_id],
        )?;
        Ok(())
    }

    // ── Cache LRU ─────────────────────────────────────────────────────────────

    pub async fn total_cache_bytes(&self, mount_id: u32) -> Result<u64> {
        let conn = self.conn.lock().await;
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(cache_size), 0) FROM file_index
             WHERE mount_id=?1 AND cache_size IS NOT NULL",
            params![mount_id],
            |r| r.get(0),
        )?;
        Ok(total as u64)
    }

    /// All `cache_path` values currently recorded for this mount. Used by
    /// the startup orphan reconciler to compare against what's actually
    /// on disk: anything on disk that isn't in this set has no DB row to
    /// reach it, can never be evicted, and is leaking disk space.
    pub async fn all_cache_paths(&self, mount_id: u32) -> Result<HashSet<PathBuf>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT cache_path FROM file_index
             WHERE mount_id = ?1 AND cache_path IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![mount_id], |r| {
            r.get::<_, String>(0).map(PathBuf::from)
        })?;
        let mut set = HashSet::new();
        for r in rows { set.insert(r?); }
        Ok(set)
    }

    pub async fn lru_eviction_candidates(
        &self,
        mount_id: u32,
        limit:    usize,
    ) -> Result<Vec<EvictionCandidate>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT f.inode, f.cache_path, f.cache_size
             FROM file_index f
             JOIN cache_lru l ON l.inode = f.inode
             WHERE f.mount_id = ?1
               AND f.kind = 'file'
               AND f.status IN ('cached','stale')
               AND f.cache_path IS NOT NULL
               AND l.pinned = 0
             ORDER BY l.last_access ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![mount_id, limit as i64], |r| {
            Ok(EvictionCandidate {
                inode:      r.get::<_, i64>(0)? as u64,
                cache_path: r.get::<_, String>(1).map(PathBuf::from)?,
                cache_size: r.get::<_, i64>(2)? as u64,
            })
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ── Cache clear (operator recovery) ───────────────────────────────────────

    /// Mass-revert cached/stale rows for a mount back to `remote`, returning
    /// the cache file paths that were detached so the caller can unlink them
    /// from disk. Designed for `stratosync cache clear` — a recovery escape
    /// hatch when things drift out of sync.
    ///
    /// Always preserved (never touched here) regardless of options:
    /// - rows with `status IN ('dirty','uploading')` — unsynced local work
    /// - rows with `status='conflict'` — managed via `stratosync conflicts`
    /// - rows with `status='hydrating'` — an in-flight download; only safe
    ///   to clear with the daemon stopped, in which case startup recovery
    ///   resets these to `remote` already
    /// - directory rows (no cache file to drop)
    ///
    /// Options:
    /// - `include_pinned`: also clear rows whose `cache_lru.pinned = 1`.
    ///   Off by default — pins are an explicit user request to keep a file
    ///   offline-available.
    pub async fn clear_cache_for_mount(
        &self,
        mount_id:       u32,
        include_pinned: bool,
    ) -> Result<CacheClearReport> {
        let conn = self.conn.lock().await;

        // Predicate built once and reused for the SELECT and UPDATE so
        // both touch exactly the same set of rows.
        let pin_clause = if include_pinned {
            ""
        } else {
            " AND inode NOT IN (SELECT inode FROM cache_lru WHERE pinned = 1)"
        };
        let select_sql = format!(
            "SELECT inode, cache_path, COALESCE(cache_size, 0) FROM file_index
             WHERE mount_id = ?1
               AND kind = 'file'
               AND status IN ('cached','stale')
               AND cache_path IS NOT NULL
               {pin_clause}"
        );
        let update_sql = format!(
            "UPDATE file_index
             SET status = 'remote', cache_path = NULL, cache_size = NULL,
                 cache_mtime = NULL
             WHERE mount_id = ?1
               AND kind = 'file'
               AND status IN ('cached','stale')
               AND cache_path IS NOT NULL
               {pin_clause}"
        );

        let mut stmt = conn.prepare(&select_sql)?;
        let cleared: Vec<(Inode, PathBuf, u64)> = stmt
            .query_map(params![mount_id], |r| Ok((
                r.get::<_, i64>(0)? as Inode,
                PathBuf::from(r.get::<_, String>(1)?),
                r.get::<_, i64>(2)? as u64,
            )))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        let bytes_freed: u64 = cleared.iter().map(|(_, _, sz)| *sz).sum();
        let cache_paths: Vec<PathBuf> = cleared.iter().map(|(_, p, _)| p.clone()).collect();
        let inodes: Vec<Inode> = cleared.iter().map(|(i, _, _)| *i).collect();

        let updated = conn.execute(&update_sql, params![mount_id])?;

        // Drop LRU rows for cleared inodes so they don't show up as
        // eviction candidates with stale last_access values. Pinned rows
        // are excluded by the predicate above when `include_pinned=false`,
        // so we never touch a pin record we shouldn't.
        for inode in &inodes {
            conn.execute(
                "DELETE FROM cache_lru WHERE inode = ?1",
                params![*inode as i64],
            )?;
        }

        Ok(CacheClearReport {
            files_cleared: updated as u64,
            bytes_freed,
            cache_paths,
        })
    }

    // ── Pinning ───────────────────────────────────────────────────────────────

    /// Pin a file — prevents LRU eviction.
    pub async fn set_pinned(&self, inode: Inode, pinned: bool) -> Result<()> {
        let conn = self.conn.lock().await;
        let val = if pinned { 1i64 } else { 0 };
        conn.execute(
            "INSERT INTO cache_lru (inode, last_access, pinned) VALUES (?1, unixepoch(), ?2)
             ON CONFLICT(inode) DO UPDATE SET pinned = ?2",
            params![inode as i64, val],
        )?;
        Ok(())
    }

    /// Check if a file is pinned.
    pub async fn is_pinned(&self, inode: Inode) -> Result<bool> {
        let conn = self.conn.lock().await;
        let pinned: i64 = conn.query_row(
            "SELECT COALESCE(pinned, 0) FROM cache_lru WHERE inode = ?1",
            params![inode as i64],
            |r| r.get(0),
        ).optional()?.unwrap_or(0);
        Ok(pinned != 0)
    }

    /// Count pinned files for a mount.
    /// Count entries with the given SyncStatus for a mount.
    pub async fn count_by_status(
        &self, mount_id: u32, status: crate::types::SyncStatus,
    ) -> Result<u64> {
        let conn = self.conn.lock().await;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM file_index WHERE mount_id=?1 AND status=?2",
            params![mount_id, status.as_str()],
            |r| r.get(0),
        )?;
        Ok(count as u64)
    }

    /// Count conflict files for a mount: either entries with status=Conflict,
    /// or legacy entries whose filename still contains `.conflict.`.
    pub async fn count_conflicts(&self, mount_id: u32) -> Result<u64> {
        let conn = self.conn.lock().await;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM file_index
             WHERE mount_id=?1 AND (status='conflict' OR name LIKE '%.conflict.%')",
            params![mount_id],
            |r| r.get(0),
        )?;
        Ok(count as u64)
    }

    pub async fn pinned_count(&self, mount_id: u32) -> Result<u64> {
        let conn = self.conn.lock().await;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM cache_lru l
             JOIN file_index f ON l.inode = f.inode
             WHERE f.mount_id = ?1 AND l.pinned = 1",
            params![mount_id],
            |r| r.get(0),
        )?;
        Ok(count as u64)
    }

    /// List all file descendants under a remote path prefix.
    pub async fn list_file_descendants(
        &self, mount_id: u32, remote_path_prefix: &str,
    ) -> Result<Vec<FileEntry>> {
        let conn = self.conn.lock().await;
        let pattern = format!("{}%", remote_path_prefix.trim_end_matches('/').to_owned() + "/");
        let mut stmt = conn.prepare(
            "SELECT inode, mount_id, parent_inode, name, remote_path, kind,
                    size, mtime, etag, status, cache_path, cache_size, dir_listed
             FROM file_index
             WHERE mount_id = ?1 AND remote_path LIKE ?2 AND kind = 'file'
             ORDER BY remote_path ASC",
        )?;
        let rows = stmt.query_map(params![mount_id, pattern], row_to_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ── Recovery on restart ───────────────────────────────────────────────────

    /// Reset all HYDRATING entries back to REMOTE (crash recovery).
    pub async fn reset_hydrating(&self) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "UPDATE file_index SET status='remote', cache_path=NULL, cache_size=NULL
             WHERE status='hydrating'",
            [],
        )?;
        if n > 0 { info!(count = n, "reset hydrating entries after restart"); }
        Ok(n)
    }

    /// Reset all UPLOADING entries back to DIRTY (upload loop crashed).
    pub async fn reset_uploading(&self) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "UPDATE file_index SET status='dirty' WHERE status='uploading'",
            [],
        )?;
        if n > 0 { info!(count = n, "reset uploading entries to dirty"); }
        Ok(n)
    }

    /// Return all entries that were UPLOADING (need retry after restart).
    pub async fn get_pending_uploads(&self, mount_id: u32) -> Result<Vec<FileEntry>> {
        let conn = self.conn.lock().await;
        // Restrict to kind='file' AND cache_path IS NOT NULL: the
        // upload path requires both. The kind filter excludes
        // directories that have no on-disk cache file by definition.
        // The cache_path filter is the read-side companion to the
        // migration-0010 trigger — even if a poisoned row predates
        // the trigger or slips through some future bug, the upload
        // queue physically cannot see it.
        let mut stmt = conn.prepare(
            "SELECT inode, mount_id, parent_inode, name, remote_path, kind,
                    size, mtime, etag, status, cache_path, cache_size, dir_listed
             FROM file_index
             WHERE mount_id = ?1
               AND status IN ('dirty','uploading')
               AND kind = 'file'
               AND cache_path IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![mount_id], row_to_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// One-shot cleanup: any directory rows lingering with
    /// `status IN ('dirty','uploading')` (legacy alpha-era data, or a
    /// setattr edge case) get reset to `cached`. They were never going
    /// to be uploaded — directories don't have cache files — and
    /// leaving them in dirty/uploading state means the upload queue
    /// re-discovers them on every restart and warn-logs each time.
    /// Returns the number of rows reset.
    pub async fn reset_stuck_dirty_directories(&self) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "UPDATE file_index
             SET status = 'cached'
             WHERE kind = 'dir'
               AND status IN ('dirty','uploading')",
            [],
        )?;
        Ok(n)
    }

    /// One-shot cleanup symmetric to `reset_stuck_dirty_directories`,
    /// but for file rows that have `cache_path IS NULL` despite their
    /// status claiming they have unsynced local content.
    ///
    /// This state was reachable before v0.13.0-beta.12 when an app
    /// truncated (or `open(O_TRUNC)`d) a never-hydrated file: the
    /// setattr handler created a cache file on disk but called the
    /// path-less `set_dirty_size`, leaving the DB row pointing
    /// nowhere. Every restart, `get_pending_uploads` returned the row,
    /// `run_upload` failed fatally with "dirty but no cache_path",
    /// the fatal handler set the row back to `dirty`, and a desktop
    /// notification fired — once per row, per restart.
    ///
    /// Reverts to `remote` (not `cached`) so the next open() pulls
    /// the file fresh from the cloud. The local "dirty" payload was
    /// never uploaded anyway — keeping that state would imply a
    /// truncated file that the user never confirmed.
    pub async fn reset_stuck_dirty_files_without_cache_path(&self) -> Result<usize> {
        let conn = self.conn.lock().await;
        // Order matters: the upload-health clear has to run BEFORE the
        // file_index UPDATE — its WHERE clause identifies affected
        // mounts by looking at the poisoned rows themselves, which are
        // about to disappear. Scoped via `mount_id IN (...)` so
        // unrelated mounts with legitimate transient upload errors
        // keep their counters.
        //
        // Why clear all three columns and not just the counter (as
        // `record_upload_success` does): the error message and
        // failure timestamp specifically quote a row that no longer
        // exists, so leaving them around makes the dashboard show
        // "last error: inode 3172: dirty but no cache_path" against
        // a healthy mount forever. The counter on its own already
        // tells the dashboard the mount is fine.
        conn.execute(
            "UPDATE mount_health
             SET consecutive_upload_failures = 0,
                 last_upload_error           = NULL,
                 last_upload_failure_unix    = NULL
             WHERE mount_id IN (
               SELECT DISTINCT mount_id FROM file_index
               WHERE kind = 'file'
                 AND status IN ('dirty','uploading')
                 AND cache_path IS NULL
             )",
            [],
        )?;
        let n = conn.execute(
            "UPDATE file_index
             SET status = 'remote'
             WHERE kind = 'file'
               AND status IN ('dirty','uploading')
               AND cache_path IS NULL",
            [],
        )?;
        Ok(n)
    }

    // ── ID-aware upsert (v0.13 rename-detection) ─────────────────────────────

    /// Upsert a remote file using its backend-stable item ID when present.
    /// This is the rename-aware replacement for `upsert_remote_file_gen`:
    ///
    /// - If `item_id` is `Some(id)` and a row already exists with that ID
    ///   for this mount, update that row in place — same inode, new
    ///   `remote_path`/`parent`/`name`. This is how OneDrive (and any
    ///   other backend with stable IDs) gets rename detection without
    ///   leaving stale rows around.
    /// - If no item-ID match (or `item_id` is `None`), fall back to the
    ///   legacy `(mount_id, remote_path)` match. When an `item_id` is
    ///   supplied and the matched row has none yet, the ID is lazily
    ///   backfilled.
    /// - If neither match, insert a new row with the supplied ID.
    ///
    /// Status handling mirrors `upsert_remote_file_gen`:
    /// `dirty`/`uploading` are preserved; everything else moves to
    /// `stale` so a re-hydration is triggered.
    ///
    /// **Rename target collision**: when an in-place rename would land on
    /// a path another row already holds, that other row is deleted
    /// first. This handles "rename overwrites existing file" cleanly;
    /// the obscure A↔B swap case may still need a poll cycle to settle.
    pub async fn upsert_remote_file_by_id_or_path(
        &self,
        mount_id:        u32,
        parent:          Inode,
        name:            &str,
        remote_path:     &str,
        kind:            FileKind,
        size:            u64,
        mtime:           SystemTime,
        etag:            Option<&str>,
        item_id:         Option<&str>,
        poll_generation: u64,
    ) -> Result<Inode> {
        let mut guard = self.conn.lock().await;
        // All or nothing: dropping it on an error undoes everything.
        let conn = guard.transaction()?;

        // Step 1: try matching by item_id first. This is the rename-
        // detection path.
        let existing_inode_by_id: Option<(Inode, String)> = match item_id {
            Some(id) => conn.query_row(
                "SELECT inode, remote_path FROM file_index
                 WHERE mount_id = ?1 AND remote_item_id = ?2",
                params![mount_id, id],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?)),
            ).optional()?,
            None => None,
        };

        // The cloud version of a waiting conflict moved. Ours stays, with
        // nothing in the cloud; theirs is shown where it is now.
        let existing_inode_by_id = match existing_inode_by_id {
            Some((inode, path)) if path != remote_path && conn.query_row(
                &format!("SELECT {WAITING} FROM file_index WHERE inode=?1"),
                params![inode as i64], |r| r.get(0))? =>
            {
                conn.execute("UPDATE file_index SET remote_item_id=NULL WHERE inode=?1", params![inode as i64])?;
                conn.execute("UPDATE conflicts SET recheck=1 WHERE inode=?1", params![inode as i64])?;
                None
            }
            other => other,
        };

        if let Some((inode, current_path)) = existing_inode_by_id {
            if current_path != remote_path {
                // Someone renamed it onto a path where we have unsaved
                // changes. Those keep the path, and their upload will find
                // the conflict. Forget the old name unless it is unsaved too.
                let unsaved = |path: &str| conn.query_row(
                    "SELECT inode FROM file_index WHERE mount_id=?1 AND remote_path=?2
                       AND status IN ('dirty','uploading','conflict')",
                    params![mount_id, path], |r| r.get::<_, i64>(0).map(|i| i as u64),
                ).optional();
                if unsaved(&current_path)?.is_some() { return Ok(inode); }
                if let Some(ours) = unsaved(remote_path)? {
                    conn.execute(
                        "DELETE FROM file_index WHERE inode=?1
                           AND NOT EXISTS (SELECT 1 FROM file_index c WHERE c.parent_inode=?1)",
                        params![inode as i64],
                    )?;
                    conflicts::cloud_reported(&conn, ours, etag, size, mtime)?;
                    conn.commit()?;
                    return Ok(ours);
                }
                if in_subtree(&conn, inode, parent)? { return Err(BadChange.into()); }
                let holder = conn.query_row(
                    "SELECT inode, kind FROM file_index WHERE mount_id=?1 AND remote_path=?2 AND inode != ?3",
                    params![mount_id, remote_path, inode as i64],
                    |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?)),
                ).optional()?;
                if let Some((holder, holder_kind)) = holder {
                    // `a/b` can take the place of `a`: get it out of there.
                    conn.execute("UPDATE file_index SET parent_inode=NULL WHERE inode=?1", params![inode as i64])?;
                    // What it replaced. Only unsaved files in there matter.
                    let rows = subtree(&conn, holder)?;
                    let kept = !delete_rows(&conn, rows)?.iter().any(|r| r.0 == holder);
                    if kept && (kind != FileKind::Directory || holder_kind != kind.as_str()) {
                        // A folder with unsaved files in it: it stays.
                        // If the newcomer has some as well, touch neither.
                        let rows = subtree(&conn, inode)?;
                        if !delete_rows(&conn, rows)?.iter().any(|r| r.0 == inode) { return Err(BadChange.into()); }
                        conn.commit()?;
                        return Ok(holder);
                    }
                    if kept { merge_folder(&conn, holder, inode)?; }
                    // Show whatever we just forgot when it is next opened.
                    conn.execute("UPDATE file_index SET dir_listed=NULL WHERE inode=?1", params![inode as i64])?;
                }
                conn.execute("UPDATE file_index SET remote_path=?2 WHERE inode=?1", params![inode as i64, remote_path])?;
                // The cloud reports a renamed folder, not what is inside.
                move_paths(&conn, mount_id, &current_path, remote_path)?;
            }
            let updated = conn.execute(
                "UPDATE file_index SET
                     parent_inode    = ?1,
                     name            = ?2,
                     remote_path     = ?3,
                     kind            = ?4,
                     size  = CASE WHEN status IN ('dirty','uploading','conflict') THEN size  ELSE ?5 END,
                     mtime = CASE WHEN status IN ('dirty','uploading','conflict') THEN mtime ELSE ?6 END,
                     etag  = CASE WHEN status IN ('dirty','uploading','conflict') THEN etag  ELSE ?7 END,
                     poll_generation = ?8,
                     status          = CASE
                         WHEN status IN ('dirty','uploading','conflict','hydrating') THEN status
                         WHEN status = 'cached' AND (etag IS ?7
                              OR (size = ?5 AND mtime = ?6 AND length(etag) != length(?7))) THEN status
                         ELSE 'stale'
                     END
                 WHERE inode = ?9",
                params![
                    parent as i64, name, remote_path,
                    kind.as_str(), size as i64, to_unix(mtime), etag,
                    poll_generation as i64, inode as i64,
                ],
            )?;
            anyhow::ensure!(updated == 1, "{remote_path}: row {inode} vanished while it was being moved");
            conflicts::cloud_reported(&conn, inode, etag, size, mtime)?;
            conn.commit()?;
            return Ok(inode);
        }

        // Step 2: no item-ID match. Upsert by path, the legacy way,
        // but also carry the item_id through (NULL stays NULL; provided
        // IDs lazily backfill onto the existing row).
        conn.execute(
            "INSERT INTO file_index
               (mount_id, parent_inode, name, remote_path, kind, size, mtime,
                etag, status, poll_generation, remote_item_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'remote', ?9, ?10)
             ON CONFLICT(mount_id, remote_path) DO UPDATE SET
               parent_inode    = excluded.parent_inode,
               name            = excluded.name,
               kind            = excluded.kind,
               size  = CASE WHEN status IN ('dirty','uploading','conflict') THEN size  ELSE excluded.size  END,
               mtime = CASE WHEN status IN ('dirty','uploading','conflict') THEN mtime ELSE excluded.mtime END,
               etag  = CASE WHEN status IN ('dirty','uploading','conflict') THEN etag  ELSE excluded.etag  END,
               poll_generation = excluded.poll_generation,
               remote_item_id  = COALESCE(excluded.remote_item_id,
                                          file_index.remote_item_id), status = CASE
                 WHEN status IN ('dirty','uploading','conflict','hydrating') THEN status
                 WHEN status = 'cached' AND (etag IS excluded.etag
                      OR (size = excluded.size AND mtime = excluded.mtime
                          AND length(etag) != length(excluded.etag))) THEN status
                 ELSE 'stale'
               END",
            params![
                mount_id, parent, name, remote_path,
                kind.as_str(), size as i64, to_unix(mtime), etag,
                poll_generation as i64, item_id,
            ],
        )?;

        let inode: Inode = conn.query_row(
            "SELECT inode FROM file_index WHERE mount_id=?1 AND remote_path=?2",
            params![mount_id, remote_path],
            |r| r.get::<_, i64>(0),
        ).map(|i| i as u64)?;
        conflicts::cloud_reported(&conn, inode, etag, size, mtime)?;
        conn.commit()?;

        Ok(inode)
    }

    /// Read just the `remote_item_id` column for an inode. Used by the
    /// self-heal log enrichment to distinguish "pruning a legacy row
    /// (expected, taper-down signal)" from "pruning a row that already
    /// had an ID (unexpected — suggests a delta event was missed by
    /// the id-aware upsert path)." Cheaper than a full `get_by_inode`
    /// since the daemon already has the entry it needs.
    pub async fn get_item_id(&self, inode: Inode) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        let id: Option<Option<String>> = conn.query_row(
            "SELECT remote_item_id FROM file_index WHERE inode = ?1",
            params![inode as i64],
            |r| r.get(0),
        ).optional()?;
        Ok(id.flatten())
    }

    /// Set `remote_item_id` only when the existing value is NULL. Used
    /// by the lazy-backfill path in `do_hydrate`'s self-heal: when a
    /// stat() succeeds for a row that doesn't yet have an item_id, we
    /// can safely fill it in from the stat result. The IS NULL guard
    /// ensures we never overwrite a previously-known ID with whatever
    /// stat returned (which could differ if the row just got renamed
    /// — though in that case the item-ID-aware upsert would have
    /// detected the rename already).
    pub async fn set_item_id_if_absent(
        &self, inode: Inode, item_id: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "UPDATE file_index
             SET remote_item_id = ?2
             WHERE inode = ?1 AND remote_item_id IS NULL",
            params![inode as i64, item_id],
        )?;
        Ok(n > 0)
    }

    // ── Mount health (hydration) ─────────────────────────────────────────────

    /// Increment the failure counter and stash the latest error / timestamp.
    /// Idempotent on first call (upsert) so callers don't have to seed a row.
    pub async fn record_hydration_failure(
        &self, mount_id: u32, error: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO mount_health
                 (mount_id, consecutive_hydration_failures,
                  last_hydration_error, last_hydration_failure_unix)
             VALUES (?1, 1, ?2, unixepoch())
             ON CONFLICT(mount_id) DO UPDATE SET
                 consecutive_hydration_failures =
                     consecutive_hydration_failures + 1,
                 last_hydration_error        = excluded.last_hydration_error,
                 last_hydration_failure_unix = excluded.last_hydration_failure_unix",
            params![mount_id, error],
        )?;
        Ok(())
    }

    /// Reset the failure counter on a successful hydration. Leaves the
    /// `last_hydration_*` columns intact so the dashboard can show "last
    /// failure was N minutes ago, healthy now."
    pub async fn record_hydration_success(&self, mount_id: u32) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO mount_health (mount_id, consecutive_hydration_failures)
             VALUES (?1, 0)
             ON CONFLICT(mount_id) DO UPDATE SET
                 consecutive_hydration_failures = 0",
            params![mount_id],
        )?;
        Ok(())
    }

    pub async fn get_mount_health(&self, mount_id: u32) -> Result<MountHealth> {
        let conn = self.conn.lock().await;
        let row = conn.query_row(
            "SELECT consecutive_hydration_failures,
                    last_hydration_error,
                    last_hydration_failure_unix,
                    consecutive_upload_failures,
                    last_upload_error,
                    last_upload_failure_unix
             FROM mount_health WHERE mount_id = ?1",
            params![mount_id],
            |r| Ok(MountHealth {
                consecutive_hydration_failures: r.get::<_, i64>(0)? as u32,
                last_hydration_error:           r.get(1)?,
                last_hydration_failure_unix:    r.get(2)?,
                consecutive_upload_failures:    r.get::<_, i64>(3)? as u32,
                last_upload_error:              r.get(4)?,
                last_upload_failure_unix:       r.get(5)?,
            }),
        ).optional()?;
        Ok(row.unwrap_or_default())
    }

    // ── Mount health (upload) ─────────────────────────────────────────────────
    //
    // Direct twin of the hydration helpers above. Same upsert pattern,
    // same "leave last_* intact on success so the dashboard can show
    // recovered-after-N-failures" semantics. Kept as separate columns
    // and separate methods rather than a generic "direction" enum
    // because (a) the SQL is short, (b) the IPC/metric names are
    // direction-specific, and (c) upload and hydration paths fail in
    // different code with different concurrency stories — coupling
    // them into one generic API would be a refactor for refactor's
    // sake.

    pub async fn record_upload_failure(
        &self, mount_id: u32, error: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO mount_health
                 (mount_id, consecutive_upload_failures,
                  last_upload_error, last_upload_failure_unix)
             VALUES (?1, 1, ?2, unixepoch())
             ON CONFLICT(mount_id) DO UPDATE SET
                 consecutive_upload_failures =
                     consecutive_upload_failures + 1,
                 last_upload_error        = excluded.last_upload_error,
                 last_upload_failure_unix = excluded.last_upload_failure_unix",
            params![mount_id, error],
        )?;
        Ok(())
    }

    pub async fn record_upload_success(&self, mount_id: u32) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO mount_health (mount_id, consecutive_upload_failures)
             VALUES (?1, 0)
             ON CONFLICT(mount_id) DO UPDATE SET
                 consecutive_upload_failures = 0",
            params![mount_id],
        )?;
        Ok(())
    }
}

// ── Data structures ───────────────────────────────────────────────────────────

pub struct NewFileEntry {
    pub mount_id:    u32,
    pub parent:      Inode,
    pub name:        String,
    pub remote_path: String,
    pub kind:        FileKind,
    pub size:        u64,
    pub mtime:       SystemTime,
    pub etag:        Option<String>,
    pub status:      SyncStatus,
    pub cache_path:  Option<PathBuf>,
    pub cache_size:  Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MountHealth {
    pub consecutive_hydration_failures: u32,
    pub last_hydration_error:           Option<String>,
    pub last_hydration_failure_unix:    Option<i64>,
    pub consecutive_upload_failures:    u32,
    pub last_upload_error:              Option<String>,
    pub last_upload_failure_unix:       Option<i64>,
}

/// The two steps the poller takes for a deletion event, for tests.
/// Before `inode` is renamed to this name. The caller has already removed what
/// it replaces, but the poller may have listed that again since. Rows with
/// content of their own stay, and make the rename fail.
fn clear_name(conn: &rusqlite::Connection, inode: Inode, parent: Inode, name: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM file_index WHERE parent_inode=?1 AND name=?2 AND inode<>?3 AND cache_path IS NULL
            AND kind=(SELECT kind FROM file_index WHERE inode=?3)
            AND NOT EXISTS (SELECT 1 FROM file_index c WHERE c.parent_inode=file_index.inode)",
        params![parent as i64, name, inode as i64],
    )?;
    Ok(())
}

#[cfg(test)]
impl StateDb {
    async fn delete_remote(&self, mount: u32, path: &str, id: Option<&str>) -> Result<Option<(Inode, Option<PathBuf>)>> {
        let Some(row) = self.find_deleted_remote(mount, path, id).await? else { return Ok(None) };
        Ok(self.remove_remote_tree(row.inode).await?.pop().map(|(i, _, c)| (i, c)))
    }
    async fn delete_remote_entry_by_path(&self, mount: u32, path: &str) -> Result<Option<(Inode, Option<PathBuf>)>> {
        self.delete_remote(mount, path, None).await
    }
    async fn delete_remote_entry_by_item_id(&self, mount: u32, id: &str) -> Result<Option<(Inode, Option<PathBuf>)>> {
        self.delete_remote(mount, "", Some(id)).await
    }
}

/// Inode, cloud path and local copy of a row that was removed.
pub type RemovedRow = (Inode, String, Option<PathBuf>);

pub struct DeletedRemote {
    pub inode:           Inode,
    pub path:            String,
    pub is_dir:          bool,
    pub local_change_at: i64,
    /// Found by its item id, not just by path.
    pub by_id:           bool,
}

struct TreeRow { inode: Inode, parent: Inode, path: String, cache: Option<PathBuf>, keep: bool }

fn tree_row(r: &rusqlite::Row) -> rusqlite::Result<TreeRow> {
    Ok(TreeRow {
        inode: r.get::<_, i64>(0)? as u64, parent: r.get::<_, Option<i64>>(1)?.unwrap_or(0) as u64,
        path: r.get(2)?, cache: r.get::<_, Option<String>>(3)?.map(PathBuf::from), keep: r.get(4)?,
    })
}

/// A reported change that contradicts what we have, like a folder moved into
/// itself (possible when changes arrive out of order).
#[derive(Debug, thiserror::Error)]
#[error("change can't be applied to the local index")]
struct BadChange;

/// True if the change itself is the problem, so that trying it again can't
/// help. Not for trouble with the database, such as a full disk.
pub fn is_bad_change(e: &anyhow::Error) -> bool {
    e.is::<BadChange>() || e.downcast_ref::<rusqlite::Error>()
        .is_some_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation))
}

/// A row and everything inside it. Unsaved files are marked `keep`.
fn subtree(conn: &Connection, inode: Inode) -> Result<Vec<TreeRow>> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE sub(inode) AS (
             SELECT ?1 UNION SELECT f.inode FROM file_index f JOIN sub ON f.parent_inode = sub.inode)
         SELECT f.inode, f.parent_inode, f.remote_path, f.cache_path,
                f.status IN ('dirty','uploading','conflict')
         FROM sub JOIN file_index f ON f.inode = sub.inode",
    )?;
    let rows = stmt.query_map(params![inode as i64], tree_row)?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn in_subtree(conn: &Connection, top: Inode, inode: Inode) -> Result<bool> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE up(inode) AS (
             SELECT ?1 UNION SELECT f.parent_inode FROM file_index f JOIN up ON f.inode = up.inode)
         SELECT 1 FROM up WHERE inode = ?2",
    )?;
    Ok(stmt.exists(params![inode as i64, top as i64])?)
}

/// Move what is left in folder `from` into folder `into`, then remove `from`.
/// Everything in `from` is unsaved, or a folder leading to something unsaved.
fn merge_folder(conn: &Connection, from: Inode, into: Inode) -> Result<()> {
    type Child = (Inode, String, String, String, bool);
    let child = |r: &rusqlite::Row| -> rusqlite::Result<Child> {
        Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    };
    const COLS: &str = "SELECT inode, name, remote_path, kind, status IN ('dirty','uploading','conflict') FROM file_index";
    let children = conn.prepare(&format!("{COLS} WHERE parent_inode=?1 AND inode != ?1"))?
        .query_map(params![from as i64], child)?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (inode, name, path, kind, _) in children {
        let twin = conn.query_row(
            &format!("{COLS} WHERE parent_inode=?1 AND name=?2"), params![into as i64, name], child,
        ).optional()?;
        let (mut name, mut path) = (name, path);
        if let Some((twin, _, _, twin_kind, unsaved)) = twin {
            if kind == "dir" && twin_kind == "dir" {
                merge_folder(conn, inode, twin)?;
                continue;
            }
            if twin_kind == "dir" || unsaved {
                // Two different unsaved things: keep both.
                if kind == "dir" { return Err(BadChange.into()); }
                let suffix = format!(".unsaved-{inode}");
                name.push_str(&suffix);
                path.push_str(&suffix);
            } else {
                conn.execute("DELETE FROM file_index WHERE inode=?1", params![twin as i64])?;
            }
        }
        conn.execute("UPDATE file_index SET parent_inode=?2, name=?3, remote_path=?4 WHERE inode=?1",
            params![inode as i64, into as i64, name, path])?;
    }
    conn.execute("DELETE FROM file_index WHERE inode=?1", params![from as i64])?;
    Ok(())
}

/// Update the cloud paths inside a folder that moved from `old` to `new`.
fn move_paths(conn: &Connection, mount_id: u32, old: &str, new: &str) -> Result<()> {
    let inside = conn.prepare(
        "SELECT inode, ?3 || substr(remote_path, length(?2)+1) FROM file_index
         WHERE mount_id=?1 AND substr(remote_path,1,length(?2)+1)=?2||'/'
         ORDER BY length(remote_path)",
    )?.query_map(params![mount_id, old, new], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (inode, path) in inside {
        // Left over from a row whose parent we didn't know; not if unsaved.
        conn.execute(
            "DELETE FROM file_index WHERE mount_id=?1 AND remote_path=?2 AND inode != ?3 AND kind='file'
               AND status NOT IN ('dirty','uploading','conflict')",
            params![mount_id, path, inode],
        )?;
        conn.execute("UPDATE file_index SET remote_path=?2 WHERE inode=?1", params![inode, path])?;
    }
    Ok(())
}

fn delete_unless_needed(conn: &mut Connection, rows: Vec<TreeRow>) -> Result<Vec<RemovedRow>> {
    let tx = conn.transaction()?;
    let gone = delete_rows(&tx, rows)?;
    tx.commit()?;
    Ok(gone)
}

/// Delete all rows not marked `keep`, except folders that contain a kept
/// one: rows refer to their parent, so removing it first is an error.
/// Call inside a transaction.
fn delete_rows(tx: &Connection, rows: Vec<TreeRow>) -> Result<Vec<RemovedRow>> {
    let parent: std::collections::HashMap<Inode, Inode> = rows.iter().map(|r| (r.inode, r.parent)).collect();
    let mut needed = std::collections::HashSet::new();
    for r in rows.iter().filter(|r| r.keep) {
        let mut at = Some(r.inode);
        while let Some(i) = at.filter(|i| needed.insert(*i)) { at = parent.get(&i).copied(); }
    }
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
    let mut gone = Vec::new();
    for r in rows {
        if needed.contains(&r.inode) { continue; }
        tx.execute("DELETE FROM file_index WHERE inode=?1", params![r.inode as i64])?;
        gone.push((r.inode, r.path, r.cache));
    }
    Ok(gone)
}

/// A folder creation, delete or rename not yet carried out in the cloud.
#[derive(Debug, Clone)]
pub struct RemoteOp {
    pub id:        i64,
    pub op:        String,
    pub path:      String,
    pub dest:      Option<String>,
    pub attempt:   u32,
    /// Seconds until the next attempt is due.
    pub wait_secs: u64,
}

impl RemoteOp {
    /// True if `path` is, contains, or lies inside a path this op involves.
    pub fn touches(&self, path: &str) -> bool {
        paths_overlap(&self.path, path)
            || self.dest.as_deref().is_some_and(|d| paths_overlap(d, path))
    }

    pub fn overlaps(&self, other: &RemoteOp) -> bool {
        self.touches(&other.path) || other.dest.as_deref().is_some_and(|d| self.touches(d))
    }
}

fn paths_overlap(a: &str, b: &str) -> bool {
    let inside = |x: &str, dir: &str| x.strip_prefix(dir).is_some_and(|r| r.is_empty() || r.starts_with('/'));
    inside(a, b) || inside(b, a)
}

#[derive(Debug)]
pub struct SyncQueueJob {
    pub id:          i64,
    pub inode:       Inode,
    pub op:          String,
    pub remote_path: String,
    pub remote_dest: Option<String>,
    pub known_etag:  Option<String>,
    pub priority:    i32,
    pub attempt:     u32,
    pub cache_path:  Option<PathBuf>,
}

impl SyncQueueJob {
    pub fn backoff_secs(&self) -> u64 {
        // Exponential backoff: 5s, 10s, 20s, 40s, ... capped at 600s
        let base: u64 = 5;
        (base * 2u64.pow(self.attempt.min(7))).min(600)
    }
}

#[derive(Debug)]
pub struct EvictionCandidate {
    pub inode:      Inode,
    pub cache_path: PathBuf,
    pub cache_size: u64,
}

/// Result of `clear_cache_for_mount`. `cache_paths` is what the caller
/// must unlink from disk — the DB has already forgotten them.
#[derive(Debug, Default)]
pub struct CacheClearReport {
    pub files_cleared: u64,
    pub bytes_freed:   u64,
    pub cache_paths:   Vec<PathBuf>,
}

/// A single entry in `version_history`.
#[derive(Debug, Clone)]
pub struct VersionEntry {
    pub id:          i64,
    pub inode:       Inode,
    pub mount_id:    u32,
    pub object_hash: String,
    /// Unix timestamp — when the snapshot was captured.
    pub recorded_at: i64,
    pub file_size:   u64,
    pub etag:        Option<String>,
    pub source:      VersionSource,
}

/// Why this version was captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSource {
    /// Local cache content snapshotted before the poller invalidated it
    /// to apply a remote change.
    BeforePoll,
    /// Content captured immediately after a successful upload.
    AfterUpload,
    /// Reserved for future user-driven snapshots.
    Manual,
}

impl VersionSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BeforePoll  => "before_poll",
            Self::AfterUpload => "after_upload",
            Self::Manual      => "manual",
        }
    }
    pub fn from_db_str(s: &str) -> Self {
        match s {
            "before_poll"  => Self::BeforePoll,
            "after_upload" => Self::AfterUpload,
            _              => Self::Manual,
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn to_unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs() as i64
}

fn from_unix(secs: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

fn bad_value(col: usize, what: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        col, rusqlite::types::Type::Text, format!("unknown {what} {value:?}").into())
}

/// Guessing a status could throw away unsaved work.
fn parse_status(s: &str, col: usize) -> rusqlite::Result<SyncStatus> {
    SyncStatus::from_db_str(s).ok_or_else(|| bad_value(col, "status", s))
}

fn row_to_entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    let kind_str: String = r.get(5)?;
    let kind = match kind_str.as_str() {
        "dir"     => FileKind::Directory,
        "symlink" => FileKind::Symlink,
        "file"    => FileKind::File,
        _ => return Err(bad_value(5, "file kind", &kind_str)),
    };

    let status_str: String = r.get(9)?;
    let status = parse_status(&status_str, 9)?;

    Ok(FileEntry {
        inode:      r.get::<_, i64>(0)? as u64,
        mount_id:   r.get::<_, i32>(1)? as u32,
        parent:     r.get::<_, Option<i64>>(2)?.unwrap_or(0) as u64,
        name:       r.get(3)?,
        remote_path: r.get(4)?,
        kind,
        size:       r.get::<_, i64>(6)? as u64,
        mtime:      from_unix(r.get(7)?),
        etag:       r.get(8)?,
        status,
        cache_path: r.get::<_, Option<String>>(10)?.map(PathBuf::from),
        cache_size: r.get::<_, Option<i64>>(11)?.map(|s| s as u64),
        dir_listed: r.get::<_, Option<i64>>(12)?.map(from_unix),
    })
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::File      => "file",
            FileKind::Directory => "dir",
            FileKind::Symlink   => "symlink",
        }
    }
}

// ── Migrations ────────────────────────────────────────────────────────────────

const MIGRATIONS: &[(&str, &str)] = &[
    ("0001", include_str!("migrations/0001_initial.sql")),
    ("0002", include_str!("migrations/0002_delete_tombstones.sql")),
    ("0003", include_str!("migrations/0003_poll_generation.sql")),
    ("0004", include_str!("migrations/0004_base_versions.sql")),
    ("0005", include_str!("migrations/0005_version_history.sql")),
    ("0006", include_str!("migrations/0006_dedupe_file_index.sql")),
    ("0007", include_str!("migrations/0007_mount_health.sql")),
    ("0008", include_str!("migrations/0008_remote_item_id.sql")),
    ("0009", include_str!("migrations/0009_mount_health_upload.sql")),
    ("0010", include_str!("migrations/0010_file_cache_path_invariant.sql")),
    ("0011", include_str!("migrations/0011_clear_stale_upload_health.sql")),
    ("0012", include_str!("migrations/0012_local_change_at.sql")),
    ("0013", include_str!("migrations/0013_full_listing_due.sql")),
    ("0014", include_str!("migrations/0014_repair_paths.sql")),
    ("0015", include_str!("migrations/0015_item_id_prefix.sql")),
    ("0016", include_str!("migrations/0016_conflicts.sql")),
];

fn run_migrations(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version     TEXT PRIMARY KEY,
            applied_at  INTEGER NOT NULL DEFAULT (unixepoch()),
            description TEXT
        )",
    )?;

    for (version, sql) in MIGRATIONS {
        let already_run: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM schema_migrations WHERE version = ?1",
            params![version],
            |r| r.get(0),
        )?;

        if !already_run {
            debug!(version, "applying migration");
            conn.execute_batch(sql)?;
            conn.execute(
                "INSERT INTO schema_migrations (version) VALUES (?1)",
                params![version],
            )?;
            info!(version, "migration applied");
        }
    }

    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    /// beta.28 stored OneDrive ids as rclone writes them, `drive#item`.
    #[tokio::test]
    async fn drive_prefixes_are_removed_from_item_ids() {
        for prefixed in [true, false] {
            let (db, mid, root) = setup_db_with_mount().await;
            let mut rows = vec![];
            // `b` was renamed from `a` and reported under its short id since.
            let ids = if prefixed { ["D#D!1", "D!1", "D#D!2"] } else { ["x", "y", "z"] };
            for (name, id) in ["a", "b", "c"].into_iter().zip(ids) {
                rows.push(db.upsert_remote_file_by_id_or_path(mid, root, name, name, FileKind::File, 1,
                    SystemTime::now(), None, Some(id), 0).await.unwrap());
            }
            db.set_full_listing_due(mid, false).await.unwrap();
            db.conn.lock().await.execute("DELETE FROM schema_migrations WHERE version='0015'", []).unwrap();
            db.migrate().await.unwrap();
            let mut got = vec![];
            for i in rows { got.push(db.get_item_id(i).await.unwrap()); }
            let want = if prefixed { [None, Some("D!1"), Some("D!2")] } else { [Some("x"), Some("y"), Some("z")] };
            assert_eq!(got, want.map(|w| w.map(str::to_owned)));
            // Changes may have been missed meanwhile. Not on other mounts:
            // listing a huge drive takes an hour.
            assert_eq!(db.full_listing_due(mid).await.unwrap(), prefixed);
        }
    }

    /// An older version renamed a folder but not the paths of what is in it.
    #[tokio::test]
    async fn paths_that_do_not_fit_their_folder_are_repaired() {
        let (db, mid, root) = setup_db_with_mount().await;
        let add = |parent, name: &str, path: &str, kind, status| {
            let row = NewFileEntry {
                mount_id: mid, parent, name: name.into(), remote_path: path.into(), kind, size: 1,
                mtime: SystemTime::now(), etag: None, status, cache_path: None, cache_size: None,
            };
            let db = &db;
            async move { db.insert_file(&row).await.unwrap() }
        };
        use {FileKind::{Directory as D, File as F}, SyncStatus::{Conflict, Remote}};
        let songs = add(root, "Songs", "Songs", D, Remote).await;
        let sub = add(songs, "sub", "songs/sub", D, Remote).await;
        let deep = add(sub, "ünï.mkv", "songs/sub/ünï.mkv", F, Remote).await;
        // Each has the path the other one should have.
        let a = add(songs, "a", "Songs/b", F, Remote).await;
        let b = add(songs, "b", "Songs/a", F, Remote).await;
        let fine = add(root, "fine", "fine", F, Remote).await;
        // Kept under another path on purpose.
        let conflict_path = ".stratosync-conflicts/Songs/c.conflict.1.x";
        let conflict = add(songs, "c.conflict.1.x", conflict_path, F, Conflict).await;

        db.conn.lock().await.execute("DELETE FROM schema_migrations WHERE version='0014'", []).unwrap();
        db.migrate().await.unwrap();
        for (inode, path) in [(root, "/"), (songs, "Songs"), (sub, "Songs/sub"), (deep, "Songs/sub/ünï.mkv"),
                              (a, "Songs/a"), (b, "Songs/b"), (fine, "fine"), (conflict, conflict_path)] {
            assert_eq!(db.get_by_inode(inode).await.unwrap().unwrap().remote_path, path);
        }
    }

    #[tokio::test]
    async fn migration_is_idempotent() {
        let db = StateDb::in_memory().unwrap();
        db.migrate().await.unwrap();
        db.migrate().await.unwrap();  // second run must not fail
    }

    #[tokio::test]
    async fn upsert_and_lookup_file() {
        let db = StateDb::in_memory().unwrap();
        db.migrate().await.unwrap();

        let mount_id = db.upsert_mount(
            "test", "local:/", "/mnt/test",
            "/tmp/cache", 5 * 1024 * 1024 * 1024, 60,
        ).await.unwrap();

        // Insert root directory
        let root_inode = db.insert_root(&NewFileEntry {
            mount_id,
            parent: 0, // ignored by insert_root
            name: "/".into(),
            remote_path: "/".into(),
            kind: FileKind::Directory,
            size: 0,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Remote,
            cache_path: None,
            cache_size: None,
        }).await.unwrap();

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root_inode,
            name:  "test.txt".into(),
            remote_path: "/test.txt".into(),
            kind:  FileKind::File,
            size:  42,
            mtime: SystemTime::now(),
            etag:  Some("abc123".into()),
            status: SyncStatus::Cached,
            cache_path: Some(PathBuf::from("/tmp/cache/test.txt")),
            cache_size: Some(42),
        }).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        assert_eq!(entry.name, "test.txt");
        assert_eq!(entry.status, SyncStatus::Cached);
        assert_eq!(entry.size, 42);

        db.set_status(inode, SyncStatus::Dirty).await.unwrap();
        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        assert_eq!(entry.status, SyncStatus::Dirty);
    }

    // ── Change token tests ───────────────────────────────────────────────

    pub(super) async fn setup_db_with_mount() -> (StateDb, u32, Inode) {
        let db = StateDb::in_memory().unwrap();
        db.migrate().await.unwrap();
        let mount_id = db.upsert_mount(
            "test", "gdrive:/", "/mnt/test",
            "/tmp/cache", 5 * 1024 * 1024 * 1024, 60,
        ).await.unwrap();
        let root = db.insert_root(&NewFileEntry {
            mount_id,
            parent: 0,
            name: "/".into(),
            remote_path: "/".into(),
            kind: FileKind::Directory,
            size: 0,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Remote,
            cache_path: None,
            cache_size: None,
        }).await.unwrap();
        (db, mount_id, root)
    }

    #[tokio::test]
    async fn change_token_round_trip() {
        let (db, mount_id, _) = setup_db_with_mount().await;

        // Initially no token
        assert!(db.get_change_token(mount_id).await.unwrap().is_none());

        // Store a token
        db.set_change_token(mount_id, "page-token-123").await.unwrap();
        assert_eq!(
            db.get_change_token(mount_id).await.unwrap().unwrap(),
            "page-token-123"
        );

        // Overwrite the token
        db.set_change_token(mount_id, "page-token-456").await.unwrap();
        assert_eq!(
            db.get_change_token(mount_id).await.unwrap().unwrap(),
            "page-token-456"
        );
    }

    #[tokio::test]
    async fn change_token_clear() {
        let (db, mount_id, _) = setup_db_with_mount().await;

        db.set_change_token(mount_id, "page-token-123").await.unwrap();
        db.clear_change_token(mount_id).await.unwrap();
        assert!(db.get_change_token(mount_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn change_token_clear_nonexistent() {
        let (db, mount_id, _) = setup_db_with_mount().await;
        // Clearing a nonexistent token should not error
        db.clear_change_token(mount_id).await.unwrap();
    }

    #[tokio::test]
    async fn delete_remote_entry_by_path_existing() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "doc.txt".into(),
            remote_path: "doc.txt".into(),
            kind: FileKind::File,
            size: 100,
            mtime: SystemTime::now(),
            etag: Some("etag1".into()),
            status: SyncStatus::Remote,
            cache_path: None,
            cache_size: None,
        }).await.unwrap();

        let result = db.delete_remote_entry_by_path(mount_id, "doc.txt").await.unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().0, inode);

        // Entry should be gone
        assert!(db.get_by_inode(inode).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_remote_entry_by_path_nonexistent() {
        let (db, mount_id, _) = setup_db_with_mount().await;
        let result = db.delete_remote_entry_by_path(mount_id, "no-such-file.txt").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn delete_remote_entry_by_path_protects_dirty() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "dirty.txt".into(),
            remote_path: "dirty.txt".into(),
            kind: FileKind::File,
            size: 100,
            mtime: SystemTime::now(),
            etag: Some("etag1".into()),
            status: SyncStatus::Dirty,
            cache_path: Some(PathBuf::from("/tmp/cache/dirty.txt")),
            cache_size: Some(100),
        }).await.unwrap();

        // Should NOT delete dirty entries
        let result = db.delete_remote_entry_by_path(mount_id, "dirty.txt").await.unwrap();
        assert!(result.is_none());

        // Entry should still exist
        assert!(db.get_by_inode(inode).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn delete_remote_entry_by_path_protects_uploading() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "uploading.txt".into(),
            remote_path: "uploading.txt".into(),
            kind: FileKind::File,
            size: 100,
            mtime: SystemTime::now(),
            etag: Some("etag1".into()),
            status: SyncStatus::Uploading,
            cache_path: Some(PathBuf::from("/tmp/cache/uploading.txt")),
            cache_size: Some(100),
        }).await.unwrap();

        let result = db.delete_remote_entry_by_path(mount_id, "uploading.txt").await.unwrap();
        assert!(result.is_none());
        assert!(db.get_by_inode(inode).await.unwrap().is_some());
    }

    // ── Base version tests ──────────────────────────────────────────────

    #[tokio::test]
    async fn base_hash_round_trip() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "notes.txt".into(),
            remote_path: "notes.txt".into(),
            kind: FileKind::File,
            size: 100,
            mtime: SystemTime::now(),
            etag: Some("etag1".into()),
            status: SyncStatus::Cached,
            cache_path: Some(PathBuf::from("/tmp/cache/notes.txt")),
            cache_size: Some(100),
        }).await.unwrap();

        // Initially no base
        assert!(db.get_base_hash(inode, mount_id).await.unwrap().is_none());

        // Store a base hash
        db.set_base_hash(inode, mount_id, "abcdef1234567890", 100).await.unwrap();
        assert_eq!(
            db.get_base_hash(inode, mount_id).await.unwrap().unwrap(),
            "abcdef1234567890"
        );

        // Overwrite with new hash
        db.set_base_hash(inode, mount_id, "fedcba0987654321", 200).await.unwrap();
        assert_eq!(
            db.get_base_hash(inode, mount_id).await.unwrap().unwrap(),
            "fedcba0987654321"
        );

        // Remove
        db.remove_base_hash(inode, mount_id).await.unwrap();
        assert!(db.get_base_hash(inode, mount_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_base_hash_nonexistent() {
        let (db, mount_id, _) = setup_db_with_mount().await;
        // Removing a nonexistent base hash should not error
        db.remove_base_hash(999, mount_id).await.unwrap();
    }

    #[tokio::test]
    async fn base_hash_ref_count_tracks_references() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode1 = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "a.txt".into(),
            remote_path: "a.txt".into(),
            kind: FileKind::File,
            size: 50,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Cached,
            cache_path: Some(PathBuf::from("/tmp/cache/a.txt")),
            cache_size: Some(50),
        }).await.unwrap();

        let inode2 = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "b.txt".into(),
            remote_path: "b.txt".into(),
            kind: FileKind::File,
            size: 50,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Cached,
            cache_path: Some(PathBuf::from("/tmp/cache/b.txt")),
            cache_size: Some(50),
        }).await.unwrap();

        let hash = "same_content_hash";
        db.set_base_hash(inode1, mount_id, hash, 50).await.unwrap();
        db.set_base_hash(inode2, mount_id, hash, 50).await.unwrap();
        assert_eq!(db.base_hash_ref_count(hash).await.unwrap(), 2);

        db.remove_base_hash(inode1, mount_id).await.unwrap();
        assert_eq!(db.base_hash_ref_count(hash).await.unwrap(), 1);

        db.remove_base_hash(inode2, mount_id).await.unwrap();
        assert_eq!(db.base_hash_ref_count(hash).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn stale_base_entries_respects_dirty_status() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "dirty.txt".into(),
            remote_path: "dirty.txt".into(),
            kind: FileKind::File,
            size: 50,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Dirty,
            cache_path: Some(PathBuf::from("/tmp/cache/dirty.txt")),
            cache_size: Some(50),
        }).await.unwrap();

        db.set_base_hash(inode, mount_id, "hash123", 50).await.unwrap();

        // Even with max_age_days=0, dirty files should not appear
        let stale = db.stale_base_entries(mount_id, 0, 100).await.unwrap();
        assert!(stale.is_empty(), "dirty files should not be evicted");
    }

    #[tokio::test]
    async fn stale_base_entries_returns_old_cached_entries() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "old.txt".into(),
            remote_path: "old.txt".into(),
            kind: FileKind::File,
            size: 50,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Cached,
            cache_path: Some(PathBuf::from("/tmp/cache/old.txt")),
            cache_size: Some(50),
        }).await.unwrap();

        db.set_base_hash(inode, mount_id, "oldhash", 50).await.unwrap();

        // With max_age_days=0, the entry was just created so updated_at ~= now.
        // It should NOT be returned because updated_at >= now - 0 days.
        // Use a very large max_age_days to confirm it's excluded when fresh.
        let stale = db.stale_base_entries(mount_id, 365, 100).await.unwrap();
        assert!(stale.is_empty(), "fresh entries should not be stale");

        // Manually backdate the updated_at to simulate an old entry
        {
            let conn = db.conn.lock().await;
            conn.execute(
                "UPDATE base_versions SET updated_at = unixepoch() - 100*86400 WHERE inode=?1",
                params![inode as i64],
            ).unwrap();
        }

        let stale = db.stale_base_entries(mount_id, 30, 100).await.unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].0, inode);
        assert_eq!(stale[0].1, "oldhash");
    }

    #[tokio::test]
    async fn base_version_cascade_deletes() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: "del.txt".into(),
            remote_path: "del.txt".into(),
            kind: FileKind::File,
            size: 50,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Remote,
            cache_path: None,
            cache_size: None,
        }).await.unwrap();

        db.set_base_hash(inode, mount_id, "hash_del", 50).await.unwrap();
        assert!(db.get_base_hash(inode, mount_id).await.unwrap().is_some());

        // Deleting the file_index entry should cascade to base_versions
        db.delete_entry(inode).await.unwrap();
        assert!(db.get_base_hash(inode, mount_id).await.unwrap().is_none());
    }

    // ── Version history tests ───────────────────────────────────────────

    async fn make_file(db: &StateDb, mount_id: u32, root: Inode, name: &str) -> Inode {
        // Migration 0010: status=cached requires cache_path. The tests
        // that call this helper only care about the row's existence and
        // not the actual cache_path, so synthesize a placeholder.
        db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: name.into(),
            remote_path: name.into(),
            kind: FileKind::File,
            size: 100,
            mtime: SystemTime::now(),
            etag: Some("e1".into()),
            status: SyncStatus::Cached,
            cache_path: Some(PathBuf::from(format!("/tmp/cache/{name}"))),
            cache_size: Some(100),
        }).await.unwrap()
    }

    #[tokio::test]
    async fn version_history_insert_and_list() {
        let (db, mount_id, root) = setup_db_with_mount().await;
        let inode = make_file(&db, mount_id, root, "doc.txt").await;

        db.insert_version_history(inode, mount_id, "h1", 100, Some("e1"),
            VersionSource::AfterUpload).await.unwrap();
        // Sleep briefly so recorded_at differs (sqlite unixepoch() is 1s
        // resolution; we order by id within the same second).
        db.insert_version_history(inode, mount_id, "h2", 110, Some("e2"),
            VersionSource::BeforePoll).await.unwrap();

        let history = db.list_version_history(inode).await.unwrap();
        assert_eq!(history.len(), 2);
        // Newest first by (recorded_at DESC, id DESC).
        assert_eq!(history[0].object_hash, "h2");
        assert_eq!(history[0].source, VersionSource::BeforePoll);
        assert_eq!(history[1].object_hash, "h1");
        assert_eq!(history[1].source, VersionSource::AfterUpload);
    }

    #[tokio::test]
    async fn version_history_prune_keeps_newest_n() {
        let (db, mount_id, root) = setup_db_with_mount().await;
        let inode = make_file(&db, mount_id, root, "doc.txt").await;

        for i in 0..5 {
            db.insert_version_history(
                inode, mount_id, &format!("h{i}"), 100, None,
                VersionSource::AfterUpload,
            ).await.unwrap();
        }

        // Keep 2 newest, prune the rest. Pruned hashes should come back
        // as orphaned (unique hashes, no other references).
        let orphans = db.prune_version_history(inode, 2).await.unwrap();
        assert_eq!(orphans.len(), 3, "3 oldest should be pruned and orphaned");
        // The orphans are the hashes of the OLDEST entries (h0, h1, h2).
        let mut sorted = orphans.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["h0".to_string(), "h1".to_string(), "h2".to_string()]);

        let remaining = db.list_version_history(inode).await.unwrap();
        assert_eq!(remaining.len(), 2);
    }

    #[tokio::test]
    async fn version_history_prune_skips_blob_referenced_by_base_versions() {
        let (db, mount_id, root) = setup_db_with_mount().await;
        let inode = make_file(&db, mount_id, root, "doc.txt").await;

        // The same hash exists in BOTH version_history (oldest entry)
        // and base_versions. After pruning the version_history row, the
        // blob must NOT be reported as orphaned.
        let shared = "shared_hash";
        db.insert_version_history(
            inode, mount_id, shared, 100, None, VersionSource::AfterUpload,
        ).await.unwrap();
        db.insert_version_history(
            inode, mount_id, "newer_hash", 100, None, VersionSource::AfterUpload,
        ).await.unwrap();
        db.set_base_hash(inode, mount_id, shared, 100).await.unwrap();

        let orphans = db.prune_version_history(inode, 1).await.unwrap();
        assert!(orphans.is_empty(),
            "shared_hash is still referenced by base_versions, must not be reported orphaned");
    }

    #[tokio::test]
    async fn version_history_prune_skips_blob_referenced_by_other_inode() {
        let (db, mount_id, root) = setup_db_with_mount().await;
        let inode1 = make_file(&db, mount_id, root, "a.txt").await;
        let inode2 = make_file(&db, mount_id, root, "b.txt").await;

        let shared = "shared_hash";
        db.insert_version_history(
            inode1, mount_id, shared, 100, None, VersionSource::AfterUpload,
        ).await.unwrap();
        db.insert_version_history(
            inode1, mount_id, "newer", 100, None, VersionSource::AfterUpload,
        ).await.unwrap();
        // inode2 also references shared.
        db.insert_version_history(
            inode2, mount_id, shared, 100, None, VersionSource::AfterUpload,
        ).await.unwrap();

        // Prune inode1 down to 1 → drops the shared entry on inode1, but
        // inode2 still references the blob.
        let orphans = db.prune_version_history(inode1, 1).await.unwrap();
        assert!(orphans.is_empty(),
            "blob is still referenced via another inode's history");
    }

    #[tokio::test]
    async fn version_history_cascades_on_file_delete() {
        let (db, mount_id, root) = setup_db_with_mount().await;
        let inode = make_file(&db, mount_id, root, "doc.txt").await;

        db.insert_version_history(
            inode, mount_id, "h1", 100, None, VersionSource::AfterUpload,
        ).await.unwrap();

        db.delete_entry(inode).await.unwrap();
        assert!(db.list_version_history(inode).await.unwrap().is_empty(),
            "version_history must cascade on file_index delete");
    }

    #[tokio::test]
    async fn version_history_prune_with_keep_zero_drops_everything() {
        let (db, mount_id, root) = setup_db_with_mount().await;
        let inode = make_file(&db, mount_id, root, "doc.txt").await;

        for i in 0..3 {
            db.insert_version_history(
                inode, mount_id, &format!("h{i}"), 100, None, VersionSource::AfterUpload,
            ).await.unwrap();
        }
        let orphans = db.prune_version_history(inode, 0).await.unwrap();
        assert_eq!(orphans.len(), 3);
        assert!(db.list_version_history(inode).await.unwrap().is_empty());
    }

    // ── Mount health ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn mount_health_default_is_healthy() {
        let (db, mount_id, _root) = setup_db_with_mount().await;
        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h, MountHealth::default());
        assert_eq!(h.consecutive_hydration_failures, 0);
        assert!(h.last_hydration_error.is_none());
        assert!(h.last_hydration_failure_unix.is_none());
    }

    #[tokio::test]
    async fn mount_health_failure_increments_and_records_error() {
        let (db, mount_id, _root) = setup_db_with_mount().await;

        db.record_hydration_failure(mount_id, "first oops").await.unwrap();
        db.record_hydration_failure(mount_id, "second oops").await.unwrap();
        db.record_hydration_failure(mount_id, "third oops").await.unwrap();

        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_hydration_failures, 3);
        assert_eq!(h.last_hydration_error.as_deref(), Some("third oops"));
        assert!(h.last_hydration_failure_unix.unwrap() > 0);
    }

    #[tokio::test]
    async fn mount_health_success_resets_counter_but_keeps_last_error() {
        let (db, mount_id, _root) = setup_db_with_mount().await;

        db.record_hydration_failure(mount_id, "blew up").await.unwrap();
        db.record_hydration_failure(mount_id, "blew up again").await.unwrap();
        db.record_hydration_success(mount_id).await.unwrap();

        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_hydration_failures, 0,
            "success must clear consecutive failures");
        // Keep the last error so the dashboard can say "healthy now,
        // last failure was X ago." This intentionally diverges from a
        // pure reset — important for users who want to know there was
        // recent trouble even after recovery.
        assert_eq!(h.last_hydration_error.as_deref(), Some("blew up again"));
        assert!(h.last_hydration_failure_unix.is_some());
    }

    #[tokio::test]
    async fn mount_health_success_on_clean_mount_is_noop() {
        let (db, mount_id, _root) = setup_db_with_mount().await;
        // Should not panic / error if no row exists yet.
        db.record_hydration_success(mount_id).await.unwrap();
        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_hydration_failures, 0);
        assert!(h.last_hydration_error.is_none());
    }

    // ── Upload-health twin tests (mirror the four hydration tests) ─────────

    #[tokio::test]
    async fn mount_health_upload_failure_increments_and_records_error() {
        let (db, mount_id, _root) = setup_db_with_mount().await;
        db.record_upload_failure(mount_id, "net 1").await.unwrap();
        db.record_upload_failure(mount_id, "net 2").await.unwrap();
        db.record_upload_failure(mount_id, "net 3").await.unwrap();

        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_upload_failures, 3);
        assert_eq!(h.last_upload_error.as_deref(), Some("net 3"));
        assert!(h.last_upload_failure_unix.unwrap() > 0);
    }

    #[tokio::test]
    async fn mount_health_upload_success_resets_counter_but_keeps_last_error() {
        let (db, mount_id, _root) = setup_db_with_mount().await;
        db.record_upload_failure(mount_id, "blew up").await.unwrap();
        db.record_upload_failure(mount_id, "blew up again").await.unwrap();
        db.record_upload_success(mount_id).await.unwrap();

        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_upload_failures, 0);
        assert_eq!(h.last_upload_error.as_deref(), Some("blew up again"),
            "last error survives recovery so the dashboard can show \
             'recovered after N failures, last error was X'");
        assert!(h.last_upload_failure_unix.is_some());
    }

    #[tokio::test]
    async fn mount_health_upload_success_on_clean_mount_is_noop() {
        let (db, mount_id, _root) = setup_db_with_mount().await;
        db.record_upload_success(mount_id).await.unwrap();
        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_upload_failures, 0);
        assert!(h.last_upload_error.is_none());
    }

    /// Hydration and upload health are independent counters — a flapping
    /// download must not zero the upload counter, and vice versa. This
    /// guards against the kind of "added a generic record_failure(direction)"
    /// refactor that would couple them in subtle ways.
    #[tokio::test]
    async fn mount_health_upload_and_hydration_are_independent() {
        let (db, mount_id, _root) = setup_db_with_mount().await;
        db.record_hydration_failure(mount_id, "h1").await.unwrap();
        db.record_hydration_failure(mount_id, "h2").await.unwrap();
        db.record_upload_failure(mount_id, "u1").await.unwrap();

        // A download success must NOT clear upload failures.
        db.record_hydration_success(mount_id).await.unwrap();
        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_hydration_failures, 0);
        assert_eq!(h.consecutive_upload_failures, 1,
            "hydration success must not clobber the upload counter");

        // And vice versa.
        db.record_hydration_failure(mount_id, "h3").await.unwrap();
        db.record_upload_success(mount_id).await.unwrap();
        let h = db.get_mount_health(mount_id).await.unwrap();
        assert_eq!(h.consecutive_upload_failures, 0);
        assert_eq!(h.consecutive_hydration_failures, 1,
            "upload success must not clobber the hydration counter");
    }

    // ── upsert_remote_file_by_id_or_path (v0.13 rename detection) ──────────

    #[tokio::test]
    async fn upsert_by_id_inserts_new_row_with_item_id() {
        let (db, mid, root) = setup_db_with_mount().await;
        let inode = db.upsert_remote_file_by_id_or_path(
            mid, root, "doc.txt", "doc.txt", FileKind::File,
            42, SystemTime::UNIX_EPOCH, Some("etag-1"),
            Some("od-id-doc"), 0,
        ).await.unwrap();

        let entry = db.get_by_inode(inode).await.unwrap().unwrap();
        assert_eq!(entry.remote_path, "doc.txt");
        // The stored item_id is round-tripped through SQL — verify via
        // raw query since FileEntry doesn't expose it yet.
        let conn = db.raw_conn().await;
        let stored: Option<String> = conn.query_row(
            "SELECT remote_item_id FROM file_index WHERE inode = ?1",
            params![inode as i64], |r| r.get(0),
        ).unwrap();
        assert_eq!(stored.as_deref(), Some("od-id-doc"));
    }

    #[tokio::test]
    async fn upsert_by_id_same_path_updates_in_place() {
        let (db, mid, root) = setup_db_with_mount().await;
        let inode1 = db.upsert_remote_file_by_id_or_path(
            mid, root, "doc.txt", "doc.txt", FileKind::File,
            10, SystemTime::UNIX_EPOCH, Some("etag-v1"),
            Some("od-id-doc"), 0,
        ).await.unwrap();
        // Same item, same path, modified content (new etag/size).
        let inode2 = db.upsert_remote_file_by_id_or_path(
            mid, root, "doc.txt", "doc.txt", FileKind::File,
            999, SystemTime::UNIX_EPOCH, Some("etag-v2"),
            Some("od-id-doc"), 0,
        ).await.unwrap();
        assert_eq!(inode1, inode2, "same item must keep the same inode");
        let entry = db.get_by_inode(inode1).await.unwrap().unwrap();
        assert_eq!(entry.size, 999);
        assert_eq!(entry.etag.as_deref(), Some("etag-v2"));
    }

    #[tokio::test]
    async fn upsert_by_id_different_path_renames_in_place() {
        // The bug v0.12.3 self-healed: a OneDrive Modified-with-new-path
        // event used to insert a new row at the new path while the old
        // row stayed at the old path. With ID matching, the row must
        // simply move — same inode, new remote_path. No stale rows,
        // no orphan inodes for FUSE handles to wedge on.
        let (db, mid, root) = setup_db_with_mount().await;
        let inode_before = db.upsert_remote_file_by_id_or_path(
            mid, root, "old.txt", "old.txt", FileKind::File,
            10, SystemTime::UNIX_EPOCH, Some("etag-1"),
            Some("od-id-stable"), 0,
        ).await.unwrap();
        let inode_after = db.upsert_remote_file_by_id_or_path(
            mid, root, "new.txt", "subdir/new.txt", FileKind::File,
            10, SystemTime::UNIX_EPOCH, Some("etag-1"),
            Some("od-id-stable"), 0,
        ).await.unwrap();
        assert_eq!(inode_before, inode_after,
            "rename detected by item_id must keep the same inode");
        let entry = db.get_by_inode(inode_before).await.unwrap().unwrap();
        assert_eq!(entry.remote_path, "subdir/new.txt");
        assert_eq!(entry.name, "new.txt");

        // Critical: no row remains at the OLD path. This is the
        // regression we couldn't kill via path-based upsert.
        assert!(db.get_by_remote_path(mid, "old.txt").await.unwrap().is_none(),
            "old path must no longer reference any row");
    }

    #[tokio::test]
    async fn upsert_without_item_id_falls_back_to_path_match() {
        // Backends without stable IDs (WebDAV, raw S3) must keep
        // working — the new method gracefully degrades to legacy
        // path-based upsert.
        let (db, mid, root) = setup_db_with_mount().await;
        let inode1 = db.upsert_remote_file_by_id_or_path(
            mid, root, "x.txt", "x.txt", FileKind::File,
            5, SystemTime::UNIX_EPOCH, None, None, 0,
        ).await.unwrap();
        let inode2 = db.upsert_remote_file_by_id_or_path(
            mid, root, "x.txt", "x.txt", FileKind::File,
            7, SystemTime::UNIX_EPOCH, Some("etag"), None, 0,
        ).await.unwrap();
        assert_eq!(inode1, inode2);
        assert_eq!(db.get_by_inode(inode1).await.unwrap().unwrap().size, 7);
    }

    #[tokio::test]
    async fn upsert_lazily_backfills_item_id_on_path_match() {
        // Existing rows from before v0.13 have NULL remote_item_id.
        // First time we see the same path with an ID attached, the ID
        // should land on the existing row so future renames work.
        let (db, mid, root) = setup_db_with_mount().await;
        let inode = db.upsert_remote_file_by_id_or_path(
            mid, root, "y.txt", "y.txt", FileKind::File,
            3, SystemTime::UNIX_EPOCH, None, None, 0,
        ).await.unwrap();
        // Second call carries the ID for the first time.
        let inode2 = db.upsert_remote_file_by_id_or_path(
            mid, root, "y.txt", "y.txt", FileKind::File,
            3, SystemTime::UNIX_EPOCH, None, Some("od-y"), 0,
        ).await.unwrap();
        assert_eq!(inode, inode2, "path match must reuse the row");

        let conn = db.raw_conn().await;
        let stored: Option<String> = conn.query_row(
            "SELECT remote_item_id FROM file_index WHERE inode = ?1",
            params![inode as i64], |r| r.get(0),
        ).unwrap();
        assert_eq!(stored.as_deref(), Some("od-y"),
            "item_id must backfill onto the pre-existing row");
    }

    // ── Lazy item_id backfill (v0.13 milestone 2) ────────────────────────

    #[tokio::test]
    async fn set_item_id_if_absent_fills_null_row() {
        let (db, mid, root) = setup_db_with_mount().await;
        // Row inserted without an ID (legacy / pre-v0.13 path).
        let inode = db.upsert_remote_file_by_id_or_path(
            mid, root, "y.txt", "y.txt", FileKind::File,
            3, SystemTime::UNIX_EPOCH, None, None, 0,
        ).await.unwrap();

        let updated = db.set_item_id_if_absent(inode, "od-y").await.unwrap();
        assert!(updated, "must report the update happened");

        let conn = db.raw_conn().await;
        let stored: Option<String> = conn.query_row(
            "SELECT remote_item_id FROM file_index WHERE inode = ?1",
            params![inode as i64], |r| r.get(0),
        ).unwrap();
        assert_eq!(stored.as_deref(), Some("od-y"));
    }

    #[tokio::test]
    async fn set_item_id_if_absent_does_not_overwrite_existing() {
        // The IS NULL guard is the whole point. If a row already has
        // an ID (e.g. set by a prior delta event), a stale stat
        // result from the self-heal path must not clobber it — the
        // delta event is the more authoritative source.
        let (db, mid, root) = setup_db_with_mount().await;
        let inode = db.upsert_remote_file_by_id_or_path(
            mid, root, "z.txt", "z.txt", FileKind::File,
            3, SystemTime::UNIX_EPOCH, None, Some("real-id"), 0,
        ).await.unwrap();

        let updated = db.set_item_id_if_absent(inode, "should-be-ignored").await.unwrap();
        assert!(!updated, "must report no-op when ID already set");

        let conn = db.raw_conn().await;
        let stored: Option<String> = conn.query_row(
            "SELECT remote_item_id FROM file_index WHERE inode = ?1",
            params![inode as i64], |r| r.get(0),
        ).unwrap();
        assert_eq!(stored.as_deref(), Some("real-id"),
            "existing ID must be preserved");
    }

    // ── delete_remote_entry_by_item_id (v0.13 milestone 3) ────────────────

    #[tokio::test]
    async fn delete_by_item_id_finds_row_with_stale_path() {
        // The reason this method exists: a delete event arrives carrying
        // the original item ID, but our DB row's `remote_path` has
        // since been updated by a rename-modified event. Path-based
        // delete would miss it; ID-based finds it cleanly.
        let (db, mid, root) = setup_db_with_mount().await;
        let inode = db.upsert_remote_file_by_id_or_path(
            mid, root, "current.txt", "current.txt", FileKind::File,
            5, SystemTime::UNIX_EPOCH, None, Some("od-id-1"), 0,
        ).await.unwrap();

        let result = db.delete_remote_entry_by_item_id(mid, "od-id-1").await.unwrap();
        let (deleted_inode, _) = result.expect("must find the row by ID");
        assert_eq!(deleted_inode, inode);
        assert!(db.get_by_inode(inode).await.unwrap().is_none(),
            "row must be gone after delete");
    }

    #[tokio::test]
    async fn delete_by_item_id_returns_none_for_unknown_id() {
        let (db, mid, _root) = setup_db_with_mount().await;
        let result = db.delete_remote_entry_by_item_id(mid, "no-such-id").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn delete_by_item_id_protects_dirty_rows() {
        // Local edits in flight must never be wiped by a remote delete
        // event — the conflict resolution path handles that case
        // separately. Same protection contract as the path-based
        // variant.
        let (db, mid, root) = setup_db_with_mount().await;
        let inode = db.upsert_remote_file_by_id_or_path(
            mid, root, "live.txt", "live.txt", FileKind::File,
            5, SystemTime::UNIX_EPOCH, None, Some("od-id-live"), 0,
        ).await.unwrap();
        // `set_status(Dirty)` alone would NULL out cache_path on this
        // fresh remote row (migration-0010 invariant violation). In
        // production, dirty status is only reached after a write to a
        // hydrated cache file, so go through the path-aware helper.
        db.set_dirty_with_cache_path(
            inode, std::path::Path::new("/tmp/cache/live.txt"), 5,
        ).await.unwrap();

        let result = db.delete_remote_entry_by_item_id(mid, "od-id-live").await.unwrap();
        assert!(result.is_none(), "dirty rows must be protected from delete");
        assert!(db.get_by_inode(inode).await.unwrap().is_some(),
            "row must survive the protected delete");
    }

    #[tokio::test]
    async fn rename_target_path_collision_evicts_old_row() {
        // Two unrelated items A and B. Then A is renamed to overwrite
        // B's path. Without collision-eviction the UPDATE would
        // violate UNIQUE(mount_id, remote_path); without rename
        // detection we'd end up with two rows pointing at the same
        // place. The right answer: A's row moves to B's path, B's row
        // is dropped. A's content (and inode) survive; B's row
        // doesn't, because the remote no longer has anything at that
        // path with B's old identity.
        let (db, mid, root) = setup_db_with_mount().await;
        let inode_a = db.upsert_remote_file_by_id_or_path(
            mid, root, "a.txt", "a.txt", FileKind::File,
            1, SystemTime::UNIX_EPOCH, Some("eA"), Some("id-A"), 0,
        ).await.unwrap();
        let inode_b = db.upsert_remote_file_by_id_or_path(
            mid, root, "b.txt", "b.txt", FileKind::File,
            2, SystemTime::UNIX_EPOCH, Some("eB"), Some("id-B"), 0,
        ).await.unwrap();
        assert_ne!(inode_a, inode_b);

        // Rename A → b.txt (overwriting B's path).
        let inode_after = db.upsert_remote_file_by_id_or_path(
            mid, root, "b.txt", "b.txt", FileKind::File,
            1, SystemTime::UNIX_EPOCH, Some("eA"), Some("id-A"), 0,
        ).await.unwrap();
        assert_eq!(inode_after, inode_a,
            "the surviving row at b.txt must be A's row (renamed)");
        assert!(db.get_by_inode(inode_b).await.unwrap().is_none(),
            "B's row must be evicted by the collision");
    }

    // ── clear_cache_for_mount ────────────────────────────────────────────

    async fn seed_for_clear(
        db: &StateDb,
        mount_id: u32,
        root: Inode,
        name: &str,
        status: SyncStatus,
        cache_path: Option<&str>,
    ) -> Inode {
        db.insert_file(&NewFileEntry {
            mount_id,
            parent: root,
            name: name.into(),
            remote_path: format!("/{name}"),
            kind: FileKind::File,
            size: 100,
            mtime: SystemTime::UNIX_EPOCH,
            etag: Some("etag".into()),
            status,
            cache_path: cache_path.map(PathBuf::from),
            cache_size: cache_path.map(|_| 100),
        }).await.unwrap()
    }

    #[tokio::test]
    async fn clear_cache_drops_cached_and_stale_only() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let cached  = seed_for_clear(&db, mount_id, root, "a.txt",
            SyncStatus::Cached,    Some("/cache/a.txt")).await;
        let stale   = seed_for_clear(&db, mount_id, root, "b.txt",
            SyncStatus::Stale,     Some("/cache/b.txt")).await;
        let dirty   = seed_for_clear(&db, mount_id, root, "c.txt",
            SyncStatus::Dirty,     Some("/cache/c.txt")).await;
        let upload  = seed_for_clear(&db, mount_id, root, "d.txt",
            SyncStatus::Uploading, Some("/cache/d.txt")).await;
        let confl   = seed_for_clear(&db, mount_id, root, "e.txt",
            SyncStatus::Conflict,  Some("/cache/e.txt")).await;
        let remote  = seed_for_clear(&db, mount_id, root, "f.txt",
            SyncStatus::Remote,    None).await;

        let report = db.clear_cache_for_mount(mount_id, false).await.unwrap();

        assert_eq!(report.files_cleared, 2,
            "only cached + stale rows should clear");
        assert_eq!(report.bytes_freed, 200);
        let mut paths: Vec<_> = report.cache_paths
            .iter().map(|p| p.to_string_lossy().to_string()).collect();
        paths.sort();
        assert_eq!(paths, vec!["/cache/a.txt", "/cache/b.txt"]);

        for (inode, expected) in [
            (cached,  SyncStatus::Remote),
            (stale,   SyncStatus::Remote),
            (dirty,   SyncStatus::Dirty),     // protected
            (upload,  SyncStatus::Uploading), // protected
            (confl,   SyncStatus::Conflict),  // protected
            (remote,  SyncStatus::Remote),    // unchanged
        ] {
            let e = db.get_by_inode(inode).await.unwrap().unwrap();
            assert_eq!(e.status, expected, "inode {inode}");
        }

        // Cleared rows had cache_path nulled out.
        assert!(db.get_by_inode(cached).await.unwrap().unwrap().cache_path.is_none());
        assert!(db.get_by_inode(stale).await.unwrap().unwrap().cache_path.is_none());
        // Protected rows kept their cache_path.
        assert!(db.get_by_inode(dirty).await.unwrap().unwrap().cache_path.is_some());
    }

    #[tokio::test]
    async fn clear_cache_skips_pinned_by_default() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let pinned = seed_for_clear(&db, mount_id, root, "p.txt",
            SyncStatus::Cached, Some("/cache/p.txt")).await;
        let normal = seed_for_clear(&db, mount_id, root, "n.txt",
            SyncStatus::Cached, Some("/cache/n.txt")).await;
        db.set_pinned(pinned, true).await.unwrap();

        let report = db.clear_cache_for_mount(mount_id, false).await.unwrap();
        assert_eq!(report.files_cleared, 1);
        assert_eq!(report.cache_paths, vec![PathBuf::from("/cache/n.txt")]);

        assert_eq!(db.get_by_inode(pinned).await.unwrap().unwrap().status,
            SyncStatus::Cached, "pinned row preserved");
        assert_eq!(db.get_by_inode(normal).await.unwrap().unwrap().status,
            SyncStatus::Remote);
        assert!(db.is_pinned(pinned).await.unwrap(),
            "pin record itself must survive");
    }

    #[tokio::test]
    async fn clear_cache_include_pinned_clears_everything() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let pinned = seed_for_clear(&db, mount_id, root, "p.txt",
            SyncStatus::Cached, Some("/cache/p.txt")).await;
        db.set_pinned(pinned, true).await.unwrap();

        let report = db.clear_cache_for_mount(mount_id, true).await.unwrap();
        assert_eq!(report.files_cleared, 1);
        assert_eq!(db.get_by_inode(pinned).await.unwrap().unwrap().status,
            SyncStatus::Remote);
    }

    #[tokio::test]
    async fn clear_cache_isolates_other_mounts() {
        let (db, mount_a, root_a) = setup_db_with_mount().await;
        let mount_b = db.upsert_mount(
            "other", "gdrive:/", "/mnt/other",
            "/tmp/cache-b", 5 * 1024 * 1024 * 1024, 60,
        ).await.unwrap();
        // Each mount needs its own root row (cache_clear filters by mount_id).
        let _root_b = db.insert_file(&NewFileEntry {
            mount_id: mount_b,
            parent: root_a, // any inode is fine for this test — fk constraint is on parent_inode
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

        let _ = seed_for_clear(&db, mount_a, root_a, "a.txt",
            SyncStatus::Cached, Some("/cache/a.txt")).await;
        let b_file = db.insert_file(&NewFileEntry {
            mount_id: mount_b,
            parent: root_a,
            name: "b.txt".into(),
            remote_path: "/b.txt".into(),
            kind: FileKind::File,
            size: 50,
            mtime: SystemTime::UNIX_EPOCH,
            etag: Some("etag".into()),
            status: SyncStatus::Cached,
            cache_path: Some(PathBuf::from("/cache-b/b.txt")),
            cache_size: Some(50),
        }).await.unwrap();

        let report = db.clear_cache_for_mount(mount_a, false).await.unwrap();
        assert_eq!(report.files_cleared, 1);

        // Mount B's cached file must be untouched.
        let e = db.get_by_inode(b_file).await.unwrap().unwrap();
        assert_eq!(e.status, SyncStatus::Cached);
        assert!(e.cache_path.is_some());
    }

    #[tokio::test]
    async fn clear_cache_drops_lru_for_cleared_inodes() {
        let (db, mount_id, root) = setup_db_with_mount().await;

        let inode = seed_for_clear(&db, mount_id, root, "a.txt",
            SyncStatus::Cached, Some("/cache/a.txt")).await;
        db.touch_lru(inode).await.unwrap();

        db.clear_cache_for_mount(mount_id, false).await.unwrap();

        let candidates = db.lru_eviction_candidates(mount_id, 10).await.unwrap();
        assert!(candidates.is_empty(),
            "cleared rows should not appear as eviction candidates");
    }
}

impl StateDb {
    /// Look up a file_index entry by its local cache path.
    pub async fn get_by_cache_path(
        &self,
        mount_id:   u32,
        cache_path: &std::path::Path,
    ) -> Result<Option<FileEntry>> {
        let path_str = match cache_path.to_str() {
            Some(s) => s.to_owned(),
            None    => return Ok(None),
        };
        let conn = self.conn.lock().await;
        conn.query_row(
            "SELECT inode, mount_id, parent_inode, name, remote_path, kind,
                    size, mtime, etag, status, cache_path, cache_size, dir_listed
             FROM file_index WHERE mount_id=?1 AND cache_path=?2",
            params![mount_id, path_str],
            row_to_entry,
        ).optional().map_err(Into::into)
    }

    /// Look up a file_index entry by its remote path.
    pub async fn get_by_remote_path(
        &self,
        mount_id:    u32,
        remote_path: &str,
    ) -> Result<Option<FileEntry>> {
        let conn = self.conn.lock().await;
        conn.query_row(
            "SELECT inode, mount_id, parent_inode, name, remote_path, kind,
                    size, mtime, etag, status, cache_path, cache_size, dir_listed
             FROM file_index WHERE mount_id=?1 AND remote_path=?2",
            params![mount_id, remote_path],
            row_to_entry,
        ).optional().map_err(Into::into)
    }

    pub async fn fail_queue_job_by_inode(
        &self,
        inode:     Inode,
        error_msg: &str,
        backoff_s: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE sync_queue
             SET attempt=attempt+1, error_msg=?1, next_attempt=unixepoch()+?2
             WHERE inode=?3",
            params![error_msg, backoff_s as i64, inode as i64],
        )?;
        conn.execute(
            "UPDATE file_index SET status='dirty' WHERE inode=?1 AND status='uploading'",
            params![inode as i64],
        )?;
        Ok(())
    }

    pub async fn delete_entry(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute("DELETE FROM file_index WHERE inode=?1", params![inode as i64])?;
        Ok(())
    }

    /// Delete a row that something else replaces, and return the cloud
    /// version it stood for at that very moment: an upload of it may have
    /// ended since the row was last read.
    pub async fn take_entry(&self, inode: Inode) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        let etag = conn.query_row(
            "DELETE FROM file_index WHERE inode=?1 RETURNING etag",
            params![inode as i64], |r| r.get::<_, Option<String>>(0),
        ).optional()?;
        Ok(etag.flatten())
    }

    /// A file that gets the name of a waiting conflict takes that over.
    pub async fn rename_entry(
        &self,
        inode:      Inode,
        new_parent: Inode,
        new_name:   &str,
        new_remote: &str,
        new_cache_path: Option<&std::path::Path>,
    ) -> Result<()> {
        let mut conn = self.conn.lock().await;
        let conn = conn.transaction()?;
        clear_name(&conn, inode, new_parent, new_name)?;
        conn.execute(
            "UPDATE file_index SET parent_inode=?1, name=?2, remote_path=?3, cache_path=?4,
                                   local_change_at=unixepoch()
             WHERE inode=?5",
            params![
                new_parent as i64, new_name, new_remote,
                new_cache_path.and_then(|p| p.to_str()),
                inode as i64,
            ],
        )?;
        conflicts::adopt(&conn, inode)?;
        conn.commit()?;
        Ok(())
    }

    pub async fn raw_conn(&self)
        -> tokio::sync::MutexGuard<'_, rusqlite::Connection>
    {
        self.conn.lock().await
    }

    pub async fn invalidate_dir(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE file_index SET dir_listed=NULL WHERE inode=?1",
            params![inode as i64],
        )?;
        Ok(())
    }

    // ── Tombstones ─────────────────────────────────────────────────────────────

    /// Record a tombstone so the poller skips this path until the remote
    /// delete completes or the TTL expires.
    pub async fn insert_tombstone(
        &self,
        mount_id:    u32,
        remote_path: &str,
        ttl_secs:    u64,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT OR REPLACE INTO delete_tombstones (mount_id, remote_path, expires_at)
             VALUES (?1, ?2, unixepoch() + ?3)",
            params![mount_id, remote_path, ttl_secs as i64],
        )?;
        Ok(())
    }

    /// Remove a tombstone after successful remote deletion.
    pub async fn remove_tombstone(&self, mount_id: u32, remote_path: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM delete_tombstones WHERE mount_id = ?1 AND remote_path = ?2",
            params![mount_id, remote_path],
        )?;
        Ok(())
    }

    /// Check if a path is tombstoned (exact match or under a tombstoned directory).
    pub async fn is_tombstoned(&self, mount_id: u32, remote_path: &str) -> Result<bool> {
        let conn = self.conn.lock().await;
        let found: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM delete_tombstones
                WHERE mount_id = ?1
                  AND expires_at > unixepoch()
                  AND (?2 = remote_path OR ?2 LIKE remote_path || '/%')
            )",
            params![mount_id, remote_path],
            |r| r.get(0),
        )?;
        Ok(found)
    }

    /// Load all active tombstone paths for a mount into memory.
    /// Used by the poller to batch-check without per-file DB queries.
    pub async fn active_tombstones(&self, mount_id: u32) -> Result<Vec<String>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT remote_path FROM delete_tombstones
             WHERE mount_id = ?1 AND expires_at > unixepoch()
             UNION SELECT remote_path FROM sync_queue
             WHERE mount_id = ?1 AND op IN ('delete','rmdir','rename')
             UNION SELECT remote_dest FROM sync_queue
             WHERE mount_id = ?1 AND op = 'rename' AND remote_dest IS NOT NULL
             UNION SELECT CASE WHEN p.remote_path='/' THEN c.name ELSE p.remote_path || '/' || c.name END
             FROM conflicts c JOIN file_index p ON p.inode=c.parent_inode
             WHERE c.mount_id = ?1 AND c.inode IS NULL",
        )?;
        let paths = stmt.query_map(params![mount_id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(paths)
    }

    /// Delete expired tombstones.
    pub async fn cleanup_expired_tombstones(&self) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn.execute(
            "DELETE FROM delete_tombstones WHERE expires_at <= unixepoch()",
            [],
        )?;
        Ok(n)
    }

    // ── Poll generation / diffing ───────────────────────────────────────────

    /// Load all file_index rows for a mount into memory for diffing.
    pub async fn snapshot_remote_index(
        &self,
        mount_id: u32,
    ) -> Result<HashMap<String, RemoteSnapshot>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT remote_path, inode, etag, size, status, local_change_at, remote_item_id
             FROM file_index WHERE mount_id = ?1",
        )?;
        let rows = stmt.query_map(params![mount_id], |r| {
            let status_str: String = r.get(4)?;
            Ok((
                r.get::<_, String>(0)?,
                RemoteSnapshot {
                    inode:  r.get::<_, i64>(1)? as u64,
                    etag:   r.get(2)?,
                    size:   r.get::<_, i64>(3)? as u64,
                    status: parse_status(&status_str, 4)?,
                    local_change_at: r.get(5)?,
                    item_id: r.get(6)?,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (path, snap) = row?;
            map.insert(path, snap);
        }
        Ok(map)
    }

    /// Update poll_generation for a batch of inodes in a single transaction.
    pub async fn batch_mark_generation(
        &self,
        inodes:     &[Inode],
        generation: u64,
    ) -> Result<()> {
        if inodes.is_empty() { return Ok(()); }
        // Process in chunks to avoid holding the mutex for too long
        const CHUNK_SIZE: usize = 1000;
        for chunk in inodes.chunks(CHUNK_SIZE) {
            let conn = self.conn.lock().await;
            conn.execute_batch("BEGIN")?;
            let result: Result<()> = (|| {
                for &inode in chunk {
                    conn.execute(
                        "UPDATE file_index SET poll_generation = ?1 WHERE inode = ?2",
                        params![generation as i64, inode as i64],
                    )?;
                }
                Ok(())
            })();
            match &result {
                Ok(()) => conn.execute_batch("COMMIT")?,
                Err(_) => { let _ = conn.execute_batch("ROLLBACK"); }
            }
            result?;
        }
        Ok(())
    }

    /// Delete entries with old poll_generation (absent from remote listing).
    /// Preserves dirty/uploading entries (local changes not yet synced).
    /// Returns (inode, remote_path, cache_path) for cache cleanup.
    pub async fn delete_stale_entries(
        &self,
        mount_id:   u32,
        generation: u64,
    ) -> Result<Vec<(Inode, String, Option<PathBuf>)>> {
        self.delete_stale_entries_before(mount_id, generation, i64::MAX).await
    }

    /// As above, but keep rows we changed ourselves at or after
    /// `listing_started` (unix time): the listing can't know about those.
    pub async fn delete_stale_entries_before(
        &self,
        mount_id:        u32,
        generation:      u64,
        listing_started: i64,
    ) -> Result<Vec<(Inode, String, Option<PathBuf>)>> {
        let ops = self.pending_remote_ops(mount_id, usize::MAX >> 1).await?;
        let mut conn = self.conn.lock().await;
        // Not in the listing: the cloud version of a conflict may be gone.
        conn.execute(
            "UPDATE conflicts SET recheck=1 WHERE NOT remote_gone AND inode IN (SELECT inode FROM file_index
               WHERE mount_id=?1 AND status='conflict' AND poll_generation < ?2 AND local_change_at < ?3)",
            params![mount_id, generation as i64, listing_started],
        )?;
        let rows = {
            let mut stmt = conn.prepare(
                "SELECT inode, parent_inode, remote_path, cache_path,
                        NOT (poll_generation < ?2
                             AND status NOT IN ('dirty','uploading','conflict','hydrating')
                             AND inode != ?3 AND local_change_at < ?4)
                 FROM file_index WHERE mount_id = ?1",
            )?;
            let mut rows = stmt.query_map(
                params![mount_id, generation as i64, FUSE_ROOT_INODE as i64, listing_started], tree_row,
            )?.collect::<rusqlite::Result<Vec<_>>>()?;
            for r in &mut rows { r.keep = r.keep || ops.iter().any(|o| o.touches(&r.path)); }
            rows
        };
        delete_unless_needed(&mut conn, rows)
    }

    pub async fn get_poll_generation(&self, mount_id: u32) -> Result<u64> {
        let conn = self.conn.lock().await;
        let gen: Option<i64> = conn.query_row(
            "SELECT poll_generation FROM mounts WHERE id = ?1", params![mount_id], |r| r.get(0),
        ).optional()?;
        Ok(gen.unwrap_or(0) as u64)
    }

    pub async fn set_poll_generation(&self, mount_id: u32, generation: u64) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "UPDATE mounts SET poll_generation = ?2 WHERE id = ?1",
            params![mount_id, generation as i64],
        )?;
        Ok(())
    }

    // ── Change token methods (for delta polling) ────────────────────────────

    /// Get the raw change token string for a mount (e.g. Google Drive pageToken).
    /// Returns `None` if no token has been stored yet.
    /// Does the whole mount still have to be listed? Stays set until it was.
    pub async fn full_listing_due(&self, mount_id: u32) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.query_row("SELECT full_listing_due FROM mounts WHERE id=?1", params![mount_id], |r| r.get(0))?)
    }

    pub async fn set_full_listing_due(&self, mount_id: u32, due: bool) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute("UPDATE mounts SET full_listing_due=?2 WHERE id=?1", params![mount_id, due])?;
        Ok(())
    }

    /// Record the backend's ids for items already in the index. An id that
    /// another row holds is left there: the item moved, and the row that
    /// has the id will follow.
    pub async fn set_item_ids(&self, mount_id: u32, ids: &[(String, String)]) -> Result<usize> {
        let mut n = 0;
        for chunk in ids.chunks(1000) {
            let mut conn = self.conn.lock().await;
            let tx = conn.transaction()?;
            for (path, id) in chunk {
                n += tx.execute(
                    "UPDATE OR IGNORE file_index SET remote_item_id=?3
                     WHERE mount_id=?1 AND remote_path=?2 AND remote_item_id IS NOT ?3",
                    params![mount_id, path, id])?;
            }
            tx.commit()?;
        }
        Ok(n)
    }

    pub async fn get_change_token(&self, mount_id: u32) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        let token: Option<String> = conn.query_row(
            "SELECT token FROM change_tokens WHERE mount_id = ?1",
            params![mount_id],
            |r| r.get(0),
        ).optional()?;
        Ok(token)
    }

    /// Store a change token for a mount (upserts).
    pub async fn set_change_token(&self, mount_id: u32, token: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO change_tokens (mount_id, token, updated_at)
             VALUES (?1, ?2, unixepoch())
             ON CONFLICT(mount_id) DO UPDATE SET token=excluded.token, updated_at=excluded.updated_at",
            params![mount_id, token],
        )?;
        Ok(())
    }

    /// Clear the stored change token for a mount (used on token invalidation).
    pub async fn clear_change_token(&self, mount_id: u32) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM change_tokens WHERE mount_id = ?1",
            params![mount_id],
        )?;
        Ok(())
    }

    // ── Base version methods (for 3-way merge) ────────────────────────────

    /// Record the object hash of the last known-good base version for a file.
    pub async fn set_base_hash(
        &self,
        inode:    Inode,
        mount_id: u32,
        hash:     &str,
        size:     u64,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO base_versions (inode, mount_id, object_hash, file_size, updated_at)
             VALUES (?1, ?2, ?3, ?4, unixepoch())
             ON CONFLICT(inode, mount_id) DO UPDATE SET
               object_hash=excluded.object_hash,
               file_size=excluded.file_size,
               updated_at=unixepoch()",
            params![inode as i64, mount_id, hash, size as i64],
        )?;
        Ok(())
    }

    /// Look up the base version object hash for a file.
    pub async fn get_base_hash(
        &self,
        inode:    Inode,
        mount_id: u32,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        let hash: Option<String> = conn.query_row(
            "SELECT object_hash FROM base_versions WHERE inode=?1 AND mount_id=?2",
            params![inode as i64, mount_id],
            |r| r.get(0),
        ).optional()?;
        Ok(hash)
    }

    /// Remove the base version mapping for a file.
    pub async fn remove_base_hash(&self, inode: Inode, mount_id: u32) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM base_versions WHERE inode=?1 AND mount_id=?2",
            params![inode as i64, mount_id],
        )?;
        Ok(())
    }

    /// Count how many base_versions rows reference a given object hash.
    /// Used to decide whether it's safe to delete the blob file.
    pub async fn base_hash_ref_count(&self, hash: &str) -> Result<u64> {
        let conn = self.conn.lock().await;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM base_versions WHERE object_hash=?1",
            params![hash],
            |r| r.get(0),
        )?;
        Ok(count as u64)
    }

    /// Find base version entries that are stale and eligible for eviction.
    /// Returns entries where the corresponding file is not dirty/uploading
    /// and the base was last updated more than `max_age_days` ago.
    pub async fn stale_base_entries(
        &self,
        mount_id:     u32,
        max_age_days: u32,
        limit:        u32,
    ) -> Result<Vec<(Inode, String, u64)>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT b.inode, b.object_hash, b.file_size
             FROM base_versions b
             JOIN file_index f ON f.inode = b.inode AND f.mount_id = b.mount_id
             WHERE b.mount_id = ?1
               AND f.status NOT IN ('dirty', 'uploading', 'conflict')
               AND b.updated_at < unixepoch() - (?2 * 86400)
             ORDER BY b.updated_at ASC
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(
                params![mount_id, max_age_days, limit],
                |r| Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? as u64,
                )),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    // ── Version history methods ───────────────────────────────────────────

    /// Insert a row into `version_history`. Returns the new row id.
    pub async fn insert_version_history(
        &self,
        inode:    Inode,
        mount_id: u32,
        hash:     &str,
        size:     u64,
        etag:     Option<&str>,
        source:   VersionSource,
    ) -> Result<i64> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO version_history
                (inode, mount_id, object_hash, file_size, etag, source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![inode as i64, mount_id, hash, size as i64, etag, source.as_str()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Return all version_history rows for an inode, newest first.
    pub async fn list_version_history(&self, inode: Inode) -> Result<Vec<VersionEntry>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, inode, mount_id, object_hash, recorded_at, file_size, etag, source
             FROM version_history WHERE inode = ?1
             ORDER BY recorded_at DESC, id DESC",
        )?;
        let rows = stmt.query_map(params![inode as i64], |r| {
            Ok(VersionEntry {
                id:          r.get(0)?,
                inode:       r.get::<_, i64>(1)? as u64,
                mount_id:    r.get(2)?,
                object_hash: r.get(3)?,
                recorded_at: r.get(4)?,
                file_size:   r.get::<_, i64>(5)? as u64,
                etag:        r.get(6)?,
                source:      VersionSource::from_db_str(&r.get::<_, String>(7)?),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Trim history for an inode down to `keep` newest rows. Returns the
    /// hashes of pruned rows whose blobs are now unreferenced anywhere
    /// (across both `version_history` and `base_versions`) — caller can
    /// safely delete those from the BaseStore on disk.
    pub async fn prune_version_history(
        &self,
        inode: Inode,
        keep:  u32,
    ) -> Result<Vec<String>> {
        let conn = self.conn.lock().await;
        // Collect hashes that will be deleted.
        let mut stmt = conn.prepare(
            "SELECT object_hash FROM version_history
             WHERE inode = ?1
             ORDER BY recorded_at DESC, id DESC
             LIMIT -1 OFFSET ?2",
        )?;
        let stale_hashes: Vec<String> = stmt
            .query_map(params![inode as i64, keep], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        if stale_hashes.is_empty() {
            return Ok(Vec::new());
        }

        // Delete the rows.
        conn.execute(
            "DELETE FROM version_history WHERE id IN (
               SELECT id FROM version_history WHERE inode = ?1
               ORDER BY recorded_at DESC, id DESC
               LIMIT -1 OFFSET ?2
             )",
            params![inode as i64, keep],
        )?;

        // For each pruned hash, check whether any other row (in either
        // table) still references it. Return hashes that are now orphaned.
        let mut now_unreferenced = Vec::new();
        for hash in stale_hashes {
            let still_in_history: i64 = conn.query_row(
                "SELECT COUNT(*) FROM version_history WHERE object_hash = ?1",
                params![&hash], |r| r.get(0),
            )?;
            let still_in_bases: i64 = conn.query_row(
                "SELECT COUNT(*) FROM base_versions WHERE object_hash = ?1",
                params![&hash], |r| r.get(0),
            )?;
            if still_in_history == 0 && still_in_bases == 0 {
                now_unreferenced.push(hash);
            }
        }
        Ok(now_unreferenced)
    }

    /// The row a remote deletion refers to. The item id is authoritative; a
    /// path only counts if the row there has no id of its own, since
    /// otherwise a different item has taken that path.
    pub async fn find_deleted_remote(
        &self, mount_id: u32, path: &str, item_id: Option<&str>,
    ) -> Result<Option<DeletedRemote>> {
        let conn = self.conn.lock().await;
        let row = |r: &rusqlite::Row| Ok(DeletedRemote {
            inode: r.get::<_, i64>(0)? as u64, path: r.get(1)?,
            is_dir: r.get::<_, String>(2)? == FileKind::Directory.as_str(), local_change_at: r.get(3)?, by_id: false,
        });
        if let Some(id) = item_id {
            let by_id = conn.query_row(
                "SELECT inode, remote_path, kind, local_change_at FROM file_index
                 WHERE mount_id=?1 AND remote_item_id=?2", params![mount_id, id], row).optional()?;
            if let Some(row) = by_id { return Ok(Some(DeletedRemote { by_id: true, ..row })); }
        }
        Ok(conn.query_row(
            "SELECT inode, remote_path, kind, local_change_at FROM file_index
             WHERE mount_id=?1 AND remote_path=?2 AND inode != ?4
               AND (remote_item_id IS NULL OR ?3)",
            params![mount_id, path, item_id.is_none(), FUSE_ROOT_INODE as i64], row).optional()?)
    }

    /// The row's item id belongs to something that no longer exists.
    pub async fn clear_item_id(&self, inode: Inode) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute("UPDATE file_index SET remote_item_id=NULL WHERE inode=?1", params![inode as i64])?;
        Ok(())
    }

    /// Remove a row that is gone in the cloud, and everything inside it.
    /// Files with unsaved local changes stay, with the folders they are in.
    pub async fn remove_remote_tree(&self, inode: Inode) -> Result<Vec<RemovedRow>> {
        let mut conn = self.conn.lock().await;
        let rows = subtree(&conn, inode)?;
        for r in rows.iter().filter(|r| r.keep) {
            conn.execute("UPDATE conflicts SET recheck=1 WHERE inode=?1", params![r.inode as i64])?;
        }
        delete_unless_needed(&mut conn, rows)
    }

    /// Delete all file_index and related entries for a mount.
    /// Used to clear corrupt state (e.g. stale DB from a crashed run).
    /// Resets the autoincrement counter so the root can be re-inserted
    /// at inode 1 (required for FUSE_ROOT_INODE self-referencing FK).
    pub async fn delete_mount_entries(&self, mount_id: u32) -> Result<()> {
        let conn = self.conn.lock().await;
        // cache_lru and sync_queue have ON DELETE CASCADE from file_index
        conn.execute(
            "DELETE FROM file_index WHERE mount_id = ?1",
            params![mount_id],
        )?;
        // Reset autoincrement so the next insert gets inode 1 again.
        // The root entry uses parent_inode=1 (self-referencing), which
        // only satisfies the FK if the row itself gets inode 1.
        let remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM file_index", [], |r| r.get(0),
        )?;
        if remaining == 0 {
            conn.execute(
                "DELETE FROM sqlite_sequence WHERE name = 'file_index'",
                [],
            )?;
        }
        info!(mount_id, "cleared all file entries for mount");
        Ok(())
    }
}

#[cfg(test)]
mod transfer_state_tests {
    use super::*;

    async fn db_with(status: SyncStatus, etag: &str) -> (StateDb, u32, Inode) {
        let db = StateDb::in_memory().unwrap();
        db.migrate().await.unwrap();
        let m = db.upsert_mount("t", "r:/", "/m", "/c", 1 << 30, 60).await.unwrap();
        let mut e = NewFileEntry {
            mount_id: m, parent: 0, name: "/".into(), remote_path: "/".into(),
            kind: FileKind::Directory, size: 0, mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote, cache_path: None, cache_size: None,
        };
        e.parent = db.insert_root(&e).await.unwrap();
        (e.name, e.remote_path, e.kind) = ("a".into(), "d/a".into(), FileKind::File);
        (e.size, e.etag, e.status) = (5, Some(etag.into()), status);
        if status != SyncStatus::Remote { (e.cache_path, e.cache_size) = (Some("/c/d/a".into()), Some(5)); }
        let i = db.insert_file(&e).await.unwrap();
        (db, m, i)
    }
    async fn get(db: &StateDb, i: Inode) -> FileEntry { db.get_by_inode(i).await.unwrap().unwrap() }

    #[tokio::test]
    async fn write_during_upload_is_not_marked_uploaded() {
        let (db, _, i) = db_with(SyncStatus::Dirty, "e1").await;
        assert!(!db.upload_tried(i).await.unwrap());
        assert!(db.claim_upload(i).await.unwrap() && db.upload_tried(i).await.unwrap());
        db.set_dirty_size(i, 9).await.unwrap();
        assert!(!db.set_uploaded(i, 5, Some("e2"), SystemTime::now(), 5).await.unwrap());
        let e = get(&db, i).await;
        assert_eq!((e.status, e.size, e.etag.as_deref()), (SyncStatus::Dirty, 9, Some("e2")));
        db.claim_upload(i).await.unwrap();
        assert!(db.set_uploaded(i, 9, Some("e3"), SystemTime::now(), 9).await.unwrap());
        assert_eq!(get(&db, i).await.status, SyncStatus::Cached);
    }

    #[tokio::test]
    async fn local_write_beats_a_finishing_download() {
        let (db, _, i) = db_with(SyncStatus::Remote, "e1").await;
        assert!(db.claim_hydration(i).await.unwrap());
        assert!(!db.claim_hydration(i).await.unwrap(), "only one download at a time");
        db.set_dirty_with_cache_path(i, Path::new("/c/d/a"), 3).await.unwrap();
        assert!(!db.finish_hydration(i, Path::new("/c/x"), 5, Some("e1")).await.unwrap());
        db.release_hydration(i).await.unwrap();
        assert!(!db.claim_eviction(i).await.unwrap(), "unsaved changes must not be evicted");
        assert_eq!(get(&db, i).await.status, SyncStatus::Dirty);
    }

    #[tokio::test]
    async fn listing_does_not_remove_what_we_changed_since() {
        let (db, m, i) = db_with(SyncStatus::Cached, "e1").await;
        assert!(db.delete_stale_entries_before(m, 99, 0).await.unwrap().is_empty());
        db.push_remote_op(m, "rename", "x", Some("d")).await.unwrap();
        assert!(db.delete_stale_entries(m, 99).await.unwrap().is_empty(), "folder rename pending");
        let id = db.pending_remote_ops(m, 9).await.unwrap()[0].id;
        db.complete_queue_job(id).await.unwrap();
        assert_eq!(db.delete_stale_entries(m, 99).await.unwrap()[0].0, i);
    }

    #[tokio::test]
    async fn folder_listing_during_a_full_listing_is_not_undone() {
        let (db, m, i) = db_with(SyncStatus::Cached, "new").await;
        let now = to_unix(SystemTime::now());
        let root = get(&db, FUSE_ROOT_INODE).await;
        let child = |p: &str, etag: &str| -> RemoteChildRow {
            (p.into(), p.into(), FileKind::File, 5, SystemTime::UNIX_EPOCH, Some(etag.into()))
        };
        db.store_dir_listing(m, &root, &[child("d/a", "old"), child("b", "x")], now - 5).await.unwrap();
        let e = get(&db, i).await;
        assert_eq!((e.status, e.etag.as_deref()), (SyncStatus::Cached, Some("new")), "row is newer than the listing");
        // The full listing started before and doesn't have `b`.
        assert!(db.delete_stale_entries_before(m, 99, now - 1).await.unwrap().is_empty());
        assert!(db.get_by_remote_path(m, "b").await.unwrap().is_some());

        let moved = FileEntry { remote_path: "elsewhere".into(), ..root };
        db.store_dir_listing(m, &moved, &[child("elsewhere/c", "x")], now).await.unwrap();
        assert!(db.get_by_remote_path(m, "elsewhere/c").await.unwrap().is_none(), "folder was renamed");
    }

    #[tokio::test]
    async fn generation_is_not_mistaken_for_a_change_token() {
        let (db, m, _) = db_with(SyncStatus::Cached, "e").await;
        db.set_poll_generation(m, 7).await.unwrap();
        assert_eq!(db.get_poll_generation(m).await.unwrap(), 7);
        assert_eq!(db.get_change_token(m).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rename_dir_moves_children_but_not_similar_names() {
        let (db, m, i) = db_with(SyncStatus::Cached, "e1").await;
        let dir = |n: &str| NewFileEntry {
            mount_id: m, parent: FUSE_ROOT_INODE, name: n.into(), remote_path: n.into(),
            kind: FileKind::Directory, size: 0, mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote, cache_path: None, cache_size: None,
        };
        let d = db.insert_file(&dir("d")).await.unwrap();
        let other = db.insert_file(&dir("d2")).await.unwrap();
        db.rename_dir(m, d, FUSE_ROOT_INODE, "é", "d", "é", Some((Path::new("/c/d"), Path::new("/c/é")))).await.unwrap();
        let e = get(&db, i).await;
        assert_eq!((e.remote_path.as_str(), e.cache_path.as_deref()), ("é/a", Some(Path::new("/c/é/a"))));
        db.rename_dir(m, d, FUSE_ROOT_INODE, "z", "é", "z", None).await.unwrap();
        let e = get(&db, i).await;
        assert_eq!((e.remote_path.as_str(), e.cache_path.as_deref()), ("z/a", Some(Path::new("/c/é/a"))));
        assert_eq!(get(&db, other).await.remote_path, "d2");
    }

    /// Taking an unknown status for "not downloaded" could discard edits.
    #[tokio::test]
    async fn unreadable_rows_are_errors() {
        let (db, m, root) = super::tests::setup_db_with_mount().await;
        db.raw_conn().await.execute_batch("PRAGMA ignore_check_constraints=ON; UPDATE file_index SET status='bogus'").unwrap();
        assert!(db.get_by_inode(root).await.unwrap_err().to_string().contains("status"));
        assert!(db.snapshot_remote_index(m).await.is_err());
        db.raw_conn().await.execute_batch("DROP TABLE cache_lru").unwrap();
        assert!(db.is_pinned(root).await.is_err());
    }
}
