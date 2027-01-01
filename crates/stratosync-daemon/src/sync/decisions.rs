//! Conflicts that wait for the user (`on_conflict = "ask"`): telling the
//! user, watching the cloud version, and carrying out the choice.
//! Design: docs/architecture/06-conflict-resolution.md, "resolve now or later".
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use stratosync_core::{
    backend::Backend,
    base_store::BaseStore,
    config::SyncConfig,
    content,
    ipc::Keep,
    state::{Conflict, StateDb, VersionSource, DETACHED_SECS},
    types::{FileEntry, Inode, RemoteMetadata, SyncError, SyncStatus},
};
use tracing::{info, warn};

use super::{poller::Stale, questions::Questions, OpenTable, RemoteOps, UploadQueue, UploadTrigger};

const TICK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// Pause after the cloud could not be asked.
const RETRY: Duration = Duration::from_secs(30);

pub struct Decisions {
    pub mount_id:    u32,
    pub name:        String,
    pub db:          Arc<StateDb>,
    pub backend:     Arc<dyn Backend>,
    pub base_store:  Arc<BaseStore>,
    pub sync_config: Arc<SyncConfig>,
    pub ops:         Arc<RemoteOps>,
    pub open:        Arc<OpenTable>,
    pub queue:       Arc<UploadQueue>,
    pub cache_dir:   PathBuf,
    pub version_retention: u32,
    /// Tells the kernel what is outdated. Never called from FUSE callbacks.
    pub forget:      super::poller::Forget,
    /// Shows a notification with buttons.
    pub ask:         super::notification::Asker,
    /// Conflicts whose answer is being carried out.
    pub busy:        std::sync::Mutex<HashSet<i64>>,
}

/// What one round found out.
#[derive(Default)]
pub struct News {
    /// Title and text of plain notifications.
    pub messages: Vec<(String, String)>,
    /// Conflicts to ask the user about, also if the cloud version has changed.
    pub new:      Vec<Conflict>,
    pub waiting:  Vec<Conflict>,
}

/// What the loop remembers between rounds.
#[derive(Default)]
pub struct Progress {
    /// The edit count each conflict's copy was last requested for.
    requested: HashMap<i64, i64>,
    not_before: HashMap<String, tokio::time::Instant>,
}

impl Progress {
    fn resting(&self, key: &str) -> bool {
        self.not_before.get(key).is_some_and(|t| *t > tokio::time::Instant::now())
    }
    fn rest(&mut self, key: &str) {
        self.not_before.insert(key.to_owned(), tokio::time::Instant::now() + RETRY);
    }
}

/// The file in the cloud, or None if there is none.
async fn stat(backend: &Arc<dyn Backend>, path: &str) -> Result<Option<RemoteMetadata>, SyncError> {
    match backend.stat(path).await {
        Ok(m) => Ok(Some(m)),
        Err(SyncError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Bring the safety copy of a waiting file up to date. Files over the limit
/// get none unless `whatever_size`. The caller has reserved the file's path
/// (`RemoteOps::begin_upload`), so this never runs twice at once.
pub async fn refresh_copy(
    inode: Inode, db: &StateDb, backend: &Arc<dyn Backend>, limit: u64, whatever_size: bool,
    progress: Option<tokio::sync::mpsc::Sender<u64>>,
) -> Result<(), SyncError> {
    let Some(c) = db.conflict_of(inode).await? else { return Ok(()) };
    let Some(local) = c.cache_path.as_ref().filter(|_| !c.copy_is_current()) else { return Ok(()) };
    let size = tokio::fs::metadata(local).await.map_err(SyncError::Io)?.len();
    if size > limit && !whatever_size {
        info!(inode, size, limit, "too large for a safety copy (conflict_copy_max_size)");
        return Ok(());
    }
    let there = match progress {
        Some(p) => backend.upload_with_progress(local, &c.copy_path, None, p).await?,
        None    => backend.upload(local, &c.copy_path, None).await?,
    };
    let after = db.conflict_of(inode).await?;
    if there.size != size && after.is_some_and(|a| a.edits == c.edits) {
        return Err(SyncError::Transient(format!("safety copy has {} of {size} bytes", there.size)));
    }
    db.conflict_copied(&c).await?;
    info!(inode, copy = %c.copy_path, "safety copy is up to date");
    Ok(())
}

impl Decisions {
    pub async fn run(self: Arc<Self>) {
        // Notifications don't survive a restart.
        if let Err(e) = self.db.ask_again(self.mount_id).await { warn!("conflicts: {e:#}"); }
        let (mut progress, mut questions) = (Progress::default(), Questions::default());
        let mut next = tokio::time::Instant::now();
        loop {
            tokio::select! {
                answer = questions.answered() => {
                    questions.take(&self, answer);
                    questions.note_time(&self).await;
                }
                _ = tokio::time::sleep_until(next) => {
                    let pause = match self.round(&mut progress).await {
                        Ok(mut news) => {
                            for (title, body) in std::mem::take(&mut news.messages) { self.tell(title, body).await; }
                            questions.update(&self, &news);
                            questions.note_time(&self).await;
                            TICK
                        }
                        Err(e) => { warn!("conflicts: {e:#}"); RETRY }
                    };
                    next = tokio::time::Instant::now() + pause;
                }
            }
        }
    }

    pub(super) async fn tell(&self, title: String, body: String) {
        let sent = tokio::task::spawn_blocking(move || super::notification::send(&title, &body)).await;
        if let Err(e) = sent { warn!("notification: {e}"); }
    }

    /// One look at everything that waits. Returns what to tell the user.
    pub async fn round(&self, progress: &mut Progress) -> Result<News> {
        let mut messages = Vec::new();
        for c in self.db.conflicts_to_recheck(self.mount_id).await? {
            if progress.resting(&c.path) || self.db.has_pending_op(self.mount_id, &c.path).await? { continue; }
            if let Err(e) = self.recheck(&c).await {
                warn!(path = %c.path, "checking the cloud version of a conflict: {e:#}");
                progress.rest(&c.path);
            }
        }
        let mut back = Vec::new();
        for c in self.db.detached_conflicts(self.mount_id, DETACHED_SECS).await? {
            if progress.resting(&c.path) || self.db.has_pending_op(self.mount_id, &c.path).await? { continue; }
            match self.bring_back(&c).await {
                Ok(true) if c.deleted => back.push(c.name),
                Ok(_) => {}
                Err(e) => {
                    warn!(path = %c.path, "bringing back the cloud version: {e:#}");
                    progress.rest(&c.path);
                }
            }
        }
        match back.as_slice() {
            [] => {}
            [one] => messages.push(("stratosync: cloud version kept".into(), format!(
                "'{one}' is back with the cloud version. Delete it again to remove it everywhere.", one = super::notification::clean(one)))),
            many => messages.push(("stratosync: cloud versions kept".into(), format!(
                "{} deleted files are back with their cloud versions. Delete them again to remove them everywhere.", many.len()))),
        }

        let waiting = self.db.conflicts(self.mount_id).await?;
        progress.requested.retain(|id, _| waiting.iter().any(|c| c.id == *id));
        for c in &waiting {
            let Some(inode) = c.inode.filter(|_| !c.copy_is_current()) else { continue };
            if progress.requested.insert(c.id, c.edits) != Some(c.edits) {
                self.queue.enqueue(UploadTrigger::Close { inode }).await;
            }
        }
        let remind = self.to_remind(&waiting);
        let new: Vec<_> = waiting.iter().filter(|c| c.inode.is_some() && (c.asked_at.is_none() || remind.contains(&c.id)))
            .cloned().collect();
        for path in self.db.expired_copies(self.mount_id).await? {
            // Kept after all, as a conflict copy of its own.
            let deleted = if self.db.get_by_remote_path(self.mount_id, &path).await?.is_some() { Ok(()) }
                          else { self.backend.delete(&path).await };
            match deleted {
                Ok(()) | Err(SyncError::NotFound(_)) => self.db.copy_deleted(self.mount_id, &path).await?,
                Err(e) => {
                    warn!(%path, "deleting a safety copy: {e}");
                    self.db.postpone_copy(self.mount_id, &path, 600).await?;
                }
            }
        }
        // Last, as the user is not asked if anything above fails.
        for c in &new { self.db.conflict_asked(c.id).await?; }
        Ok(News { messages, new, waiting })
    }

    /// Once the last question about any file is long enough ago, all of them:
    /// one reminder for everything. By the clock on the wall, as others stop
    /// while the computer sleeps.
    fn to_remind(&self, waiting: &[Conflict]) -> HashSet<i64> {
        let Some(pause) = self.sync_config.conflict_reminder() else { return HashSet::new() };
        let now = chrono::Utc::now().timestamp();
        let busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        let left: Vec<_> = waiting.iter().filter(|c| c.inode.is_some() && !busy.contains(&c.id)).collect();
        // Far in the future: the clock was wrong then.
        if !left.iter().any(|c| c.asked_at.is_some_and(|t| now.abs_diff(t) >= pause.as_secs())) { return HashSet::new() }
        left.iter().map(|c| c.id).collect()
    }

    /// The cloud reported a change to the other version.
    async fn recheck(&self, c: &Conflict) -> Result<()> {
        let there = stat(&self.backend, &c.path).await?;
        if c.shows(there.as_ref()) { return self.db.conflict_rechecked(c.id).await; }
        if let (Some(m), Some(local), Some(inode)) = (&there, &c.cache_path, c.inode) {
            if m.size == c.local_size {
                let (equal, m) = content::local_eq_remote(local, &c.path, &self.backend).await?;
                let _lock = self.open.lock(inode).await;
                if equal && self.db.close_equal(c, &m).await? {
                    info!(path = %c.path, "the cloud has the same content now; conflict closed");
                    return Ok(());
                }
            }
        }
        self.db.set_conflict_remote(c.id, there.as_ref()).await
    }

    /// Nothing took a deleted or renamed file's name: show the cloud version.
    async fn bring_back(&self, c: &Conflict) -> Result<bool> {
        let there = stat(&self.backend, &c.path).await?;
        // Not while a rename is giving that name to another file.
        let hold = self.ops.hold().await;
        let done = self.db.restore_detached(c, there.as_ref()).await?;
        drop(hold);
        self.forget(vec![(c.parent, None), (c.parent, Some(c.name.clone()))]).await?;
        Ok(done && there.is_some())
    }

    async fn forget(&self, stale: Vec<Stale>) -> Result<()> {
        let forget = Arc::clone(&self.forget);
        Ok(tokio::task::spawn_blocking(move || forget(stale)).await?)
    }

    fn not_open(&self, c: Inode, name: &str) -> Result<()> {
        if self.open.has_writer(c) { bail!("'{name}' is open for writing in a program. Close it there first."); }
        Ok(())
    }

    /// Carry out the user's choice. Returns what happened, in words.
    pub async fn resolve(&self, path: &str, keep: Keep, shown: Option<&str>) -> Result<String> {
        if !self.ops.settled(path, Duration::from_secs(10)).await? {
            bail!("an earlier change to '{path}' is still on its way to the cloud. Try again shortly.");
        }
        let Some(row) = self.db.get_by_remote_path(self.mount_id, path).await? else {
            if self.db.conflicts(self.mount_id).await?.iter().any(|c| c.path == path) {
                bail!("'{path}' was just deleted or renamed. Its cloud version will be back in a few seconds.");
            }
            bail!("'{path}' not found");
        };
        match self.db.conflict_of(row.inode).await? {
            Some(c) if shown.is_some() && shown != c.remote_etag.as_deref() =>
                bail!("'{}' has changed in the cloud again. Nothing was changed; choose again.", c.name),
            Some(c) => self.resolve_waiting(row.inode, c, keep).await,
            None    => self.resolve_copy(&row, keep).await,
        }
    }

    pub(super) async fn resolve_waiting(&self, inode: Inode, mut c: Conflict, keep: Keep) -> Result<String> {
        // Copying can take long: no reminder meanwhile.
        self.db.conflicts_seen(&[c.id]).await?;
        self.check_shown(&c).await?;
        if c.remote_gone && keep == Keep::Cloud {
            let _lock = self.open.lock(inode).await;
            self.not_open(inode, &c.name)?;
            self.snapshot(inode, &c).await;
            if !self.db.keep_deleted(&c).await? { bail!(edited(&c)); }
            if let Some(local) = &c.cache_path { remove(local).await; }
            drop(_lock);
            self.forget(vec![(c.parent, None), (c.parent, Some(c.name.clone()))]).await?;
            return Ok(format!("'{}' is deleted here as well.", c.name));
        }
        if keep == Keep::Mine || c.remote_gone {
            let _lock = self.open.lock(inode).await;
            if !self.db.keep_mine(&c).await? { bail!("'{}' is no longer waiting.", c.name); }
            drop(_lock);
            self.queue.enqueue(UploadTrigger::Close { inode }).await;
            return Ok(format!("Uploading your version of '{}'.", c.name));
        }

        self.not_open(inode, &c.name)?;
        let mut copy = None;
        if keep == Keep::Both {
            let _reserved = loop {
                if let Some(r) = self.ops.begin_upload(inode, &c.path).await? { break r; }
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            refresh_copy(inode, &self.db, &self.backend, 0, true, None).await
                .with_context(|| format!("saving your version of '{}' in the cloud; it is still waiting", c.name))?;
            c = self.db.conflict_of(inode).await?.with_context(|| format!("'{}' is no longer waiting", c.name))?;
            if !c.copy_is_current() { bail!(edited(&c)); }
            // It could have been removed there since it was made.
            copy = match stat(&self.backend, &c.copy_path).await? {
                Some(m) if m.size == c.local_size => Some(m),
                _ => {
                    self.db.copy_lost(c.id).await?;
                    bail!("the saved copy of '{}' is gone or damaged in the cloud. It will be uploaded again; try again after that.", c.name);
                }
            };
        }
        // Again: copying can take long.
        let there = self.check_shown(&c).await?.with_context(|| format!("'{}' is gone in the cloud", c.name))?;
        {
            let _lock = self.open.lock(inode).await;
            self.not_open(inode, &c.name)?;
            self.snapshot(inode, &c).await;
            if !self.db.keep_cloud(&c, &there, copy.as_ref()).await? { bail!(edited(&c)); }
        }
        self.forget(vec![(inode, None), (c.parent, None)]).await?;
        Ok(match copy {
            None => format!("'{}' has the cloud version now.", c.name),
            Some(_) => format!("'{}' has the cloud version now. Yours is next to it as '{}'.",
                c.name, c.copy_path.rsplit('/').next().unwrap_or_default()),
        })
    }

    /// Fails, and shows the user the news, if the cloud no longer has the
    /// version they decided about.
    async fn check_shown(&self, c: &Conflict) -> Result<Option<RemoteMetadata>> {
        let there = stat(&self.backend, &c.path).await.context("asking the cloud")?;
        if c.shows(there.as_ref()) { return Ok(there); }
        self.db.set_conflict_remote(c.id, there.as_ref()).await?;
        self.db.conflict_asked(c.id).await?;
        match there {
            None => bail!("'{}' has been deleted in the cloud meanwhile. Nothing was changed; choose again.", c.name),
            Some(m) => bail!("'{}' has changed in the cloud again ({} bytes now). Nothing was changed; choose again.", c.name, m.size),
        }
    }

    /// An undone choice can be recovered with `stratosync versions`.
    async fn snapshot(&self, inode: Inode, c: &Conflict) {
        let Some(local) = &c.cache_path else { return };
        let max = self.sync_config.base_max_file_size_bytes().unwrap_or(10 << 20);
        if let Err(e) = super::versioning::capture(&self.db, &self.base_store, inode, self.mount_id, local,
            c.local_size, None, VersionSource::BeforePoll, max, self.version_retention).await
        {
            warn!(inode, "version snapshot failed: {e:#}");
        }
    }

    /// A conflict that was settled by keeping both: the file has the cloud
    /// version, and the user's is only in the copy.
    async fn resolve_copy(&self, row: &FileEntry, keep: Keep) -> Result<String> {
        let (file, copy) = self.db.conflict_pair(row).await?
            .with_context(|| format!("'{}' has no conflict", row.name))?;
        match keep {
            Keep::Both => Ok(format!("Both versions are kept already: '{}' and '{}'.", file.name, copy.name)),
            Keep::Cloud => {
                self.db.drop_copy(copy.inode).await?;
                self.forget(vec![(copy.parent, None), (copy.parent, Some(copy.name.clone()))]).await?;
                Ok(format!("Kept '{}' as it is and removed the copy '{}'.", file.name, copy.name))
            }
            Keep::Mine => {
                let there = stat(&self.backend, &file.remote_path).await?;
                let tmp = self.cache_dir.join(".meta").join("partial").join(format!("restore-{}.tmp", copy.inode));
                if let Some(dir) = tmp.parent() { tokio::fs::create_dir_all(dir).await?; }
                if let Err(e) = self.backend.download(&copy.remote_path, &tmp).await {
                    remove(&tmp).await;
                    return Err(e).context("downloading your version; nothing was changed");
                }
                let result = self.put_back(&file, &copy, &tmp, there.as_ref()).await;
                if result.is_err() { remove(&tmp).await; }
                result?;
                self.queue.enqueue(UploadTrigger::Close { inode: file.inode }).await;
                self.forget(vec![(file.inode, None), (copy.parent, None), (copy.parent, Some(copy.name.clone()))]).await?;
                Ok(format!("'{}' has your version again; uploading it.", file.name))
            }
        }
    }

    async fn put_back(&self, file: &FileEntry, copy: &FileEntry, tmp: &Path, there: Option<&RemoteMetadata>) -> Result<()> {
        let size = tokio::fs::metadata(tmp).await?.len();
        let _lock = self.open.lock(file.inode).await;
        self.not_open(file.inode, &file.name)?;
        let now = self.db.get_by_inode(file.inode).await?.filter(|r| r.remote_path == file.remote_path)
            .with_context(|| format!("'{}' has just been moved", file.name))?;
        if !matches!(now.status, SyncStatus::Remote | SyncStatus::Cached | SyncStatus::Stale) {
            bail!("'{}' has changes of its own that are not in the cloud yet, or is being downloaded. Try again after that.", file.name);
        }
        if let (SyncStatus::Cached, Some(old)) = (now.status, &now.cache_path) {
            let max = self.sync_config.base_max_file_size_bytes().unwrap_or(10 << 20);
            super::versioning::capture(&self.db, &self.base_store, file.inode, self.mount_id, old, now.size,
                now.etag.as_deref(), VersionSource::BeforePoll, max, self.version_retention).await?;
        }
        let path = match now.cache_path {
            Some(p) => p,
            None => crate::fuse::write_ops::pick_cache_path(
                &self.db, self.mount_id, &self.cache_dir, &now.remote_path, Some(file.inode)).await
                .map_err(std::io::Error::from_raw_os_error)?,
        };
        if let Some(dir) = path.parent() { tokio::fs::create_dir_all(dir).await?; }
        tokio::fs::rename(tmp, &path).await?;
        if !self.db.restore_copy(file.inode, copy.inode, &path, size, there).await? {
            bail!("'{}' is being downloaded right now. Try again after that.", file.name);
        }
        Ok(())
    }
}

fn edited(c: &Conflict) -> String {
    format!("'{}' was edited just now. Nothing was changed; choose again.", c.name)
}

async fn remove(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await {
        if e.kind() != std::io::ErrorKind::NotFound { warn!(?path, "removing a local file: {e}"); }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::sync::notification::{Answer, Question};
    use std::time::SystemTime;
    use stratosync_core::{
        backend::mock::MockBackend, config::OnConflict, state::NewFileEntry,
        types::{FileKind, FUSE_ROOT_INODE},
    };
    use crate::fuse::write_ops::{handle_create, handle_rename, handle_rmdir, handle_unlink};

    /// Questions on the "screen", and where to put the answer. Closed when withdrawn.
    type Screen = Arc<std::sync::Mutex<Vec<(Question, tokio::sync::oneshot::Sender<Answer>)>>>;
    pub struct Env { pub d: Arc<Decisions>, pub mock: MockBackend, pub p: Progress, pub dir: tempfile::TempDir, pub screen: Screen }

    /// `on_conflict = "ask"`, and nothing but the test triggers uploads.
    pub async fn env() -> Env { env_with(|_| {}).await }

    pub async fn env_with(change: impl FnOnce(&mut SyncConfig)) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(StateDb::in_memory().unwrap());
        db.migrate().await.unwrap();
        let mid = db.upsert_mount("t", "mock:/", "/mnt/t", "/c", 1 << 30, 60).await.unwrap();
        db.insert_root(&NewFileEntry {
            mount_id: mid, parent: 0, name: "/".into(), remote_path: "/".into(), kind: FileKind::Directory,
            size: 0, mtime: SystemTime::UNIX_EPOCH, etag: None, status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        let mock = MockBackend::default();
        mock.enforce_if_match();
        let backend: Arc<dyn Backend> = Arc::new(mock.clone());
        let mut cfg = SyncConfig { on_conflict: OnConflict::Ask, ..Default::default() };
        change(&mut cfg);
        let (cfg, base_store) = (Arc::new(cfg), Arc::new(BaseStore::new(dir.path().join(".bases")).unwrap()));
        let ops = RemoteOps::new(mid, Arc::clone(&db), Arc::clone(&backend));
        let open: Arc<OpenTable> = Arc::default();
        let ms = Duration::from_millis;
        let queue = Arc::new(UploadQueue::new(mid, Arc::clone(&db), Arc::clone(&backend), Arc::clone(&base_store),
            Arc::clone(&cfg), ms(20), ms(10), 2, None, 5, Arc::clone(&ops), Arc::clone(&open)));
        tokio::spawn(Arc::clone(&ops).run(Arc::clone(&queue)));
        let screen = Screen::default();
        let shown = Arc::clone(&screen);
        let ask: crate::sync::notification::Asker = Arc::new(move |q| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            shown.lock().unwrap().push((q, tx));
            Box::pin(async { rx.await.unwrap_or(Answer::Closed) })
        });
        let d = Decisions { mount_id: mid, name: "drive".into(), ask, db, backend, base_store, sync_config: cfg, ops, open, queue,
            cache_dir: dir.path().to_path_buf(), version_retention: 5, forget: Arc::new(|_| {}), busy: Default::default() };
        Env { d: Arc::new(d), mock, p: Progress::default(), dir, screen }
    }

    impl Decisions {
        /// A file that is already uploaded, with the content "saved".
        pub async fn dir_file(&self, name: &str) -> Inode {
            let local = self.cache_dir.join(name);
            std::fs::write(&local, b"saved").unwrap();
            let m = self.backend.upload(&local, name, None).await.unwrap();
            self.db.insert_file(&NewFileEntry {
                mount_id: self.mount_id, parent: FUSE_ROOT_INODE, name: name.into(), remote_path: name.into(),
                kind: FileKind::File, size: 5, mtime: m.mtime, etag: m.etag, status: SyncStatus::Cached,
                cache_path: Some(local), cache_size: Some(5),
            }).await.unwrap()
        }
    }

    impl Env {
        /// A file edited here ("mine") and in the cloud ("theirs!") that waits.
        pub async fn waiting(&mut self, name: &str) -> Inode {
            self.mock.seed_file(name, b"theirs!");
            let local = self.dir.path().join(name);
            std::fs::write(&local, b"mine").unwrap();
            let inode = self.d.db.insert_file(&NewFileEntry {
                mount_id: self.d.mount_id, parent: FUSE_ROOT_INODE, name: name.into(), remote_path: name.into(),
                kind: FileKind::File, size: 4, mtime: SystemTime::now(), etag: Some("base".into()),
                status: SyncStatus::Dirty, cache_path: Some(local), cache_size: Some(4),
            }).await.unwrap();
            self.d.queue.enqueue(UploadTrigger::Close { inode }).await;
            self.until(async |e| e.d.db.conflict_of(inode).await.unwrap().is_some_and(|c| c.copy_is_current())).await;
            inode
        }
        pub async fn until(&mut self, ok: impl AsyncFn(&Env) -> bool) {
            for _ in 0..300 {
                if ok(self).await { return; }
                self.d.clone().round(&mut self.p).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never happened");
        }
        pub async fn cloud(&self, path: &str) -> Option<Vec<u8>> {
            match self.mock.download_range(path, 0, 1000).await {
                Ok(d) => Some(d), Err(SyncError::NotFound(_)) => None, Err(e) => panic!("{e}"),
            }
        }
        pub async fn copy_path(&self, i: Inode) -> String { self.d.db.conflict_of(i).await.unwrap().unwrap().copy_path }
        pub async fn status(&self, i: Inode) -> SyncStatus { self.d.db.get_by_inode(i).await.unwrap().unwrap().status }
        pub async fn edit(&self, i: Inode, content: &[u8]) {
            let e = self.d.db.get_by_inode(i).await.unwrap().unwrap();
            std::fs::write(e.cache_path.unwrap(), content).unwrap();
            self.d.db.set_dirty_size(i, content.len() as u64).await.unwrap();
        }
        pub async fn create(&self, name: &str, content: &[u8]) -> Inode {
            let ignore = stratosync_core::GlobSetBuilder::new().build().unwrap();
            let (inode, _) = handle_create(FUSE_ROOT_INODE, name, self.d.mount_id, &self.d.db, self.dir.path(),
                &OpenTable::default(), &Arc::default(), &Arc::default(), &ignore).await.unwrap();
            self.edit(inode, content).await;
            inode
        }
        pub async fn unlink(&self, name: &str) {
            handle_unlink(FUSE_ROOT_INODE, name, self.d.mount_id, &self.d.db, &self.d.ops, &self.d.open, self.dir.path()).await.unwrap()
        }
        pub async fn rename(&self, from: &str, to: &str) -> Result<(), libc::c_int> {
            handle_rename(FUSE_ROOT_INODE, from, FUSE_ROOT_INODE, to, self.d.mount_id, &self.d.db, &self.d.ops,
                &self.d.open, self.dir.path()).await
        }
        pub async fn age_detached(&self) {
            self.d.db.raw_conn().await.execute("UPDATE conflicts SET detached_at=detached_at-60", []).unwrap();
        }
        /// As if the user was last asked about this file `hours` ago.
        pub async fn asked_hours_ago(&self, i: Inode, hours: i64) {
            let sql = "UPDATE conflicts SET asked_at=unixepoch()-3600*?2 WHERE inode=?1 AND asked_at IS NOT NULL";
            let n = self.d.db.raw_conn().await.execute(sql, [i as i64, hours]).unwrap();
            assert_eq!(n, 1, "not asked yet");
        }
        pub async fn no_copies_left(&mut self) {
            self.until(async |e| !e.mock.paths().iter().any(|p| p.starts_with(".stratosync-conflicts/"))).await;
        }
    }

    #[tokio::test]
    async fn a_conflict_waits_with_a_safety_copy_and_the_user_is_told_once() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        assert_eq!(e.cloud("a.txt").await.unwrap(), b"theirs!");
        assert_eq!(e.cloud(&e.copy_path(f).await).await.unwrap(), b"mine");
        assert_eq!(std::fs::read(e.dir.path().join("a.txt")).unwrap(), b"mine");
        e.edit(f, b"mine, edited").await;
        let copy = e.copy_path(f).await;
        e.until(async |e| e.cloud(&copy).await.unwrap() == b"mine, edited").await;
        assert_eq!((e.copy_path(f).await, e.status(f).await), (copy, SyncStatus::Conflict));
        assert!(e.d.round(&mut Progress::default()).await.unwrap().new.is_empty(), "told once");
        e.d.db.set_conflict_remote(e.d.db.conflict_of(f).await.unwrap().unwrap().id, None).await.unwrap();
        let new = e.d.round(&mut Progress::default()).await.unwrap().new;
        assert!(new.len() == 1 && new[0].remote_gone, "{new:?}");
    }

    #[tokio::test]
    async fn keep_mine() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        e.d.resolve("a.txt", Keep::Mine, None).await.unwrap();
        e.until(async |e| e.status(f).await == SyncStatus::Cached).await;
        assert_eq!(e.cloud("a.txt").await.unwrap(), b"mine");
        e.no_copies_left().await;
    }

    #[tokio::test]
    async fn keep_cloud() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        e.d.resolve("a.txt", Keep::Cloud, None).await.unwrap();
        let row = e.d.db.get_by_inode(f).await.unwrap().unwrap();
        assert_eq!((row.status, row.size), (SyncStatus::Stale, 7));
        e.no_copies_left().await;
        assert_eq!(e.cloud("a.txt").await.unwrap(), b"theirs!");
        assert_eq!(e.d.db.list_version_history(f).await.unwrap().len(), 1, "ours can be restored");
    }

    #[tokio::test]
    async fn keep_both_uploads_a_missing_copy_first() {
        let mut e = env_with(|c| c.conflict_copy_max_size = "10 B".into()).await;
        let f = e.waiting("a.txt").await;
        e.edit(f, b"mine and far too large").await;
        for _ in 0..20 { e.d.round(&mut e.p).await.unwrap(); tokio::time::sleep(Duration::from_millis(10)).await; }
        let copy = e.copy_path(f).await;
        assert_eq!(e.cloud(&copy).await.unwrap(), b"mine", "over the limit: the old copy stays");
        e.d.resolve("a.txt", Keep::Both, None).await.unwrap();
        for _ in 0..5 { e.d.round(&mut e.p).await.unwrap(); }
        assert_eq!(e.cloud(&copy).await.unwrap(), b"mine and far too large");
        assert_eq!(e.status(f).await, SyncStatus::Stale);
        let row = e.d.db.get_by_remote_path(e.d.mount_id, &copy).await.unwrap().unwrap();
        assert_eq!((row.status, row.parent), (SyncStatus::Conflict, FUSE_ROOT_INODE));
        // Changing one's mind afterwards still works.
        e.d.resolve("a.txt", Keep::Mine, None).await.unwrap();
        e.until(async |e| e.status(f).await == SyncStatus::Cached).await;
        assert_eq!(e.cloud("a.txt").await.unwrap(), b"mine and far too large");
        e.no_copies_left().await;
    }

    #[tokio::test]
    async fn keep_both_stops_if_the_copy_cannot_be_made() {
        let mut e = env_with(|c| c.conflict_copy_max_size = "0".into()).await;
        e.mock.seed_file("a.txt", b"theirs!");
        let f = { // no copy will ever appear by itself
            let f = e.create("a.txt", b"mine").await;
            e.d.db.set_base_etag(e.d.mount_id, "a.txt", Some("base")).await.unwrap();
            e.d.queue.enqueue(UploadTrigger::Close { inode: f }).await;
            e.until(async |e| e.d.db.conflict_of(f).await.unwrap().is_some()).await;
            f
        };
        let copy = e.copy_path(f).await;
        assert!(e.cloud(&copy).await.is_none());
        e.mock.fail_on(&copy);
        e.d.resolve("a.txt", Keep::Both, None).await.unwrap_err();
        assert_eq!(e.status(f).await, SyncStatus::Conflict);
        assert_eq!(std::fs::read(e.dir.path().join("a.txt")).unwrap(), b"mine");
        e.mock.clear_failures();
        e.d.resolve("a.txt", Keep::Both, None).await.unwrap();
        assert_eq!(e.cloud(&copy).await.unwrap(), b"mine");
    }

    #[tokio::test]
    async fn a_choice_only_applies_to_what_was_shown() {
        for keep in [Keep::Mine, Keep::Cloud, Keep::Both] {
            let mut e = env().await;
            let f = e.waiting("a.txt").await;
            e.mock.modify_file("a.txt", b"theirs, once more");
            let err = e.d.resolve("a.txt", keep, None).await.unwrap_err();
            assert!(err.to_string().contains("changed in the cloud again"), "{err}");
            assert_eq!((e.status(f).await, e.cloud("a.txt").await.unwrap()), (SyncStatus::Conflict, b"theirs, once more".to_vec()));
            let err = e.d.resolve("a.txt", keep, Some("mock-7")).await.unwrap_err();
            assert!(err.to_string().contains("changed in the cloud again"), "{err}");
            e.d.resolve("a.txt", keep, Some("mock-17")).await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_open_file_is_not_replaced_under_its_program() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        e.d.open.opened(f, true);
        e.d.resolve("a.txt", Keep::Cloud, None).await.unwrap_err();
        e.d.resolve("a.txt", Keep::Both, None).await.unwrap_err();
        assert_eq!(e.status(f).await, SyncStatus::Conflict);
    }

    #[tokio::test]
    async fn deleted_in_the_cloud_keep_either() {
        for keep in [Keep::Mine, Keep::Cloud] {
            let mut e = env().await;
            let f = e.waiting("a.txt").await;
            e.mock.remove_file("a.txt");
            e.d.db.remove_remote_tree(f).await.unwrap();
            e.until(async |e| e.d.db.conflict_of(f).await.unwrap().unwrap().remote_gone).await;
            e.d.resolve("a.txt", keep, None).await.unwrap();
            if keep == Keep::Mine {
                e.until(async |e| e.status(f).await == SyncStatus::Cached).await;
                assert_eq!(e.cloud("a.txt").await.unwrap(), b"mine");
            } else {
                assert!(e.d.db.get_by_inode(f).await.unwrap().is_none());
                assert!(!e.dir.path().join("a.txt").exists() && e.cloud("a.txt").await.is_none());
            }
        }
    }

    #[tokio::test]
    async fn closes_by_itself_when_the_cloud_gets_our_bytes() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        e.mock.modify_file("a.txt", b"mine");
        e.d.db.remove_remote_tree(f).await.unwrap(); // any report about it
        e.until(async |e| e.status(f).await == SyncStatus::Cached).await;
        e.no_copies_left().await;
    }

    /// The cloud version comes back in the middle of a save. Whichever is
    /// first, the save must not end up as "synced" without being uploaded.
    #[tokio::test]
    async fn a_save_and_the_return_of_the_cloud_version_take_turns() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        e.d.db.detach_conflict(f, true).await.unwrap();
        let tmp = e.d.dir_file("tmp").await;
        let c = e.d.db.detached_conflicts(e.d.mount_id, 0).await.unwrap().remove(0);

        // The cloud version waits for its turn.
        let hold = e.d.ops.hold().await;
        assert!(tokio::time::timeout(Duration::from_millis(100), e.d.bring_back(&c)).await.is_err());
        assert!(e.d.db.is_detached(FUSE_ROOT_INODE, "a.txt").await.unwrap());

        // It is first: then the rename sees an ordinary file.
        let d = Arc::clone(&e.d);
        let rename = tokio::spawn(async move {
            handle_rename(FUSE_ROOT_INODE, "tmp", FUSE_ROOT_INODE, "a.txt", d.mount_id, &d.db, &d.ops, &d.open, &d.cache_dir).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let there = e.d.backend.stat("a.txt").await.unwrap();
        assert!(e.d.db.restore_detached(&c, Some(&there)).await.unwrap());
        drop(hold);
        rename.await.unwrap().unwrap();
        assert!(e.d.ops.settled("a.txt", Duration::from_secs(5)).await.unwrap());
        assert!(!e.mock.paths().contains(&"tmp".to_string()));
        assert_eq!(e.d.db.get_by_remote_path(e.d.mount_id, "a.txt").await.unwrap().unwrap().inode, tmp);
        let got = e.dir.path().join("got");
        e.d.backend.download("a.txt", &got).await.unwrap();
        assert_eq!(std::fs::read(got).unwrap(), b"saved", "the save is not in the cloud");
    }

    #[tokio::test]
    async fn deleting_a_waiting_file_brings_the_cloud_version_back() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        let copy = e.copy_path(f).await;
        e.unlink("a.txt").await;
        assert!(e.d.round(&mut e.p).await.unwrap().messages.is_empty(), "too early");
        assert!(e.d.db.get_by_remote_path(e.d.mount_id, "a.txt").await.unwrap().is_none());
        e.age_detached().await;
        let told = e.d.round(&mut e.p).await.unwrap().messages;
        assert!(told.len() == 1 && told[0].1.contains("'a.txt' is back"), "{told:?}");
        let row = e.d.db.get_by_remote_path(e.d.mount_id, "a.txt").await.unwrap().unwrap();
        assert_eq!((row.status, row.size), (SyncStatus::Remote, 7));
        assert_eq!(e.cloud("a.txt").await.unwrap(), b"theirs!");
        e.d.round(&mut e.p).await.unwrap();
        assert_eq!(e.cloud(&copy).await.unwrap(), b"mine", "the copy stays for a while");
        e.d.db.raw_conn().await.execute("UPDATE expiring_copies SET delete_at=delete_at-31*86400", []).unwrap();
        e.no_copies_left().await;
        // Now it is a normal file: deleting it deletes it everywhere.
        e.unlink("a.txt").await;
        e.until(async |e| e.cloud("a.txt").await.is_none()).await;
    }

    #[tokio::test]
    async fn deleting_what_the_cloud_deleted_too_stays_quiet() {
        let mut e = env().await;
        e.waiting("a.txt").await;
        e.unlink("a.txt").await;
        e.mock.remove_file("a.txt");
        e.age_detached().await;
        assert!(e.d.round(&mut e.p).await.unwrap().messages.is_empty());
        assert!(e.d.db.get_by_remote_path(e.d.mount_id, "a.txt").await.unwrap().is_none());
        assert!(e.d.db.conflicts(e.d.mount_id).await.unwrap().is_empty());
    }

    /// The three ways programs save: delete and create, rename the old one
    /// away and create, write a new file and rename it over the old one.
    #[tokio::test]
    async fn saving_over_a_waiting_file_is_an_edit() {
        for how in 0..4 {
            let mut e = env().await;
            e.waiting("a.txt").await;
            let new = match how {
                0 => { e.unlink("a.txt").await; e.create("a.txt", b"saved again").await }
                1 => { e.rename("a.txt", "a.txt~").await.unwrap(); e.create("a.txt", b"saved again").await }
                _ => {
                    let new = e.create("a.tmp", b"saved again").await;
                    if how == 3 { // fsync: the temporary file is in the cloud already
                        e.d.queue.enqueue(UploadTrigger::Fsync { inode: new }).await;
                        e.until(async |e| e.status(new).await == SyncStatus::Cached).await;
                    }
                    e.rename("a.tmp", "a.txt").await.unwrap();
                    new
                }
            };
            e.age_detached().await;
            let copy = e.copy_path(new).await;
            e.until(async |e| e.cloud(&copy).await.unwrap() == b"saved again").await;
            assert_eq!(e.status(new).await, SyncStatus::Conflict, "way {how}");
            assert_eq!(e.cloud("a.txt").await.unwrap(), b"theirs!", "way {how}");
            e.until(async |e| e.cloud("a.tmp").await.is_none()).await;
            e.d.resolve("a.txt", Keep::Mine, None).await.unwrap();
            e.until(async |e| e.status(new).await == SyncStatus::Cached).await;
            assert_eq!(e.cloud("a.txt").await.unwrap(), b"saved again", "way {how}");
        }
    }

    #[tokio::test]
    async fn renaming_a_waiting_file_keeps_both_versions_under_their_names() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        e.rename("a.txt", "b.txt").await.unwrap();
        assert_eq!(e.rename("nothing", "a.txt").await, Err(libc::ENOENT));
        e.d.queue.enqueue(UploadTrigger::Close { inode: f }).await;
        e.age_detached().await;
        e.until(async |e| e.cloud("b.txt").await.is_some()).await;
        e.until(async |e| e.d.db.get_by_remote_path(e.d.mount_id, "a.txt").await.unwrap().is_some()).await;
        assert_eq!((e.cloud("a.txt").await.unwrap(), e.cloud("b.txt").await.unwrap()), (b"theirs!".to_vec(), b"mine".to_vec()));
        assert!(e.d.db.conflicts(e.d.mount_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_folder_with_a_free_name_is_not_empty_and_nothing_undownloaded_takes_it() {
        let mut e = env().await;
        e.waiting("a.txt").await;
        e.unlink("a.txt").await;
        let dir = e.d.db.upsert_remote_file(e.d.mount_id, FUSE_ROOT_INODE, "d", "d", FileKind::Directory, 0,
            SystemTime::now(), None).await.unwrap();
        e.d.db.raw_conn().await.execute("UPDATE conflicts SET parent_inode=?1", [dir as i64]).unwrap();
        assert_eq!(handle_rmdir(FUSE_ROOT_INODE, "d", e.d.mount_id, &e.d.db, &e.d.ops).await, Err(libc::ENOTEMPTY));
        e.d.db.raw_conn().await.execute("UPDATE conflicts SET parent_inode=1", []).unwrap();
        e.d.db.upsert_remote_file(e.d.mount_id, FUSE_ROOT_INODE, "r", "r", FileKind::File, 5, SystemTime::now(), Some("x")).await.unwrap();
        assert_eq!(e.rename("r", "a.txt").await, Err(libc::EBUSY));
        assert_eq!(e.rename("d", "a.txt").await, Err(libc::EBUSY));
    }

    #[tokio::test]
    async fn a_crash_while_renaming_does_not_overwrite_the_cloud() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        e.d.db.detach_conflict(f, false).await.unwrap(); // and then the power fails
        e.d.db.readopt_detached(e.d.mount_id).await.unwrap();
        assert_eq!(e.status(f).await, SyncStatus::Conflict);
    }

    /// `conflicts keep-local` uploaded the *cloud* version and then deleted
    /// the copy that held the user's.
    #[tokio::test]
    async fn keep_mine_after_keep_both_takes_the_copy() {
        let mut e = env_with(|c| c.on_conflict = OnConflict::KeepBoth).await;
        e.mock.seed_file("a.txt", b"theirs!");
        let f = e.create("a.txt", b"mine").await;
        e.d.db.set_base_etag(e.d.mount_id, "a.txt", Some("base")).await.unwrap();
        e.d.queue.enqueue(UploadTrigger::Close { inode: f }).await;
        e.until(async |e| e.status(f).await == SyncStatus::Cached).await;
        assert_eq!(std::fs::read(e.dir.path().join("a.txt")).unwrap(), b"theirs!");
        e.until(async |e| e.d.db.count_conflicts(e.d.mount_id).await.unwrap() == 1).await;
        e.d.resolve("a.txt", Keep::Mine, None).await.unwrap();
        e.until(async |e| e.status(f).await == SyncStatus::Cached).await;
        assert_eq!(e.cloud("a.txt").await.unwrap(), b"mine");
        assert_eq!(std::fs::read(e.dir.path().join("a.txt")).unwrap(), b"mine");
        e.no_copies_left().await;
        assert!(e.d.resolve("a.txt", Keep::Mine, None).await.unwrap_err().to_string().contains("no conflict"));
    }
}
