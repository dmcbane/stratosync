//! Conflicts waiting for the user's decision.
//! Design: docs/architecture/06-conflict-resolution.md, "resolve now or later".
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::{from_unix, to_unix, StateDb};
use crate::types::{FileEntry, Inode, RemoteMetadata, SyncStatus};

/// How long a deleted or renamed waiting file's name is kept free for a
/// program that is about to put a new version there.
pub const DETACHED_SECS: i64 = 5;

#[derive(Debug, Clone)]
pub struct Conflict {
    pub id:           i64,
    /// None while there is no file at that name.
    pub inode:        Option<Inode>,
    pub parent:       Inode,
    pub name:         String,
    /// Path in the cloud.
    pub path:         String,
    pub deleted:      bool,
    pub remote_etag:  Option<String>,
    pub remote_size:  u64,
    pub remote_mtime: SystemTime,
    pub remote_gone:  bool,
    pub copy_path:    String,
    pub edits:        i64,
    pub copied:       Option<i64>,
    pub detected_at:  i64,
    /// When the user was last asked, or decided to leave it. None: must be told.
    pub asked_at:     Option<i64>,
    pub local_size:   u64,
    pub cache_path:   Option<PathBuf>,
}

impl Conflict {
    pub fn copy_is_current(&self) -> bool { self.copied == Some(self.edits) }

    /// Is this the cloud version the user was told about?
    pub fn shows(&self, there: Option<&RemoteMetadata>) -> bool {
        match there {
            None => self.remote_gone,
            Some(_) if self.remote_gone => false,
            Some(m) if m.etag.is_some() && self.remote_etag.is_some() => m.etag == self.remote_etag,
            Some(m) => m.size == self.remote_size && to_unix(m.mtime) == to_unix(self.remote_mtime),
        }
    }
}

/// The file a conflict copy was made of: `a.conflict.<time>.<hash>.txt` is
/// from `a.txt`.
pub fn original_name(copy: &str) -> Option<String> {
    let (stem, rest) = copy.rsplit_once(".conflict.")?;
    match rest.splitn(3, '.').collect::<Vec<_>>().as_slice() {
        [_, _]      => Some(stem.to_owned()),
        [_, _, ext] => Some(format!("{stem}.{ext}")),
        _           => None,
    }
}

/// Path of a name that has no row of its own. `p` is its folder's row.
const DETACHED_PATH: &str = "CASE WHEN p.remote_path = '/' THEN c.name ELSE p.remote_path || '/' || c.name END";

fn select(filter: &str) -> String {
    format!(
        "SELECT c.id, c.inode, COALESCE(f.parent_inode, c.parent_inode), COALESCE(f.name, c.name),
                COALESCE(f.remote_path, {DETACHED_PATH}), c.deleted,
                c.remote_etag, c.remote_size, c.remote_mtime, c.remote_gone,
                c.copy_path, c.edits, c.copied, c.detected_at, c.asked_at,
                COALESCE(f.size, 0), f.cache_path
         FROM conflicts c
         LEFT JOIN file_index f ON f.inode = c.inode
         LEFT JOIN file_index p ON p.inode = c.parent_inode
         WHERE {filter} ORDER BY c.detected_at, c.id"
    )
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Conflict> {
    Ok(Conflict {
        id: r.get(0)?, inode: r.get::<_, Option<i64>>(1)?.map(|i| i as u64),
        parent: r.get::<_, i64>(2)? as u64, name: r.get(3)?, path: r.get(4)?, deleted: r.get(5)?,
        remote_etag: r.get(6)?, remote_size: r.get::<_, i64>(7)? as u64,
        remote_mtime: from_unix(r.get(8)?), remote_gone: r.get(9)?,
        copy_path: r.get(10)?, edits: r.get(11)?, copied: r.get(12)?, detected_at: r.get(13)?,
        asked_at: r.get(14)?, local_size: r.get::<_, i64>(15)? as u64,
        cache_path: r.get::<_, Option<String>>(16)?.map(PathBuf::from),
    })
}

fn query(conn: &Connection, filter: &str, p: impl rusqlite::Params) -> Result<Vec<Conflict>> {
    Ok(conn.prepare(&select(filter))?.query_map(p, row)?.collect::<rusqlite::Result<_>>()?)
}

/// Is a file with this status and cache path waiting for a decision?
pub(super) const WAITING: &str = "status='conflict' AND cache_path IS NOT NULL";

/// A local change to a file: note it if the file is waiting.
pub(super) fn count_edit(conn: &Connection, inode: Inode) -> rusqlite::Result<()> {
    conn.execute("UPDATE conflicts SET edits=edits+1 WHERE inode=?1", params![inode as i64])?;
    Ok(())
}

/// The cloud reported this file. Look at it again if it isn't what the user
/// was told; feeds and `stat` can use different kinds of checksum.
pub(super) fn cloud_reported(
    conn: &Connection, inode: Inode, etag: Option<&str>, size: u64, mtime: SystemTime,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE conflicts SET recheck=1 WHERE inode=?1 AND NOT (NOT remote_gone AND (remote_etag IS ?2
           OR (remote_size=?3 AND remote_mtime=?4 AND length(remote_etag) IS NOT length(?2))))",
        params![inode as i64, etag, size as i64, to_unix(mtime)],
    )?;
    Ok(())
}

/// The upload the user asked for ("keep mine") has arrived.
pub(super) fn close_uploaded(conn: &Connection, inode: Inode) -> rusqlite::Result<()> {
    close(conn, "inode=?1", inode as i64, false)
}

/// Remove a conflict and have its copy deleted right away.
fn close(conn: &Connection, filter: &str, key: i64, keep_copy_a_while: bool) -> rusqlite::Result<()> {
    let copies = conn.prepare(&format!("DELETE FROM conflicts WHERE {filter} RETURNING mount_id, copy_path"))?
        .query_map([key], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !keep_copy_a_while {
        for (mount, path) in copies {
            conn.execute("UPDATE expiring_copies SET delete_at=0 WHERE mount_id=?1 AND path=?2", params![mount, path])?;
        }
    }
    Ok(())
}

/// A file now has a name that belongs to a conflict: it takes that over,
/// so nothing uploads it over the undecided cloud version.
pub(super) fn adopt(conn: &Connection, inode: Inode) -> rusqlite::Result<bool> {
    let found = conn.query_row(
        "SELECT c.id, c.mount_id, c.base_hash, c.base_size FROM conflicts c
         JOIN file_index f ON f.parent_inode=c.parent_inode AND f.name=c.name
         WHERE f.inode=?1 AND f.kind='file' AND f.cache_path IS NOT NULL AND c.inode IS NULL",
        params![inode as i64],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<i64>>(3)?)),
    ).optional()?;
    let Some((id, mount, base, base_size)) = found else { return Ok(false) };
    conn.execute(
        "UPDATE file_index SET status='conflict', etag=NULL, remote_item_id=NULL WHERE inode=?1",
        params![inode as i64],
    )?;
    conn.execute(
        "UPDATE conflicts SET inode=?2, parent_inode=NULL, name=NULL, detached_at=NULL, deleted=0,
                              base_hash=NULL, base_size=NULL, edits=edits+1 WHERE id=?1",
        params![id, inode as i64],
    )?;
    conn.execute("DELETE FROM base_versions WHERE inode=?1", params![inode as i64])?;
    if let Some(hash) = base {
        conn.execute(
            "INSERT INTO base_versions (inode, mount_id, object_hash, file_size) VALUES (?1,?2,?3,?4)",
            params![inode as i64, mount, hash, base_size.unwrap_or(0)],
        )?;
    }
    Ok(true)
}

impl StateDb {
    /// All conflicts waiting for a decision, oldest first. Empty for a
    /// database an older daemon last used.
    pub async fn conflicts(&self, mount_id: u32) -> Result<Vec<Conflict>> {
        let conn = self.conn.lock().await;
        let there: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conflicts')", [], |r| r.get(0))?;
        if !there { return Ok(Vec::new()); }
        // One whose choice is being carried out isn't waiting any more.
        query(&conn, "c.mount_id=?1 AND (c.inode IS NULL OR f.status='conflict')", params![mount_id])
    }

    pub async fn conflict_of(&self, inode: Inode) -> Result<Option<Conflict>> {
        let conn = self.conn.lock().await;
        Ok(query(&conn, "c.inode=?1 AND f.status='conflict'", params![inode as i64])?.pop())
    }

    /// Conflicts to look at in the cloud again.
    pub async fn conflicts_to_recheck(&self, mount_id: u32) -> Result<Vec<Conflict>> {
        let conn = self.conn.lock().await;
        query(&conn, "c.mount_id=?1 AND c.recheck AND f.status='conflict'", params![mount_id])
    }

    /// Conflicts whose name nobody took again in time.
    pub async fn detached_conflicts(&self, mount_id: u32, min_age: i64) -> Result<Vec<Conflict>> {
        let conn = self.conn.lock().await;
        query(&conn, "c.mount_id=?1 AND c.inode IS NULL AND c.detached_at <= unixepoch() - ?2",
            params![mount_id, min_age])
    }

    /// Is this name kept free for a waiting conflict?
    pub async fn is_detached(&self, parent: Inode, name: &str) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM conflicts WHERE inode IS NULL AND parent_inode=?1 AND name=?2)",
            params![parent as i64, name], |r| r.get(0))?)
    }

    /// Does this folder hold such a name? Then it isn't empty.
    pub async fn has_detached(&self, parent: Inode) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM conflicts WHERE inode IS NULL AND parent_inode=?1)",
            params![parent as i64], |r| r.get(0))?)
    }

    /// Make a file with unsaved changes wait. False if it has moved or is no
    /// longer unsaved.
    pub async fn open_conflict(
        &self, inode: Inode, path: &str, there: &RemoteMetadata, copy_path: &str,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE file_index SET status='conflict'
             WHERE inode=?1 AND remote_path=?2 AND status IN ('dirty','uploading') AND cache_path IS NOT NULL",
            params![inode as i64, path],
        )?;
        if n == 0 { return Ok(false); }
        // Again: the choice met yet another cloud version.
        tx.execute(
            "INSERT INTO conflicts (mount_id, inode, remote_etag, remote_size, remote_mtime, copy_path)
             SELECT mount_id, inode, ?2, ?3, ?4, ?5 FROM file_index WHERE inode=?1
             ON CONFLICT(inode) DO UPDATE SET remote_etag=excluded.remote_etag, remote_size=excluded.remote_size,
               remote_mtime=excluded.remote_mtime, remote_gone=0, edits=edits+1, asked_at=NULL, recheck=0",
            params![inode as i64, there.etag, there.size as i64, to_unix(there.mtime), copy_path],
        )?;
        // In case an older copy of that name was about to be deleted.
        tx.execute("DELETE FROM expiring_copies WHERE (mount_id, path) IN (SELECT mount_id, copy_path FROM conflicts WHERE inode=?1)",
            params![inode as i64])?;
        tx.commit()?;
        Ok(true)
    }

    /// What the cloud has now, or None if the file is gone there.
    pub async fn set_conflict_remote(&self, id: i64, there: Option<&RemoteMetadata>) -> Result<()> {
        let conn = self.conn.lock().await;
        match there {
            Some(m) => conn.execute(
                "UPDATE conflicts SET remote_etag=?2, remote_size=?3, remote_mtime=?4, remote_gone=0,
                                      asked_at=NULL, recheck=0 WHERE id=?1",
                params![id, m.etag, m.size as i64, to_unix(m.mtime)])?,
            None => conn.execute(
                "UPDATE conflicts SET remote_gone=1, asked_at=NULL, recheck=0 WHERE id=?1", params![id])?,
        };
        Ok(())
    }

    pub async fn conflict_rechecked(&self, id: i64) -> Result<()> {
        self.conn.lock().await.execute("UPDATE conflicts SET recheck=0 WHERE id=?1", params![id])?;
        Ok(())
    }

    pub async fn conflict_asked(&self, id: i64) -> Result<()> {
        self.conn.lock().await.execute("UPDATE conflicts SET asked_at=unixepoch() WHERE id=?1", params![id])?;
        Ok(())
    }

    /// The user has seen the question, or answered it: count the time to the
    /// next reminder from now. News they don't know about stay news.
    pub async fn conflicts_seen(&self, ids: &[i64]) -> Result<()> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        for id in ids {
            tx.execute("UPDATE conflicts SET asked_at=unixepoch() WHERE id=?1 AND asked_at IS NOT NULL", params![id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The last question came to nothing.
    pub async fn conflict_ask_again(&self, id: i64) -> Result<()> {
        self.conn.lock().await.execute("UPDATE conflicts SET asked_at=NULL WHERE id=?1", params![id])?;
        Ok(())
    }

    /// Ask about everything that waits once more.
    pub async fn ask_again(&self, mount_id: u32) -> Result<()> {
        self.conn.lock().await.execute("UPDATE conflicts SET asked_at=NULL WHERE mount_id=?1", params![mount_id])?;
        Ok(())
    }

    /// Has the user been asked about this file, now or before their choice?
    pub async fn has_conflict(&self, inode: Inode) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM conflicts WHERE inode=?1)", params![inode as i64], |r| r.get(0))?)
    }

    /// The safety copy has the content the file had when `c` was read. If the
    /// conflict ended meanwhile and its copy was deleted already, this was
    /// one too many.
    pub async fn conflict_copied(&self, c: &Conflict) -> Result<()> {
        let conn = self.conn.lock().await;
        if conn.execute("UPDATE conflicts SET copied=?2 WHERE id=?1", params![c.id, c.edits])? == 0 {
            conn.execute(
                "INSERT OR IGNORE INTO expiring_copies (mount_id, path, delete_at)
                 SELECT p.mount_id, ?2, 0 FROM file_index p WHERE p.inode=?1
                   AND NOT EXISTS (SELECT 1 FROM file_index f WHERE f.mount_id=p.mount_id AND f.remote_path=?2)",
                params![c.parent as i64, c.copy_path],
            )?;
        }
        Ok(())
    }

    /// The safety copy is not in the cloud any more.
    pub async fn copy_lost(&self, id: i64) -> Result<()> {
        self.conn.lock().await.execute("UPDATE conflicts SET copied=NULL, edits=edits+1 WHERE id=?1", params![id])?;
        Ok(())
    }

    /// After a crash between giving up a name and moving the file away.
    pub async fn readopt_detached(&self, mount_id: u32) -> Result<()> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let files = tx.prepare(
            "SELECT f.inode FROM conflicts c JOIN file_index f ON f.parent_inode=c.parent_inode AND f.name=c.name
             WHERE c.mount_id=?1 AND c.inode IS NULL")?
            .query_map(params![mount_id], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        for f in files { adopt(&tx, f as u64)?; }
        tx.commit()?;
        Ok(())
    }

    /// The file and its newest conflict copy, given either of them.
    pub async fn conflict_pair(&self, row: &FileEntry) -> Result<Option<(FileEntry, FileEntry)>> {
        let is_copy = |e: &FileEntry| e.status == SyncStatus::Conflict && e.cache_path.is_none();
        let siblings = self.list_children(row.mount_id, row.parent).await?;
        if is_copy(row) {
            let name = original_name(&row.name);
            let file = siblings.into_iter().find(|e| !is_copy(e) && Some(&e.name) == name.as_ref());
            return Ok(file.map(|f| (f, row.clone())));
        }
        let copy = siblings.into_iter()
            .filter(|e| is_copy(e) && original_name(&e.name).as_deref() == Some(row.name.as_str()))
            .max_by_key(|e| (e.mtime, e.inode));
        Ok(copy.map(|c| (row.clone(), c)))
    }

    /// The waiting file is being deleted (its row goes) or renamed (it
    /// becomes a new file of its own). The conflict stays with the name.
    pub async fn detach_conflict(&self, inode: Inode, deleted: bool) -> Result<bool> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE conflicts SET inode=NULL, parent_inode=f.parent_inode, name=f.name,
                    detached_at=unixepoch(), deleted=?2,
                    base_hash=(SELECT object_hash FROM base_versions b WHERE b.inode=?1),
                    base_size=(SELECT file_size FROM base_versions b WHERE b.inode=?1)
             FROM file_index f WHERE conflicts.inode=?1 AND f.inode=?1 AND f.status='conflict'",
            params![inode as i64, deleted],
        )?;
        if n == 0 { return Ok(false); }
        if deleted {
            tx.execute("DELETE FROM file_index WHERE inode=?1", params![inode as i64])?;
        } else {
            tx.execute(
                "UPDATE file_index SET status='dirty', etag=NULL, remote_item_id=NULL, upload_tried=0 WHERE inode=?1",
                params![inode as i64],
            )?;
            tx.execute("DELETE FROM base_versions WHERE inode=?1", params![inode as i64])?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Nobody took the name again: show the cloud version there, if there
    /// still is one. False if a file has taken it in the meantime.
    pub async fn restore_detached(&self, c: &Conflict, there: Option<&RemoteMetadata>) -> Result<bool> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let still: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM conflicts WHERE id=?1 AND inode IS NULL)",
            params![c.id], |r| r.get(0))?;
        if !still { return Ok(false); }
        if let Some(m) = there {
            // The folder may have been renamed since `c` was read.
            tx.execute(
                &format!("INSERT OR IGNORE INTO file_index
                   (mount_id, parent_inode, name, remote_path, kind, size, mtime, etag, status, local_change_at)
                 SELECT c.mount_id, c.parent_inode, c.name, {DETACHED_PATH}, 'file', ?2, ?3, ?4, 'remote', unixepoch()
                 FROM conflicts c JOIN file_index p ON p.inode=c.parent_inode WHERE c.id=?1"),
                params![c.id, m.size as i64, to_unix(m.mtime), m.etag],
            )?;
        }
        close(&tx, "id=?1", c.id, c.deleted)?;
        tx.commit()?;
        Ok(true)
    }

    /// The user keeps the local version: a normal upload, which still checks
    /// that the cloud has what the user was shown. The conflict and its copy
    /// go once that upload has arrived.
    pub async fn keep_mine(&self, c: &Conflict) -> Result<bool> {
        let conn = self.conn.lock().await;
        Ok(conn.execute(
            "UPDATE file_index SET status='dirty', etag=COALESCE(?2, etag) WHERE inode=?1 AND status='conflict'",
            params![c.inode.map(|i| i as i64), c.remote_etag],
        )? > 0)
    }

    /// The user keeps the cloud version: the local one is outdated now and is
    /// replaced when the file is next opened. `keep_copy` keeps both.
    /// False if the file was edited after `c` was read.
    pub async fn keep_cloud(&self, c: &Conflict, there: &RemoteMetadata, keep_copy: Option<&RemoteMetadata>) -> Result<bool> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE file_index SET status='stale', etag=?2, size=?3, mtime=?4, local_change_at=unixepoch()
             WHERE inode=?1 AND status='conflict'
               AND EXISTS (SELECT 1 FROM conflicts c WHERE c.inode=?1 AND c.edits=?5)",
            params![c.inode.map(|i| i as i64), there.etag, there.size as i64, to_unix(there.mtime), c.edits],
        )?;
        if n == 0 { return Ok(false); }
        close(&tx, "id=?1", c.id, false)?;
        if let Some(copy) = keep_copy {
            tx.execute("DELETE FROM expiring_copies WHERE mount_id=(SELECT mount_id FROM file_index WHERE inode=?1) AND path=?2",
                params![c.inode.map(|i| i as i64), c.copy_path])?;
            let name = c.copy_path.rsplit('/').next().unwrap_or(&c.copy_path);
            tx.execute(
                "INSERT INTO file_index (mount_id, parent_inode, name, remote_path, kind, size, mtime, etag, status, local_change_at)
                 SELECT mount_id, parent_inode, ?2, ?3, 'file', ?4, ?5, ?6, 'conflict', unixepoch() FROM file_index WHERE inode=?1",
                params![c.inode.map(|i| i as i64), name, c.copy_path, copy.size as i64, to_unix(copy.mtime), copy.etag],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// The cloud file is gone and the user agrees. Returns false if the file
    /// was edited after `c` was read.
    pub async fn keep_deleted(&self, c: &Conflict) -> Result<bool> {
        let conn = self.conn.lock().await;
        // The copy stays for a while: this is a delete like any other.
        Ok(conn.execute(
            "DELETE FROM file_index WHERE inode=?1 AND status='conflict'
               AND EXISTS (SELECT 1 FROM conflicts c WHERE c.inode=?1 AND c.edits=?2)",
            params![c.inode.map(|i| i as i64), c.edits],
        )? > 0)
    }

    /// The cloud has our bytes after all.
    pub async fn close_equal(&self, c: &Conflict, there: &RemoteMetadata) -> Result<bool> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE file_index SET status='cached', etag=?2, mtime=?3, local_change_at=unixepoch()
             WHERE inode=?1 AND status='conflict'
               AND EXISTS (SELECT 1 FROM conflicts c WHERE c.inode=?1 AND c.edits=?4)",
            params![c.inode.map(|i| i as i64), there.etag, to_unix(there.mtime), c.edits],
        )?;
        if n > 0 { close(&tx, "id=?1", c.id, false)?; }
        tx.commit()?;
        Ok(n > 0)
    }

    /// The user wants the version in a conflict copy back. Its content is at
    /// `cache_path` already; the copy goes once that has been uploaded.
    pub async fn restore_copy(
        &self, inode: Inode, copy: Inode, cache_path: &std::path::Path, size: u64, there: Option<&RemoteMetadata>,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE file_index SET status='dirty', cache_path=?2, cache_size=?3, size=?3, etag=COALESCE(?4, etag)
             WHERE inode=?1 AND status IN ('remote','cached','stale')",
            params![inode as i64, cache_path.to_str(), size as i64, there.and_then(|m| m.etag.as_deref())],
        )?;
        if n == 0 { return Ok(false); }
        tx.execute(
            "INSERT INTO conflicts (mount_id, inode, copy_path, copied, asked_at)
             SELECT mount_id, ?1, remote_path, 1, unixepoch() FROM file_index WHERE inode=?2",
            params![inode as i64, copy as i64],
        )?;
        tx.execute("DELETE FROM file_index WHERE inode=?1", params![copy as i64])?;
        tx.commit()?;
        Ok(true)
    }

    /// Forget a conflict copy and have it deleted in the cloud.
    pub async fn drop_copy(&self, copy: Inode) -> Result<()> {
        let mut conn = self.conn.lock().await;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO expiring_copies (mount_id, path, delete_at)
             SELECT mount_id, remote_path, 0 FROM file_index WHERE inode=?1", params![copy as i64])?;
        tx.execute("DELETE FROM file_index WHERE inode=?1", params![copy as i64])?;
        tx.commit()?;
        Ok(())
    }

    pub async fn expired_copies(&self, mount_id: u32) -> Result<Vec<String>> {
        let conn = self.conn.lock().await;
        let v = conn.prepare("SELECT path FROM expiring_copies WHERE mount_id=?1 AND delete_at <= unixepoch() LIMIT 100")?
            .query_map(params![mount_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }

    pub async fn copy_deleted(&self, mount_id: u32, path: &str) -> Result<()> {
        self.conn.lock().await.execute(
            "DELETE FROM expiring_copies WHERE mount_id=?1 AND path=?2", params![mount_id, path])?;
        Ok(())
    }

    /// Deleting it failed; try again later.
    pub async fn postpone_copy(&self, mount_id: u32, path: &str, secs: i64) -> Result<()> {
        self.conn.lock().await.execute(
            "UPDATE expiring_copies SET delete_at=unixepoch()+?3 WHERE mount_id=?1 AND path=?2",
            params![mount_id, path, secs])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{tests::setup_db_with_mount, NewFileEntry};
    use crate::types::FileKind;

    fn cloud(etag: &str, size: u64) -> RemoteMetadata {
        RemoteMetadata {
            path: "a.txt".into(), name: "a.txt".into(), size, mtime: from_unix(1000), is_dir: false,
            etag: Some(etag.into()), checksum: None, mime_type: None, item_id: None,
        }
    }

    async fn add(db: &StateDb, mid: u32, parent: Inode, name: &str) -> Inode {
        let dir = db.get_by_inode(parent).await.unwrap().unwrap().remote_path;
        let path = if dir == "/" { name.to_owned() } else { format!("{dir}/{name}") };
        db.insert_file(&NewFileEntry {
            mount_id: mid, parent, name: name.into(), remote_path: path, kind: FileKind::File, size: 3,
            mtime: from_unix(1), etag: Some("base".into()), status: SyncStatus::Dirty,
            cache_path: Some(format!("/c/{name}").into()), cache_size: Some(3),
        }).await.unwrap()
    }

    async fn waiting() -> (StateDb, u32, Inode, Inode) {
        let (db, mid, root) = setup_db_with_mount().await;
        let f = add(&db, mid, root, "a.txt").await;
        assert!(db.open_conflict(f, "a.txt", &cloud("theirs", 9), "copies/a").await.unwrap());
        (db, mid, root, f)
    }

    async fn status(db: &StateDb, i: Inode) -> SyncStatus { db.get_by_inode(i).await.unwrap().unwrap().status }

    #[tokio::test]
    async fn edits_keep_it_waiting_and_outdate_the_copy() {
        let (db, _, _, f) = waiting().await;
        let c = db.conflict_of(f).await.unwrap().unwrap();
        assert!(!c.copy_is_current());
        db.conflict_copied(&c).await.unwrap();
        assert!(db.conflict_of(f).await.unwrap().unwrap().copy_is_current());
        db.set_dirty_size(f, 10).await.unwrap();
        assert_eq!(status(&db, f).await, SyncStatus::Conflict);
        assert!(!db.conflict_of(f).await.unwrap().unwrap().copy_is_current());
        // An edit made while a copy was under way isn't in that copy.
        let c = db.conflict_of(f).await.unwrap().unwrap();
        db.set_dirty_with_cache_path(f, "/c/a.txt".as_ref(), 0).await.unwrap();
        db.conflict_copied(&c).await.unwrap();
        assert_eq!(status(&db, f).await, SyncStatus::Conflict);
        assert!(!db.conflict_of(f).await.unwrap().unwrap().copy_is_current());
    }

    /// The poller can list the replaced file again just before the rename.
    #[tokio::test]
    async fn a_rename_replaces_what_the_poller_just_put_there() {
        let (db, mid, root) = setup_db_with_mount().await;
        let new = |name: &str, kind| NewFileEntry {
            mount_id: mid, parent: root, name: name.into(), remote_path: name.into(), kind, size: 3,
            mtime: from_unix(1), etag: Some("old".into()), status: SyncStatus::Remote, cache_path: None, cache_size: None,
        };
        let tmp = add(&db, mid, root, "tmp").await;
        let listed = db.insert_file(&new("doc", FileKind::File)).await.unwrap();
        db.rename_entry(tmp, root, "doc", "doc", Some("/c/doc".as_ref())).await.unwrap();
        assert!(db.get_by_inode(listed).await.unwrap().is_none());
        assert_eq!(db.get_by_remote_path(mid, "doc").await.unwrap().unwrap().inode, tmp);

        let dir = db.insert_file(&new("d1", FileKind::Directory)).await.unwrap();
        let listed = db.insert_file(&new("d2", FileKind::Directory)).await.unwrap();
        db.rename_dir(mid, dir, root, "d2", "d1", "d2", None).await.unwrap();
        assert!(db.get_by_inode(listed).await.unwrap().is_none());

        // Never something with content of its own.
        let other = add(&db, mid, root, "other").await;
        db.rename_entry(other, root, "doc", "doc", None).await.unwrap_err();
        let full = db.insert_file(&new("d3", FileKind::Directory)).await.unwrap();
        add(&db, mid, full, "x").await;
        db.rename_dir(mid, dir, root, "d3", "d2", "d3", None).await.unwrap_err();
        assert!(db.get_by_inode(tmp).await.unwrap().is_some() && db.get_by_inode(full).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_upload_that_ends_late_does_not_end_the_conflict() {
        let (db, _, _, f) = waiting().await;
        assert!(!db.set_uploaded(f, 3, Some("x"), from_unix(5), 3).await.unwrap());
        assert_eq!(status(&db, f).await, SyncStatus::Conflict);
        assert!(!db.claim_upload(f).await.unwrap());
        assert!(!db.claim_eviction(f).await.unwrap());
    }

    #[tokio::test]
    async fn a_new_file_at_a_deleted_name_takes_the_conflict_over() {
        let (db, mid, root, f) = waiting().await;
        db.set_base_hash(f, mid, "hash", 3).await.unwrap();
        assert!(db.detach_conflict(f, true).await.unwrap());
        assert!(db.get_by_inode(f).await.unwrap().is_none());
        assert!(db.has_detached(root).await.unwrap() && db.is_detached(root, "a.txt").await.unwrap());
        assert!(db.active_tombstones(mid).await.unwrap().contains(&"a.txt".to_string()));
        let other = add(&db, mid, root, "b.txt").await;
        assert_eq!(status(&db, other).await, SyncStatus::Dirty);
        let new = add(&db, mid, root, "a.txt").await;
        assert_eq!(status(&db, new).await, SyncStatus::Conflict);
        let c = db.conflict_of(new).await.unwrap().unwrap();
        assert_eq!((c.remote_etag.as_deref(), c.copy_path.as_str()), (Some("theirs"), "copies/a"));
        assert_eq!(db.get_base_hash(new, mid).await.unwrap().as_deref(), Some("hash"));
        assert!(!db.has_detached(root).await.unwrap());
    }

    #[tokio::test]
    async fn a_file_renamed_away_is_a_new_file_and_one_renamed_there_waits() {
        let (db, mid, root, f) = waiting().await;
        assert!(db.detach_conflict(f, false).await.unwrap());
        db.rename_entry(f, root, "mine.txt", "mine.txt", Some("/c/mine.txt".as_ref())).await.unwrap();
        let e = db.get_by_inode(f).await.unwrap().unwrap();
        assert_eq!((e.status, e.etag), (SyncStatus::Dirty, None));
        let tmp = add(&db, mid, root, "a.tmp").await;
        db.rename_entry(tmp, root, "a.txt", "a.txt", Some("/c/a.txt".as_ref())).await.unwrap();
        assert_eq!(status(&db, tmp).await, SyncStatus::Conflict);
        assert_eq!(db.conflicts(mid).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_free_name_follows_its_folder_and_gets_the_cloud_version_back() {
        let (db, mid, root) = setup_db_with_mount().await;
        let dir = db.upsert_remote_file(mid, root, "d", "d", FileKind::Directory, 0, from_unix(1), None).await.unwrap();
        let f = add(&db, mid, dir, "a.txt").await;
        db.open_conflict(f, "d/a.txt", &cloud("theirs", 9), "copies/a").await.unwrap();
        db.detach_conflict(f, true).await.unwrap();
        db.rename_dir(mid, dir, root, "e", "d", "e", None).await.unwrap();
        assert!(db.detached_conflicts(mid, DETACHED_SECS).await.unwrap().is_empty());
        let c = db.detached_conflicts(mid, 0).await.unwrap().pop().unwrap();
        assert_eq!(c.path, "e/a.txt");
        assert!(db.restore_detached(&c, Some(&cloud("newer", 11))).await.unwrap());
        let e = db.get_by_remote_path(mid, "e/a.txt").await.unwrap().unwrap();
        assert_eq!((e.status, e.size, e.etag.as_deref()), (SyncStatus::Remote, 11, Some("newer")));
        // The deleted version's copy stays for a while.
        assert!(db.expired_copies(mid).await.unwrap().is_empty());
        assert!(!db.restore_detached(&c, None).await.unwrap());
    }

    #[tokio::test]
    async fn keep_mine_uploads_normally_and_ends_when_that_arrived() {
        let (db, mid, _, f) = waiting().await;
        let c = db.conflict_of(f).await.unwrap().unwrap();
        assert!(db.keep_mine(&c).await.unwrap());
        let e = db.get_by_inode(f).await.unwrap().unwrap();
        assert_eq!((e.status, e.etag.as_deref()), (SyncStatus::Dirty, Some("theirs")));
        assert!(db.expired_copies(mid).await.unwrap().is_empty(), "copy must outlive the upload");
        db.claim_upload(f).await.unwrap();
        // The cloud changed yet again: wait again, with the same copy.
        assert!(db.open_conflict(f, "a.txt", &cloud("third", 12), "copies/other").await.unwrap());
        let c = db.conflict_of(f).await.unwrap().unwrap();
        assert_eq!((c.remote_etag.as_deref(), c.copy_path.as_str(), c.asked_at), (Some("third"), "copies/a", None));
        db.keep_mine(&c).await.unwrap();
        db.claim_upload(f).await.unwrap();
        assert!(db.set_uploaded(f, 3, Some("ours"), from_unix(5), 3).await.unwrap());
        assert_eq!(db.expired_copies(mid).await.unwrap(), ["copies/a"]);
        db.copy_deleted(mid, "copies/a").await.unwrap();
        assert!(db.expired_copies(mid).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn keep_cloud_and_keep_both_refuse_after_an_edit() {
        let (db, mid, _, f) = waiting().await;
        let old = db.conflict_of(f).await.unwrap().unwrap();
        db.set_dirty_size(f, 7).await.unwrap();
        assert!(!db.keep_cloud(&old, &cloud("theirs", 9), None).await.unwrap());
        assert!(!db.keep_deleted(&old).await.unwrap());
        assert_eq!(status(&db, f).await, SyncStatus::Conflict);
        let c = db.conflict_of(f).await.unwrap().unwrap();
        assert!(db.keep_cloud(&c, &cloud("theirs", 9), Some(&cloud("copy", 7))).await.unwrap());
        let e = db.get_by_inode(f).await.unwrap().unwrap();
        assert_eq!((e.status, e.size, e.etag.as_deref()), (SyncStatus::Stale, 9, Some("theirs")));
        let copy = db.get_by_remote_path(mid, "copies/a").await.unwrap().unwrap();
        assert_eq!((copy.status, copy.cache_path, copy.size), (SyncStatus::Conflict, None, 7));
        assert!(db.conflicts(mid).await.unwrap().is_empty());
        let conn = db.raw_conn().await;
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM expiring_copies", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "a copy the user keeps must not expire");
    }

    #[tokio::test]
    async fn the_cloud_changing_or_losing_the_file_is_noticed_once() {
        let (db, mid, root, f) = waiting().await;
        let report = |etag: &'static str, size, t| db.upsert_remote_file_by_id_or_path(
            mid, root, "a.txt", "a.txt", FileKind::File, size, from_unix(t), Some(etag), None, 0);
        report("theirs", 9, 1000).await.unwrap();
        report("other-kind-of-checksum", 9, 1000).await.unwrap();
        assert!(db.conflicts_to_recheck(mid).await.unwrap().is_empty());
        report("newest", 12, 2000).await.unwrap();
        let c = db.conflicts_to_recheck(mid).await.unwrap().pop().unwrap();
        db.set_conflict_remote(c.id, Some(&cloud("newest", 12))).await.unwrap();
        assert!(db.conflicts_to_recheck(mid).await.unwrap().is_empty());
        assert!(db.remove_remote_tree(f).await.unwrap().is_empty(), "a waiting file stays");
        assert_eq!(db.conflicts_to_recheck(mid).await.unwrap().len(), 1);
        db.set_conflict_remote(c.id, None).await.unwrap();
        let c = db.conflict_of(f).await.unwrap().unwrap();
        assert!(c.remote_gone && c.shows(None) && !c.shows(Some(&cloud("newest", 12))));
        // Missing from a full listing as well.
        db.set_conflict_remote(c.id, Some(&cloud("newest", 12))).await.unwrap();
        db.delete_stale_entries_before(mid, 5, i64::MAX).await.unwrap();
        assert_eq!(db.conflicts_to_recheck(mid).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_cloud_file_renamed_elsewhere_is_shown_there() {
        let (db, mid, root, f) = waiting().await;
        db.set_item_id_if_absent(f, "id1").await.unwrap();
        let new = db.upsert_remote_file_by_id_or_path(
            mid, root, "b.txt", "b.txt", FileKind::File, 9, from_unix(1000), Some("theirs"), Some("id1"), 0).await.unwrap();
        assert_ne!(new, f);
        assert_eq!(status(&db, f).await, SyncStatus::Conflict);
        assert_eq!(db.conflicts_to_recheck(mid).await.unwrap().len(), 1);
        assert_eq!(db.get_by_remote_path(mid, "b.txt").await.unwrap().unwrap().inode, new);
    }

    #[test]
    fn copies_know_their_original() {
        let name = |n| original_name(n).unwrap_or_default();
        assert_eq!(name("a.conflict.20250101T000000Z.deadbeef.txt"), "a.txt");
        assert_eq!(name("a.conflict.20250101T000000Z.deadbeef"), "a");
        assert_eq!(name("a.tar.conflict.20250101T000000Z.deadbeef.gz"), "a.tar.gz");
        assert_eq!(name("a.txt") + &name("a.conflict.txt"), "");
    }

    #[tokio::test]
    async fn a_copy_can_be_put_back_or_dropped() {
        let (db, mid, root) = setup_db_with_mount().await;
        let f = db.upsert_remote_file(mid, root, "a.txt", "a.txt", FileKind::File, 9, from_unix(1), Some("t")).await.unwrap();
        let copy = db.insert_file(&NewFileEntry {
            mount_id: mid, parent: root, name: "a.conflict.1.txt".into(), remote_path: "copies/a".into(),
            kind: FileKind::File, size: 3, mtime: from_unix(1), etag: None, status: SyncStatus::Conflict,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        assert!(db.restore_copy(f, copy, "/c/a.txt".as_ref(), 3, Some(&cloud("now", 9))).await.unwrap());
        assert!(db.get_by_inode(copy).await.unwrap().is_none());
        assert!(db.expired_copies(mid).await.unwrap().is_empty());
        assert!(db.conflicts(mid).await.unwrap().is_empty(), "already decided");
        db.claim_upload(f).await.unwrap();
        db.set_uploaded(f, 3, Some("ours"), from_unix(5), 3).await.unwrap();
        assert_eq!(db.expired_copies(mid).await.unwrap(), ["copies/a"]);
    }
}
