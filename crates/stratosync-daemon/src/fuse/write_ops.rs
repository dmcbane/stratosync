#![allow(unused_imports, dead_code)]
/// Phase 2 FUSE write operations.
///
/// These are split into a separate file to keep fuse/mod.rs readable.
/// They are `impl`-ed on `StratoFs` via a trait and called from the
/// main `Filesystem` impl.
///
/// Write flow:
///   write()   → pwrite(cache_fd) → mark DIRTY → debounce timer starts
///   close()   → short debounce
///   fsync()   → immediate upload (blocks until complete)
///   create()  → new cache file + new DB entry + DIRTY
///   mkdir(), unlink(), rmdir(), rename()
///             → recorded in `sync::remote_ops`, applied to the DB at once
///               and to the cloud in order, in the background
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::Result;
use dashmap::DashMap;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tracing::{debug, error, warn};

use stratosync_core::{
    state::{NewFileEntry, StateDb},
    types::{FileEntry, FileKind, Inode, SyncError, SyncStatus},
    backend::Backend,
    GlobSet,
};
use crate::sync::{upload_queue::{UploadQueue, UploadTrigger}, OpenTable, RemoteOps};

/// Map IO errors to appropriate FUSE errno. Distinguishes disk-full from generic IO.
fn io_errno(e: &std::io::Error) -> libc::c_int {
    match e.raw_os_error() {
        Some(libc::ENOSPC) => libc::ENOSPC,
        Some(libc::EDQUOT) => libc::ENOSPC,
        Some(code)         => code,
        None               => libc::EIO,
    }
}

/// Where to keep this file's local copy: normally the cache folder mirrors
/// the cloud's layout. If another file's copy still sits there (its rename
/// didn't move it), use a unique name instead of overwriting it.
pub async fn pick_cache_path(
    db: &StateDb, mount_id: u32, cache_dir: &Path, remote_path: &str, inode: Option<Inode>,
) -> Result<PathBuf, libc::c_int> {
    let path = safe_cache_path(cache_dir, remote_path)?;
    let owner = db.cache_path_owner(mount_id, &path).await.map_err(|e| {
        error!("cache path lookup: {e}"); libc::EIO
    })?;
    if owner.is_none() || owner == inode { return Ok(path); }
    let unique = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    Ok(cache_dir.join(".meta").join("alt").join(unique.to_string()))
}

async fn create_parent(path: &Path) -> Result<(), libc::c_int> {
    match path.parent() {
        Some(dir) => tokio::fs::create_dir_all(dir).await.map_err(|e| io_errno(&e)),
        None      => Ok(()),
    }
}

fn db_errno(what: &'static str) -> impl Fn(anyhow::Error) -> libc::c_int {
    move |e| { error!("{what}: {e:#}"); libc::EIO }
}

/// Run blocking file work off the async threads.
pub async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(std::io::Error::other)?
}

// ── write ─────────────────────────────────────────────────────────────────────

pub async fn handle_write(
    fh:         u64,
    offset:     i64,
    data:       Vec<u8>,
    open_files: &Arc<DashMap<u64, super::OpenFile>>,
    hydrator:   &super::Hydrator,
    queue:      &Arc<UploadQueue>,
) -> Result<u32, libc::c_int> {
    use std::os::unix::fs::FileExt;
    let (inode, handle) = {
        let e = open_files.get(&fh).ok_or(libc::EBADF)?;
        (e.inode, e.file.clone())
    };
    let written = data.len() as u32;
    let data = Arc::new(data);
    let mut misses = 0;
    let db = &hydrator.db;
    loop {
        let row = db.get_by_inode(inode).await.map_err(db_errno("write"))?;
        let Some(row) = row else {
            // Deleted while open: the data only has to live until close.
            let file = handle.ok_or(libc::EIO)?;
            blocking(move || file.write_all_at(&data, offset as u64)).await.map_err(|e| io_errno(&e))?;
            return Ok(written);
        };
        if row.status == SyncStatus::Conflict && row.cache_path.is_none() { return Err(libc::EACCES); }
        if !row.status.has_local_data() {
            // Changing part of a file needs the rest of it first.
            hydrator.ensure_local(inode).await.map_err(|e| super::errno(&e))?;
        }
        let _lock = hydrator.open.lock(inode).await;
        let row = db.get_by_inode(inode).await.map_err(db_errno("write"))?;
        let Some((true, Some(path))) = row.map(|r| (r.status.has_local_data(), r.cache_path)) else { continue };
        let bytes = Arc::clone(&data);
        let size = match blocking(move || {
            let file = std::fs::OpenOptions::new().write(true).open(&path)?;
            file.write_all_at(&bytes, offset as u64)?;
            Ok(file.metadata()?.len())
        }).await {
            Ok(size) => size,
            // A folder rename moves the files first and updates their rows
            // right after. Look again.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && misses < 20 => {
                misses += 1;
                drop(_lock);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            Err(e) => { error!(inode, "write to cache: {e}"); return Err(io_errno(&e)); }
        };
        // Without this the change would never upload, so it must not pass silently.
        db.set_dirty_size(inode, size).await.map_err(db_errno("recording write"))?;
        drop(_lock);
        queue.enqueue(UploadTrigger::Write { inode }).await;
        return Ok(written);
    }
}

// ── truncate ──────────────────────────────────────────────────────────────────

pub async fn handle_truncate(
    inode: Inode, new_size: u64, hydrator: &super::Hydrator, queue: &Arc<UploadQueue>,
) -> Result<(), SyncError> {
    let db = &hydrator.db;
    let gone = || SyncError::NotFound(format!("inode {inode}"));
    if new_size > 0 {
        // Keeping part of the content means having it.
        hydrator.ensure_local(inode).await?;
    }
    {
        // Under the lock, so a download finishing right now either lands
        // before the truncation or finds the row dirty and is dropped.
        let _lock = hydrator.open.lock(inode).await;
        let row = db.get_by_inode(inode).await?.ok_or_else(gone)?;
        let path = match row.cache_path {
            Some(p) => p,
            None => pick_cache_path(db, row.mount_id, &hydrator.cache_dir, &row.remote_path, Some(inode)).await
                .map_err(|e| SyncError::Io(std::io::Error::from_raw_os_error(e)))?,
        };
        if row.status.has_local_data() && row.size == new_size { return Ok(()); }
        create_parent(&path).await.map_err(|e| SyncError::Io(std::io::Error::from_raw_os_error(e)))?;
        let p = path.clone();
        blocking(move || std::fs::OpenOptions::new().write(true).create(true).truncate(false)
            .open(p)?.set_len(new_size)).await?;
        db.set_dirty_with_cache_path(inode, &path, new_size).await?;
    }
    queue.enqueue(UploadTrigger::Write { inode }).await;
    Ok(())
}

// ── fsync ─────────────────────────────────────────────────────────────────────

pub async fn handle_fsync(
    fh:         u64,
    open_files: &Arc<DashMap<u64, super::OpenFile>>,
    queue:      &Arc<UploadQueue>,
) -> Result<(), libc::c_int> {
    let entry = open_files.get(&fh).ok_or(libc::EBADF)?;
    queue.enqueue(UploadTrigger::Fsync { inode: entry.inode }).await;
    Ok(())
}

// ── release (close) ───────────────────────────────────────────────────────────

pub async fn handle_release(
    fh:         u64,
    open:       &OpenTable,
    open_files: &Arc<DashMap<u64, super::OpenFile>>,
    db:         &Arc<StateDb>,
    queue:      &Arc<UploadQueue>,
) {
    if let Some((_, entry)) = open_files.remove(&fh) {
        open.closed(entry.inode, entry.writer);
        // If dirty, trigger close-debounce upload
        let dirty = match db.get_by_inode(entry.inode).await {
            // Waiting for the user's choice: its safety copy may need an update.
            Ok(fe) => fe.is_some_and(|fe| fe.status == SyncStatus::Dirty
                || (entry.writer && fe.status == SyncStatus::Conflict && fe.cache_path.is_some())),
            // The queue checks again. Better once too often than never.
            Err(e) => { error!(inode = entry.inode, "after close: {e:#}"); true }
        };
        if dirty { queue.enqueue(UploadTrigger::Close { inode: entry.inode }).await; }
    }
}

// ── create ────────────────────────────────────────────────────────────────────

pub async fn handle_create(
    parent:       Inode,
    name:         &str,
    mount_id:     u32,
    db:           &Arc<StateDb>,
    cache_dir:    &Path,
    open:         &OpenTable,
    open_files:   &Arc<DashMap<u64, super::OpenFile>>,
    next_fh:      &Arc<std::sync::atomic::AtomicU64>,
    ignore:       &GlobSet,
) -> Result<(Inode, u64), libc::c_int> {
    validate_filename(name)?;

    let parent_entry = db.get_by_inode(parent).await
        .map_err(io_error)?
        .ok_or(libc::ENOENT)?;

    let remote_path = join_remote(&parent_entry.remote_path, name);

    // Selective sync: refuse creates of names that would never be synced.
    // EPERM (not ENOENT) so callers see a clear "not permitted" rather than
    // thinking the parent vanished — and so apps don't silently lose data
    // into an untracked file.
    if ignore.is_match(&remote_path) {
        return Err(libc::EPERM);
    }

    let cache_path = pick_cache_path(db, mount_id, cache_dir, &remote_path, None).await?;

    // Create the empty cache file
    create_parent(&cache_path).await?;
    let path = cache_path.clone();
    let file = blocking(move || std::fs::OpenOptions::new()
        .read(true).write(true).create(true).truncate(true).open(path)).await
        .map_err(|e| io_errno(&e))?;

    // Insert DB entry (DIRTY — will upload on close/fsync)
    let inode = db.insert_file(&NewFileEntry {
        mount_id,
        parent,
        name:        name.to_owned(),
        remote_path: remote_path.clone(),
        kind:        FileKind::File,
        size:        0,
        mtime:       SystemTime::now(),
        etag:        None,
        status:      SyncStatus::Dirty,
        cache_path:  Some(cache_path.clone()),
        cache_size:  Some(0),
    }).await.map_err(io_error)?;

    // No dir invalidation needed — the DB insert above already makes this
    // file visible in list_children. The poller handles remote changes.

    // Allocate file handle
    let fh = next_fh.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    open.opened(inode, true);
    open_files.insert(fh, super::OpenFile { inode, writer: true, file: Some(Arc::new(file)) });

    Ok((inode, fh))
}

// ── mkdir ─────────────────────────────────────────────────────────────────────

pub async fn handle_mkdir(
    parent:   Inode,
    name:     &str,
    mount_id: u32,
    db:       &Arc<StateDb>,
    ops:      &RemoteOps,
    ignore:   &GlobSet,
) -> Result<Inode, libc::c_int> {
    validate_filename(name)?;

    let parent_entry = db.get_by_inode(parent).await
        .map_err(io_error)?
        .ok_or(libc::ENOENT)?;

    let remote_path = join_remote(&parent_entry.remote_path, name);

    // Selective sync: same reasoning as handle_create — block creation of
    // a directory whose path matches the ignore set, so users don't silently
    // accumulate untracked subtrees.
    if ignore.is_match(&remote_path) {
        return Err(libc::EPERM);
    }

    if db.is_detached(parent, name).await.map_err(db_errno("mkdir"))? { return Err(libc::EBUSY); }

    // Insert DB entry immediately so the directory is visible in listings
    let inode = db.insert_file(&NewFileEntry {
        mount_id,
        parent,
        name:        name.to_owned(),
        remote_path: remote_path.clone(),
        kind:        FileKind::Directory,
        size:        0,
        mtime:       SystemTime::now(),
        etag:        None,
        status:      SyncStatus::Cached,
        cache_path:  None,
        cache_size:  None,
    }).await.map_err(io_error)?;

    // Brand new, so it is known to be empty: no need to ask the cloud.
    db.mark_dir_listed(inode).await.map_err(db_errno("mkdir"))?;
    ops.push("mkdir", &remote_path, None).await.map_err(db_errno("mkdir"))?;

    Ok(inode)
}

// ── unlink ────────────────────────────────────────────────────────────────────

pub async fn handle_unlink(
    parent:    Inode,
    name:      &str,
    mount_id:  u32,
    db:        &Arc<StateDb>,
    ops:       &RemoteOps,
    open:      &OpenTable,
    cache_dir: &Path,
) -> Result<(), libc::c_int> {
    let entry = db.get_by_parent_name(mount_id, parent, name).await
        .map_err(io_error)?
        .ok_or(libc::ENOENT)?;

    if entry.kind == FileKind::Directory { return Err(libc::EISDIR); }

    // An upload can't start between this check and the removal.
    let _lock = open.lock(entry.inode).await;
    let entry = db.get_by_inode(entry.inode).await.map_err(db_errno("unlink"))?.ok_or(libc::ENOENT)?;

    // A file with an undecided conflict: the cloud has someone else's version,
    // which stays. `sync::decisions` brings it back, unless a program is
    // saving by deleting and creating.
    if !db.detach_conflict(entry.inode, true).await.map_err(db_errno("unlink"))? {
        // Record the cloud delete before forgetting the file.
        if maybe_in_cloud(db, &entry).await? {
            ops.push("delete", &entry.remote_path, None).await.map_err(db_errno("unlink"))?;
        }
        db.delete_entry(entry.inode).await.map_err(db_errno("unlink"))?;
    }

    // ENOENT is acceptable (file may not have been hydrated).
    if let Some(cp) = &entry.cache_path {
        if let Err(e) = tokio::fs::remove_file(cp).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(inode = entry.inode, path = ?cp, "cache file removal failed: {e}");
            }
        }
    }
    super::header_cache::invalidate_header(cache_dir, entry.inode).await;
    Ok(())
}

/// Could the cloud have something at this entry's path? Only a new file
/// whose upload was never even started is known not to be there.
async fn maybe_in_cloud(db: &StateDb, entry: &FileEntry) -> Result<bool, libc::c_int> {
    Ok(entry.status != SyncStatus::Dirty || entry.etag.is_some()
        || db.upload_tried(entry.inode).await.map_err(db_errno("upload state"))?)
}

// ── rmdir ─────────────────────────────────────────────────────────────────────

pub async fn handle_rmdir(
    parent:   Inode,
    name:     &str,
    mount_id: u32,
    db:       &Arc<StateDb>,
    ops:      &RemoteOps,
) -> Result<(), libc::c_int> {
    let entry = db.get_by_parent_name(mount_id, parent, name).await
        .map_err(io_error)?
        .ok_or(libc::ENOENT)?;

    if entry.kind != FileKind::Directory { return Err(libc::ENOTDIR); }

    // Check for children — refuse to rmdir non-empty
    let children = db.list_children(mount_id, entry.inode).await.map_err(io_error)?;
    if !children.is_empty() || db.has_detached(entry.inode).await.map_err(db_errno("rmdir"))? {
        return Err(libc::ENOTEMPTY);
    }

    ops.push("rmdir", &entry.remote_path, None).await.map_err(db_errno("rmdir"))?;
    db.delete_entry(entry.inode).await.map_err(db_errno("rmdir"))?;
    Ok(())
}

// ── rename ────────────────────────────────────────────────────────────────────

pub async fn handle_rename(
    parent:     Inode,
    name:       &str,
    new_parent: Inode,
    new_name:   &str,
    mount_id:   u32,
    db:         &Arc<StateDb>,
    ops:        &RemoteOps,
    open:       &OpenTable,
    cache_dir:  &Path,
) -> Result<(), libc::c_int> {
    validate_filename(new_name)?;

    let entry = db.get_by_parent_name(mount_id, parent, name).await
        .map_err(io_error)?
        .ok_or(libc::ENOENT)?;

    let new_parent_entry = db.get_by_inode(new_parent).await
        .map_err(io_error)?
        .ok_or(libc::ENOENT)?;

    let new_remote = join_remote(&new_parent_entry.remote_path, new_name);

    if new_remote == entry.remote_path { return Ok(()); }
    let is_dir = entry.kind == FileKind::Directory;
    if is_dir && new_remote.starts_with(&format!("{}/", entry.remote_path)) { return Err(libc::EINVAL); }

    let dest = db.get_by_parent_name(mount_id, new_parent, new_name).await.map_err(db_errno("rename"))?;
    if let Some(d) = &dest {
        match (is_dir, d.kind == FileKind::Directory) {
            (true, false) => return Err(libc::ENOTDIR),
            (false, true) => return Err(libc::EISDIR),
            (true, true) if !db.list_children(mount_id, d.inode).await.map_err(db_errno("rename"))?.is_empty()
                => return Err(libc::ENOTEMPTY),
            (true, true) if db.has_detached(d.inode).await.map_err(db_errno("rename"))? => return Err(libc::ENOTEMPTY),
            _ => {}
        }
    }

    // Keep downloads and writes out while the local copy changes place.
    let _lock = open.lock(entry.inode).await;
    let entry = db.get_by_inode(entry.inode).await.map_err(db_errno("rename"))?.ok_or(libc::ENOENT)?;

    let _dest_lock = match &dest { Some(d) => Some(open.lock(d.inode).await), None => None };
    // The cloud rename must not start before the local one is complete. This
    // also keeps an undecided cloud version from coming back meanwhile.
    let _hold = ops.hold().await;

    // Does the new name belong to a conflict the user has not decided? Then
    // this is a program saving a new version: it takes the conflict over, and
    // the cloud version there must stay. That needs the content locally.
    let dest_waits = match &dest {
        Some(d) => db.conflict_of(d.inode).await.map_err(db_errno("rename"))?.is_some(),
        None => false,
    };
    let name_waits = dest_waits || db.is_detached(new_parent, new_name).await.map_err(db_errno("rename"))?;
    let local = entry.status.has_local_data() && entry.cache_path.is_some();
    if name_waits && (is_dir || !local) { return Err(libc::EBUSY); }

    // If the cloud has (or is about to have) this file, rename it there;
    // that also replaces the destination. Otherwise the coming upload to
    // the new name does it all. Never delete the destination separately:
    // that delete could land after the upload and destroy the new version.
    //
    // A waiting file becomes a new file under its new name. What the cloud
    // has at the old name is someone else's version, and stays there.
    let entry = if db.detach_conflict(entry.inode, false).await.map_err(db_errno("rename"))? {
        db.get_by_inode(entry.inode).await.map_err(db_errno("rename"))?.ok_or(libc::ENOENT)?
    } else { entry };
    let in_cloud = maybe_in_cloud(db, &entry).await?;
    if in_cloud && name_waits {
        ops.push("delete", &entry.remote_path, None).await.map_err(db_errno("rename"))?;
    } else if in_cloud {
        ops.push("rename", &entry.remote_path, Some(&new_remote)).await.map_err(db_errno("rename"))?;
    }

    let mut replaces = None;
    if let Some(d) = &dest {
        if !db.detach_conflict(d.inode, true).await.map_err(db_errno("rename"))? {
            replaces = db.take_entry(d.inode).await.map_err(db_errno("rename"))?;
        }
        super::header_cache::invalidate_header(cache_dir, d.inode).await;
        if let Some(cp) = &d.cache_path {
            if let Err(e) = tokio::fs::remove_file(cp).await {
                if e.kind() != std::io::ErrorKind::NotFound { warn!(path = ?cp, "removing replaced file: {e}"); }
            }
        }
    }

    if is_dir {
        let old_dir = safe_cache_path(cache_dir, &entry.remote_path)?;
        let new_dir = safe_cache_path(cache_dir, &new_remote)?;
        create_parent(&new_dir).await?;
        // Files being uploaded must stay where rclone is reading them.
        // Otherwise, this fails if there is no local copy, or leftovers are in the way. The
        // files then stay where they are, and their rows keep saying so.
        let moved = !ops.uploading_in(&entry.remote_path) && match tokio::fs::rename(&old_dir, &new_dir).await {
            Ok(()) => true,
            Err(e) => { debug!(?old_dir, ?new_dir, "cache folder not moved: {e}"); false }
        };
        return db.rename_dir(
            mount_id, entry.inode, new_parent, new_name, &entry.remote_path, &new_remote,
            moved.then_some((old_dir.as_path(), new_dir.as_path())),
        ).await.map_err(db_errno("rename folder"));
    }

    let cache_path = match &entry.cache_path {
        // rclone is reading it: moving it would ruin the upload.
        Some(old) if ops.is_uploading(entry.inode) => Some(old.clone()),
        Some(old) => {
            let new = pick_cache_path(db, mount_id, cache_dir, &new_remote, Some(entry.inode)).await?;
            create_parent(&new).await?;
            match tokio::fs::rename(old, &new).await {
                Ok(()) => Some(new),
                Err(e) => { warn!(inode = entry.inode, ?old, ?new, "cache rename failed: {e}"); Some(old.clone()) }
            }
        }
        None => None,
    };
    db.rename_entry(entry.inode, new_parent, new_name, &new_remote, cache_path.as_deref()).await
        .map_err(db_errno("rename"))?;
    if !in_cloud {
        db.set_base_etag(mount_id, &new_remote, replaces.as_deref()).await.map_err(db_errno("rename"))?;
    }
    Ok(())
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Validate a filename from a FUSE operation or rclone listing.
/// Rejects path traversal components, embedded slashes, and null bytes.
pub fn validate_filename(name: &str) -> Result<(), libc::c_int> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\0')
    {
        warn!(name, "rejected invalid filename");
        return Err(libc::EINVAL);
    }
    Ok(())
}

/// Construct a cache path and verify it stays within the cache directory.
/// Prevents path traversal via ".." in remote_path components.
pub fn safe_cache_path(cache_dir: &Path, remote_path: &str) -> Result<PathBuf, libc::c_int> {
    let rel = remote_path.trim_start_matches('/');
    let candidate = cache_dir.join(rel);
    // Resolve ".." and symlinks — the canonical path must still be under cache_dir
    // For files that don't exist yet, canonicalize the parent directory
    let check_dir = if candidate.exists() {
        match candidate.canonicalize() {
            Ok(p) => p,
            Err(e) => return Err(io_error(e)),
        }
    } else {
        let parent = candidate.parent().unwrap_or(cache_dir);
        match parent.canonicalize() {
            Ok(p) => p.join(candidate.file_name().unwrap_or_default()),
            Err(_) => candidate.clone(),
        }
    };
    let canon_cache = cache_dir.canonicalize().unwrap_or_else(|_| cache_dir.to_path_buf());
    if !check_dir.starts_with(&canon_cache) {
        warn!(path = ?candidate, "path traversal attempt — escapes cache dir");
        return Err(libc::EACCES);
    }
    Ok(candidate)
}

/// Concatenate a parent remote path with a child name.
/// Returns paths without a leading slash to match rclone's lsjson output.
/// `join_remote("/", "notes.md")` → `"notes.md"`
/// `join_remote("Documents", "notes.md")` → `"Documents/notes.md"`
/// The caller only gets a number, so say here what went wrong.
fn io_error(e: impl std::fmt::Display) -> libc::c_int {
    error!("file operation failed: {e:#}");
    libc::EIO
}

pub fn join_remote(parent: &str, child: &str) -> String {
    let p = parent.trim_matches('/');
    if p.is_empty() {
        child.to_string()
    } else {
        format!("{p}/{child}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use stratosync_core::{
        backend::mock::MockBackend,
        types::FUSE_ROOT_INODE,
        Glob, GlobSetBuilder,
    };

    async fn setup(patterns: &[&str]) -> (
        Arc<StateDb>,
        u32,
        Arc<dyn Backend>,
        tempfile::TempDir,
        Arc<DashMap<u64, super::super::OpenFile>>,
        Arc<AtomicU64>,
        GlobSet,
    ) {
        let db = Arc::new(StateDb::in_memory().unwrap());
        db.migrate().await.unwrap();
        let mid = db.upsert_mount("t", "mock:/", "/mnt/t", "/tmp/c", 1<<30, 60).await.unwrap();
        db.insert_root(&NewFileEntry {
            mount_id: mid, parent: 0,
            name: "/".into(), remote_path: "/".into(),
            kind: FileKind::Directory, size: 0,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();

        let backend: Arc<dyn Backend> = Arc::new(MockBackend::default());
        let cache = tempfile::tempdir().unwrap();
        let open_files = Arc::new(DashMap::new());
        let next_fh = Arc::new(AtomicU64::new(1));

        let mut b = GlobSetBuilder::new();
        for p in patterns { b.add(Glob::new(p).unwrap()); }
        let ignore = b.build().unwrap();

        (db, mid, backend, cache, open_files, next_fh, ignore)
    }

    #[tokio::test]
    async fn handle_create_blocks_ignored_names() {
        let (db, mid, _backend, cache, open_files, next_fh, ignore) =
            setup(&["*.tmp"]).await;

        let err = handle_create(
            FUSE_ROOT_INODE, "scratch.tmp", mid, &db, cache.path(),
            &OpenTable::default(), &open_files, &next_fh, &ignore,
        ).await.unwrap_err();
        assert_eq!(err, libc::EPERM, "ignored create must return EPERM");

        // DB must NOT have the entry
        assert!(db.get_by_remote_path(mid, "scratch.tmp").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn handle_create_allows_non_matching() {
        let (db, mid, _backend, cache, open_files, next_fh, ignore) =
            setup(&["*.tmp"]).await;

        let (inode, _fh) = handle_create(
            FUSE_ROOT_INODE, "keep.txt", mid, &db, cache.path(),
            &OpenTable::default(), &open_files, &next_fh, &ignore,
        ).await.expect("non-ignored create should succeed");
        assert!(inode > 0);
        assert!(db.get_by_remote_path(mid, "keep.txt").await.unwrap().is_some());
    }

    /// Regression for the user-reported "two copies of test/ at root after
    /// mkdir + move" scenario. After creating `test/SUBSUB` and renaming
    /// every file under `test/` into `test/SUBSUB/`, the root listing must
    /// still contain exactly one `test` entry. Duplicate rows would
    /// indicate a stray insert in mkdir/rename that creates a second row
    /// with same (parent, name) but different remote_path.
    #[tokio::test]
    async fn root_listing_stable_through_mkdir_and_recursive_move() {
        let (db, mid, backend, cache, open_files, next_fh, ignore) = setup(&[]).await;

        // Pre-existing layout: root/test/{a.txt, b.txt, c.txt}
        let test_inode = handle_mkdir(
            FUSE_ROOT_INODE, "test", mid, &db, &RemoteOps::new(mid, Arc::clone(&db), Arc::clone(&backend)), &ignore,
        ).await.expect("mkdir test");
        for n in ["a.txt", "b.txt", "c.txt"] {
            handle_create(
                test_inode, n, mid, &db, cache.path(),
                &OpenTable::default(), &open_files, &next_fh, &ignore,
            ).await.expect("create file");
        }

        // Confirm one "test" at root before the move.
        let pre = db.list_children(mid, FUSE_ROOT_INODE).await.unwrap();
        let test_count = pre.iter().filter(|e| e.name == "test").count();
        assert_eq!(test_count, 1, "exactly one test/ at root before move");

        // mkdir test/SUBSUB
        let subsub_inode = handle_mkdir(
            test_inode, "SUBSUB", mid, &db, &RemoteOps::new(mid, Arc::clone(&db), Arc::clone(&backend)), &ignore,
        ).await.expect("mkdir SUBSUB");

        // Move every child of test/ into test/SUBSUB/.
        for n in ["a.txt", "b.txt", "c.txt"] {
            handle_rename(
                test_inode, n, subsub_inode, n, mid, &db, &RemoteOps::new(mid, Arc::clone(&db), Arc::clone(&backend)),
                &OpenTable::default(), cache.path(),
            ).await.expect("rename into SUBSUB");
        }

        // Root listing should still have exactly one "test" entry.
        let post = db.list_children(mid, FUSE_ROOT_INODE).await.unwrap();
        let post_test_count = post.iter().filter(|e| e.name == "test").count();
        let names: Vec<_> = post.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            post_test_count, 1,
            "root must have exactly one test/ after recursive move; got names: {names:?}"
        );

        // And test/ should now contain exactly SUBSUB (no leftover children).
        let test_kids = db.list_children(mid, test_inode).await.unwrap();
        let test_kid_names: Vec<_> = test_kids.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            test_kid_names, vec!["SUBSUB"],
            "test/ should only contain SUBSUB after move"
        );

        // SUBSUB should have all three files.
        let subsub_kids = db.list_children(mid, subsub_inode).await.unwrap();
        let mut names: Vec<_> = subsub_kids.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt", "b.txt", "c.txt"]);
    }

    #[tokio::test]
    async fn handle_mkdir_blocks_ignored_names() {
        // Match the directory itself; `node_modules/**` matches contents
        // but not the dir entry, so we use a literal here.
        let (db, mid, backend, _cache, _of, _nf, ignore) =
            setup(&["node_modules"]).await;

        let err = handle_mkdir(
            FUSE_ROOT_INODE, "node_modules", mid, &db, &RemoteOps::new(mid, Arc::clone(&db), Arc::clone(&backend)), &ignore,
        ).await.unwrap_err();
        assert_eq!(err, libc::EPERM);
        assert!(db.get_by_remote_path(mid, "node_modules").await.unwrap().is_none());
    }
}
