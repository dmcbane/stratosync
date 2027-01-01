use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use stratosync_core::{
    backend::RcloneBackend,
    base_store::BaseStore,
    config::{default_data_dir, Config, MountConfig},
    ipc::{IpcRequest, Keep, ResolveRequest},
    merge::{self, MergeOutcome},
    state::{original_name, Conflict, StateDb},
    types::FileEntry,
    Backend,
};

// ── List conflicts (default subcommand) ──────────────────────────────────────

/// One file waiting for a decision, as shown to the user.
fn describe(c: &Conflict, file: &Path, now: i64) -> String {
    use bytesize::ByteSize;
    let cloud = if c.remote_gone { "deleted".into() }
                else { format!("{}, changed {}", ByteSize(c.remote_size), when(c.remote_mtime)) };
    let copy = match (c.copied, c.copy_is_current()) {
        (_, true)        => "up to date",
        (Some(_), false) => "out of date (being updated, or the file is over conflict_copy_max_size)",
        (None, _)        => "none yet (being uploaded, or the file is over conflict_copy_max_size)",
    };
    let yours = if c.inode.is_some() { ByteSize(c.local_size).to_string() }
                else { "deleted or renamed; the cloud version will be back in a few seconds".into() };
    let hours = (now - c.detected_at).max(0) / 3600;
    let waiting = match hours { 0 => "less than an hour".into(), 1..=47 => format!("{hours} h"), h => format!("{} days", h / 24) };
    format!("  {}\n    yours: {yours}\n    cloud: {cloud}\n    safety copy of yours: {copy}\n    waiting for: {waiting}\n",
        file.display())
}

fn when(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M").to_string()
}

pub async fn list(config_path: &Path) -> Result<()> {
    let cfg = crate::config_io::load(config_path)?;
    let (mut any_waiting, mut any_copies) = (false, false);
    let now = chrono::Utc::now().timestamp();

    for mount in cfg.mounts.iter().filter(|m| m.enabled) {
        let Some((db, mount_id)) = open_db(mount).await? else { continue };
        let root = expand_tilde(&mount.resolved_mount_path());
        let waiting = db.conflicts(mount_id).await?;
        let copies = collect_conflict_entries(&db, mount_id).await?;
        if waiting.is_empty() && copies.is_empty() { continue; }
        println!("Mount: {}\n{}", mount.name, "─".repeat(60));

        if !waiting.is_empty() {
            any_waiting = true;
            println!("Waiting for your decision (oldest first):\n");
            for c in &waiting { println!("{}", describe(c, &root.join(&c.path), now)); }
        }
        if !copies.is_empty() {
            any_copies = true;
            println!("Both versions kept (yours is the copy):\n");
        }
        for copy in &copies {
            println!("  {}", copy.name);
            println!("    size: {}  |  modified: {}", bytesize::ByteSize(copy.size), when(copy.mtime));
            if let Some(file) = find_conflict_sibling(&db, mount_id, copy).await? {
                println!("    copy of: {}", root.join(file.remote_path.trim_start_matches('/')).display());
            }
            println!();
        }
    }

    if !any_waiting && !any_copies {
        println!("No conflicts found.");
        return Ok(());
    }
    println!("To resolve one, pass the path of the file:");
    println!("  stratosync conflicts diff    PATH                 show the differences");
    println!("  stratosync conflicts resolve PATH --keep mine     your version replaces the cloud's");
    println!("  stratosync conflicts resolve PATH --keep cloud    the cloud version replaces yours");
    if any_waiting {
        println!("  stratosync conflicts resolve PATH --keep both     yours becomes a copy next to it");
        println!("  stratosync conflicts resolve --all --keep both    the same for every waiting file");
    }
    println!("  stratosync conflicts merge   PATH                 combine two text versions");
    if any_copies { println!("  stratosync conflicts cleanup                      remove copies identical to their file"); }
    Ok(())
}

/// The state database of a mount, if the daemon has ever used that mount.
async fn open_db(mount: &MountConfig) -> Result<Option<(StateDb, u32)>> {
    let path = default_data_dir().join(format!("{}.db", mount.name));
    if !path.exists() { return Ok(None); }
    let db = StateDb::open(&path)?;
    Ok(db.get_mount_id(&mount.name).await?.map(|id| (db, id)))
}

// ── Path resolution ──────────────────────────────────────────────────────────

fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    p.to_owned()
}

/// The mount a path is in, and the path inside it.
fn split_path(cfg: &Config, user_path: &Path) -> Result<(MountConfig, String)> {
    let path = std::path::absolute(expand_tilde(user_path))?;
    cfg.mounts.iter().filter(|m| m.enabled).find_map(|m| {
        let rel = path.strip_prefix(expand_tilde(&m.resolved_mount_path())).ok()?;
        Some((m.clone(), rel.to_string_lossy().into_owned()))
    }).ok_or_else(|| anyhow::anyhow!("path {} is not under any configured mount", path.display()))
}

/// The row at a path as seen in the mount. A conflict copy is stored
/// elsewhere in the cloud, so go by folder and name for those.
async fn find_row(db: &StateDb, mount_id: u32, rel: &str) -> Result<Option<FileEntry>> {
    if let Some(e) = db.get_by_remote_path(mount_id, rel).await? { return Ok(Some(e)); }
    let (dir, name) = rel.rsplit_once('/').unwrap_or(("/", rel));
    match db.get_by_remote_path(mount_id, dir).await? {
        Some(dir) => db.get_by_parent_name(mount_id, dir.inode, name).await,
        None      => Ok(None),
    }
}

/// Find the `.conflict.*` sibling for a given entry, or if the entry itself
/// is a conflict sibling, find the canonical entry.
async fn find_conflict_sibling(
    db: &StateDb,
    mount_id: u32,
    entry: &FileEntry,
) -> Result<Option<FileEntry>> {
    // IMPORTANT: release the raw_conn MutexGuard BEFORE calling any other
    // StateDb async method — those methods also lock `conn`, and holding
    // the guard across an await on them would self-deadlock.
    let target_inode: Option<u64> = {
        let conn = db.raw_conn().await;

        if entry.name.contains(".conflict.") {
            if let Some(canonical_name) = original_name(&entry.name) {
                let rows: Vec<i64> = conn.prepare(
                    "SELECT inode FROM file_index
                     WHERE mount_id=?1 AND parent_inode=?2 AND name=?3"
                )?.query_map(
                    rusqlite::params![mount_id, entry.parent, canonical_name],
                    |r| r.get(0),
                )?.collect::<rusqlite::Result<_>>()?;
                rows.first().map(|&i| i as u64)
            } else {
                None
            }
        } else {
            // Entry is canonical — find sibling with `.conflict.` in name.
            let stem = Path::new(&entry.name).file_stem()
                .and_then(|s| s.to_str()).unwrap_or(&entry.name);
            let rows: Vec<i64> = conn.prepare(
                "SELECT inode FROM file_index
                 WHERE mount_id=?1 AND parent_inode=?2 AND name LIKE ?3
                 ORDER BY mtime DESC LIMIT 1"
            )?.query_map(
                rusqlite::params![mount_id, entry.parent, format!("{stem}.conflict.%")],
                |r| r.get(0),
            )?.collect::<rusqlite::Result<_>>()?;
            rows.first().map(|&i| i as u64)
        }
        // `conn` dropped here — lock released.
    };

    match target_inode {
        Some(inode) => db.get_by_inode(inode).await,
        None        => Ok(None),
    }
}

// ── resolve ──────────────────────────────────────────────────────────────────

/// Only the daemon carries out choices: it knows about running transfers
/// and programs that have the file open.
async fn ask_daemon(cfg: &Config, mount: &str, path: &str, keep: Keep, shown: Option<String>) -> Result<String> {
    let request = ResolveRequest { mount: mount.to_owned(), path: path.to_owned(), keep, shown };
    let answer = crate::ipc_client::request(&cfg.daemon.socket_path(),
        &IpcRequest { op: "resolve".into(), resolve: Some(request) }).await?;
    Ok(answer.as_str().context("the daemon sent an answer this version doesn't understand")?.to_owned())
}

pub async fn resolve(config_path: &Path, path: &Path, keep: Keep) -> Result<()> {
    let cfg = crate::config_io::load(config_path)?;
    let (mount, rel) = split_path(&cfg, path)?;
    let row = match open_db(&mount).await? {
        Some((db, mount_id)) => find_row(&db, mount_id, &rel).await?,
        None => None,
    };
    // Not found: the daemon knows if it was only just deleted.
    let stored = row.map_or(rel, |r| r.remote_path);
    println!("{}", ask_daemon(&cfg, &mount.name, &stored, keep, None).await?);
    Ok(())
}

pub async fn resolve_all(config_path: &Path, keep: Keep) -> Result<()> {
    anyhow::ensure!(keep == Keep::Both,
        "--all only works with --keep both: the other choices give up a version, so make them per file");
    let cfg = crate::config_io::load(config_path)?;
    let (mut done, mut failed) = (0, 0);
    for mount in cfg.mounts.iter().filter(|m| m.enabled) {
        let Some((db, mount_id)) = open_db(mount).await? else { continue };
        for c in db.conflicts(mount_id).await?.iter().filter(|c| c.inode.is_some()) {
            match ask_daemon(&cfg, &mount.name, &c.path, keep, None).await {
                Ok(answer) => { done += 1; println!("{answer}"); }
                Err(e)     => { failed += 1; eprintln!("{}: {e:#}", c.path); }
            }
        }
    }
    println!("{done} resolved, {failed} still waiting.");
    anyhow::ensure!(failed == 0, "{failed} conflicts could not be resolved");
    Ok(())
}

// ── merge and diff ───────────────────────────────────────────────────────────

/// Both versions of a file with a conflict, as local files.
struct Versions {
    db: StateDb,
    cfg: Config,
    mount: MountConfig,
    file: FileEntry,
    /// Set while the file waits for a decision. Otherwise both versions were
    /// kept: the file has the cloud's, and yours is in a copy.
    waiting: Option<Conflict>,
    mine: PathBuf,
    cloud: PathBuf,
    _tmp: TempDir,
}

/// Removed when dropped.
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) { eprintln!("warning: {}: {e}", self.0.display()); }
    }
}

async fn both_versions(config_path: &Path, path: &Path) -> Result<Versions> {
    let cfg = crate::config_io::load(config_path)?;
    let (mount, rel) = split_path(&cfg, path)?;
    let (db, mount_id) = open_db(&mount).await?
        .ok_or_else(|| anyhow::anyhow!("no database for mount '{}'", mount.name))?;
    let row = find_row(&db, mount_id, &rel).await?
        .ok_or_else(|| anyhow::anyhow!("file not found in database: {rel}"))?;
    let backend = RcloneBackend::new(&mount.remote)?;
    let tmp = mount.cache_dir().join(".meta").join(format!("conflict-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let _tmp = TempDir(tmp.clone());
    let cloud = tmp.join("cloud");

    if let Some(c) = db.conflict_of(row.inode).await? {
        anyhow::ensure!(!c.remote_gone, "'{}' was deleted in the cloud, so there is nothing to compare with", c.name);
        backend.download(&c.path, &cloud).await.context("downloading the cloud version")?;
        // Of the version just downloaded, or an older one: never a newer.
        let there = backend.stat(&c.path).await.context("asking the cloud")?;
        anyhow::ensure!(c.shows(Some(&there)),
            "'{}' has just changed in the cloud again. Try again in a minute.", c.name);
        let mine = c.cache_path.clone().context("no local version")?;
        return Ok(Versions { db, cfg, mount, file: row, waiting: Some(c), mine, cloud, _tmp });
    }
    let (file, copy) = db.conflict_pair(&row).await?
        .ok_or_else(|| anyhow::anyhow!("'{}' has no conflict", row.name))?;
    let mine = tmp.join("mine");
    backend.download(&copy.remote_path, &mine).await.context("downloading your version")?;
    backend.download(&file.remote_path, &cloud).await.context("downloading the cloud version")?;
    Ok(Versions { db, cfg, mount, file, waiting: None, mine, cloud, _tmp })
}

pub async fn merge(config_path: &Path, path: &Path) -> Result<()> {
    anyhow::ensure!(merge::git_available(), "git is required for merge but was not found in PATH");
    let v = both_versions(config_path, path).await?;
    let name = &v.file.name;
    let base = match v.db.get_base_hash(v.file.inode, v.file.mount_id).await? {
        Some(hash) => BaseStore::new(v.mount.cache_dir().join(".bases"))?.object_path(&hash),
        None => anyhow::bail!("the version '{name}' had before both changes is not known, so it can't be merged; \
                               compare them with `stratosync conflicts diff`"),
    };
    let (mine, cloud) = (std::fs::read(&v.mine)?, std::fs::read(&v.cloud)?);
    let known = std::fs::read(&base).with_context(|| format!("reading the version before both changes ({})", base.display()))?;
    // Then it is from after the conflict, and merging would undo their changes.
    anyhow::ensure!(known != cloud, "'{name}' was synced again since, so it can't be merged automatically; \
                                     compare them with `stratosync conflicts diff`");
    let in_mount = expand_tilde(&v.mount.resolved_mount_path()).join(v.file.remote_path.trim_start_matches('/'));
    match merge::try_three_way_merge(&base, &v.mine, &v.cloud) {
        MergeOutcome::Clean(merged) => {
            // Through the mount, so the daemon sees an ordinary edit.
            let expected = if v.waiting.is_some() { &mine } else { &cloud };
            anyhow::ensure!(std::fs::read(&in_mount)? == *expected, "'{name}' was edited meanwhile; try again");
            let file = std::fs::OpenOptions::new().write(true).truncate(true).open(&in_mount)
                .with_context(|| format!("open {}", in_mount.display()))?;
            std::io::Write::write_all(&mut &file, &merged)?;
            file.sync_all()?;
            drop(file);
            let (keep, shown) = match &v.waiting {
                Some(c) => (Keep::Mine, c.remote_etag.clone()),
                None    => (Keep::Cloud, None), // the file is merged; the copy can go
            };
            ask_daemon(&v.cfg, &v.mount.name, &v.file.remote_path, keep, shown).await
                .context("merged into the file, but the conflict is still open")?;
            println!("Merged both versions of '{name}'; uploading the result.");
        }
        MergeOutcome::ConflictMarkers(marked) => {
            let draft = save_draft(&default_data_dir().join("merges"), &v.mount.name, v.file.inode, name, &marked)?;
            let keep = if v.waiting.is_some() { "mine" } else { "cloud" };
            println!("Some edits overlap, so nothing was changed. A draft with both is here:");
            match (quoted(&draft), quoted(&in_mount)) {
                (Some(from), Some(to)) => {
                    println!("  {}", draft.display());
                    println!("Edit it, copy it over the file, then finish:");
                    println!("  cp {from} {to}");
                    println!("  stratosync conflicts resolve {to} --keep {keep}");
                }
                _ => {
                    println!("  {draft:?}");
                    println!("Edit it, copy it over the file, then resolve the file with --keep {keep}.");
                    println!("(The name has unusual characters, so there is no command to copy here.)");
                }
            }
        }
        MergeOutcome::Failed(reason) => anyhow::bail!("merge failed: {reason}"),
    }
    Ok(())
}

/// In a folder of its own: other files can have the same name.
fn save_draft(merges: &Path, mount: &str, inode: u64, name: &str, data: &[u8]) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = merges.join(format!("{mount}-{inode}-{}", chrono::Utc::now().format("%Y%m%dT%H%M%S%3f")));
    std::fs::create_dir_all(merges).with_context(|| format!("create {}", merges.display()))?;
    // Fails if it exists, so an earlier draft is never overwritten.
    std::fs::DirBuilder::new().mode(0o700).create(&dir).with_context(|| format!("create {}", dir.display()))?;
    let draft = dir.join(name);
    std::fs::write(&draft, data).with_context(|| format!("write {}", draft.display()))?;
    Ok(draft)
}

/// For a command the user is going to paste: file names come from the cloud.
/// Quotes and backslashes go outside the quoted parts, where sh, bash, zsh and
/// fish agree on them. There is no common way to write control characters.
fn quoted(path: &Path) -> Option<String> {
    let s = path.to_str().filter(|s| !s.chars().any(char::is_control))?;
    let inner: String = s.chars().map(|c| match c {
        '\'' => r"'\''".to_owned(),
        '\\' => r"'\\'".to_owned(),
        c    => c.to_string(),
    }).collect();
    Some(format!("'{inner}'"))
}

pub async fn diff(config_path: &Path, path: &Path) -> Result<()> {
    let v = both_versions(config_path, path).await?;
    let status = std::process::Command::new("diff")
        .args(["-u", "--label", "cloud", "--label", "yours"]).arg(&v.cloud).arg(&v.mine)
        .status().context("failed to run diff")?;
    // diff exits 0=same, 1=different, 2=error
    anyhow::ensure!(matches!(status.code(), Some(0 | 1)), "diff command failed");
    Ok(())
}

// ── cleanup ──────────────────────────────────────────────────────────────────

/// Walk every existing conflict entry and remove those whose content is
/// identical to their canonical sibling. Genuinely-differing conflicts are
/// left alone for manual resolution via keep-local/keep-remote/merge.
pub async fn cleanup(config_path: &Path, dry_run: bool) -> Result<()> {
    let cfg = crate::config_io::load(config_path)?;
    let mut total_checked = 0usize;
    let mut total_removed = 0usize;
    let mut total_kept = 0usize;
    let mut total_skipped = 0usize;

    for mount in cfg.mounts.iter().filter(|m| m.enabled) {
        let db_path = default_data_dir().join(format!("{}.db", mount.name));
        if !db_path.exists() { continue; }

        let db = StateDb::open(&db_path)?;
        let Some(mount_id) = db.get_mount_id(&mount.name).await? else { continue };
        let backend_dyn: Arc<dyn Backend> =
            Arc::new(RcloneBackend::new(&mount.remote)?);

        // Collect all conflict entries: by status or by filename pattern.
        let entries = collect_conflict_entries(&db, mount_id).await?;
        if entries.is_empty() {
            continue;
        }

        let total = entries.len();
        println!("Mount: {} ({total} conflict entries)", mount.name);
        println!("{}", "─".repeat(60));

        let work_dir = mount.cache_dir().join(".meta").join("cleanup");
        std::fs::create_dir_all(&work_dir)
            .with_context(|| format!("create {}", work_dir.display()))?;

        for (i, sibling) in entries.into_iter().enumerate() {
            total_checked += 1;
            let idx = i + 1;

            let line_prefix = format!("  [{idx:>3}/{total}] {}", sibling.name);
            print_progress(&line_prefix, "…");

            let Some(canonical) = find_conflict_sibling(&db, mount_id, &sibling).await? else {
                finish_progress(&line_prefix, "SKIP (no canonical in DB)");
                total_skipped += 1;
                continue;
            };

            // Fast path: stat both sides and compare content hashes. For
            // Google Drive / OneDrive etc. this is decisive with zero
            // downloads. Falls back to a byte-level comparison only when
            // the provider doesn't expose a content hash for one side.
            let equal = match run_with_spinner(&line_prefix, "stat", async {
                stratosync_core::content::stat_remote_eq(
                    &canonical.remote_path, &sibling.remote_path, &backend_dyn,
                ).await
            }).await {
                Ok(stratosync_core::content::StatEqResult::Equal) => true,
                Ok(stratosync_core::content::StatEqResult::Different) => false,
                Ok(stratosync_core::content::StatEqResult::Unknown) => {
                    // Fall back to byte comparison.
                    let fallback = match canonical.cache_path.as_ref() {
                        Some(cp) if cp.exists() => run_with_spinner(&line_prefix, "verify", async {
                            stratosync_core::content::local_eq_remote(
                                cp, &sibling.remote_path, &backend_dyn,
                            ).await.map(|(eq, _)| eq)
                        }).await,
                        _ => run_with_spinner(&line_prefix, "download", async {
                            stratosync_core::content::remote_eq_remote(
                                &canonical.remote_path, &sibling.remote_path,
                                &backend_dyn, &work_dir,
                            ).await
                        }).await,
                    };
                    match fallback {
                        Ok(eq) => eq,
                        Err(e) => {
                            finish_progress(&line_prefix,
                                &format!("SKIP (comparison failed: {e})"));
                            total_skipped += 1;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    // Most common case: the conflict sibling's remote file
                    // no longer exists (deleted out-of-band, or never made it
                    // during an earlier aborted resolution). The DB still
                    // tracks it, so clean up the orphan row.
                    let err_msg = format!("{e}");
                    let is_missing = err_msg.contains("not found")
                        || err_msg.contains("directory not found");
                    if is_missing {
                        if dry_run {
                            finish_progress(&line_prefix,
                                "WOULD REMOVE (orphan: remote gone)");
                            total_removed += 1;
                        } else {
                            match db.delete_entry(sibling.inode).await {
                                Ok(_) => {
                                    finish_progress(&line_prefix,
                                        "REMOVED (orphan: remote gone)");
                                    total_removed += 1;
                                }
                                Err(de) => {
                                    finish_progress(&line_prefix,
                                        &format!("SKIP (db delete failed: {de})"));
                                    total_skipped += 1;
                                }
                            }
                        }
                    } else {
                        finish_progress(&line_prefix,
                            &format!("SKIP (stat failed: {e})"));
                        total_skipped += 1;
                    }
                    continue;
                }
            };

            if !equal {
                finish_progress(&line_prefix, "KEEP (content differs)");
                total_kept += 1;
                continue;
            }

            if dry_run {
                finish_progress(&line_prefix, "WOULD REMOVE");
                total_removed += 1;
                continue;
            }

            // Spurious conflict — delete from remote + DB
            match backend_dyn.delete(&sibling.remote_path).await {
                Ok(()) | Err(stratosync_core::types::SyncError::NotFound(_)) => {}
                Err(e) => {
                    finish_progress(&line_prefix,
                        &format!("SKIP (remote delete failed: {e})"));
                    total_skipped += 1;
                    continue;
                }
            }
            if let Err(e) = db.delete_entry(sibling.inode).await {
                finish_progress(&line_prefix,
                    &format!("SKIP (db delete failed: {e})"));
                total_skipped += 1;
                continue;
            }
            finish_progress(&line_prefix, "REMOVED");
            total_removed += 1;
        }
        println!();
    }

    println!("Summary: checked={total_checked} removed={total_removed} kept={total_kept} skipped={total_skipped}");
    if dry_run && total_removed > 0 {
        println!("Re-run without --dry-run to actually remove the spurious conflicts.");
    }
    Ok(())
}

/// Write a single-line progress indicator: `<prefix> ... <state>` with a
/// carriage return so it can be overwritten by later calls.
fn print_progress(prefix: &str, state: &str) {
    use std::io::Write;
    // Trailing spaces clear any longer previous line.
    print!("\r{prefix} ... {state}    ");
    let _ = std::io::stdout().flush();
}

/// Finalize the progress line with a terminal newline so the next line
/// starts fresh. Pads with spaces to wipe any previous state text.
fn finish_progress(prefix: &str, result: &str) {
    println!("\r{prefix} ... {result}                                        ");
}

/// Run a future while updating the progress line with elapsed seconds.
/// Spawns a background ticker that prints `(elapsed Ns)` every second so
/// long rclone calls look alive.
async fn run_with_spinner<F, T>(prefix: &str, stage: &str, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let start = std::time::Instant::now();
    let prefix_owned = prefix.to_string();
    let stage_owned = stage.to_string();
    let ticker = tokio::spawn(async move {
        // First tick: show stage immediately, then update every second.
        print_progress(&prefix_owned, &stage_owned);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let elapsed = start.elapsed().as_secs();
            print_progress(&prefix_owned, &format!("{stage_owned} ({elapsed}s)"));
        }
    });
    let out = fut.await;
    ticker.abort();
    out
}

/// Collect every conflict copy — either by `status='conflict'` or by
/// filename pattern `%.conflict.%`. Files waiting for a decision (conflict
/// with local content) are not copies: `cleanup` must never touch them.
/// Results are deduplicated by inode so a sibling that matches both
/// conditions appears only once.
async fn collect_conflict_entries(db: &StateDb, mount_id: u32) -> Result<Vec<FileEntry>> {
    let conn = db.raw_conn().await;
    let rows: Vec<u64> = conn.prepare(
        "SELECT inode FROM file_index
         WHERE mount_id=?1 AND (status='conflict' OR name LIKE '%.conflict.%')
           AND NOT (status='conflict' AND cache_path IS NOT NULL)
         ORDER BY mtime DESC",
    )?
    .query_map(rusqlite::params![mount_id], |r| Ok(r.get::<_, i64>(0)? as u64))?
    .collect::<rusqlite::Result<_>>()?;

    drop(conn);

    // Deduplicate: a sibling satisfies both conditions so appears once in the
    // SQL result but could map to the same inode twice if the query is ever
    // changed to use UNION.  Using a seen-set is defensive.
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for inode in rows {
        if seen.insert(inode) {
            if let Some(e) = db.get_by_inode(inode).await? {
                out.push(e);
            }
        }
    }
    Ok(out)
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use stratosync_core::{
        backend::mock::MockBackend,
        state::{NewFileEntry, StateDb},
        types::{FileKind, SyncStatus, FUSE_ROOT_INODE},
    };

    async fn setup_db() -> (StateDb, u32) {
        let db = StateDb::in_memory().unwrap();
        db.migrate().await.unwrap();
        let mount_id = db.upsert_mount(
            "test", "mock:/", "/mnt/test",
            "/tmp/stratosync-test-cache", 5 << 30, 60,
        ).await.unwrap();
        db.insert_root(&NewFileEntry {
            mount_id, parent: 0,
            name: "/".into(), remote_path: "/".into(),
            kind: FileKind::Directory, size: 0,
            mtime: SystemTime::UNIX_EPOCH, etag: None,
            status: SyncStatus::Remote,
            cache_path: None, cache_size: None,
        }).await.unwrap();
        (db, mount_id)
    }

    async fn insert_canonical(
        db: &StateDb,
        mount_id: u32,
        name: &str,
        cache_path: Option<PathBuf>,
    ) -> u64 {
        // The DB trigger enforces: status=Cached requires cache_path.
        // Use Remote when no local file is provided.
        let (status, cache_size) = if cache_path.is_some() {
            (SyncStatus::Cached, Some(100))
        } else {
            (SyncStatus::Remote, None)
        };
        db.insert_file(&NewFileEntry {
            mount_id,
            parent: FUSE_ROOT_INODE,
            name: name.into(),
            remote_path: format!("/{name}"),
            kind: FileKind::File,
            size: 100,
            mtime: SystemTime::now(),
            etag: Some("etag-canonical".into()),
            status,
            cache_path,
            cache_size,
        }).await.unwrap()
    }

    async fn insert_sibling(db: &StateDb, mount_id: u32, sibling_name: &str) -> u64 {
        db.insert_file(&NewFileEntry {
            mount_id,
            parent: FUSE_ROOT_INODE,
            name: sibling_name.into(),
            remote_path: format!(".stratosync-conflicts/{sibling_name}"),
            kind: FileKind::File,
            size: 80,
            mtime: SystemTime::now(),
            etag: None,
            status: SyncStatus::Conflict,
            cache_path: None,
            cache_size: None,
        }).await.unwrap()
    }

    // ── find_conflict_sibling ────────────────────────────────────────────────

    #[tokio::test]
    async fn find_sibling_from_canonical() {
        let (db, mount_id) = setup_db().await;
        let canonical_inode = insert_canonical(&db, mount_id, "report.pdf", None).await;
        let sibling_inode =
            insert_sibling(&db, mount_id, "report.conflict.20250101T000000Z.deadbeef.pdf").await;

        let canonical = db.get_by_inode(canonical_inode).await.unwrap().unwrap();
        let found = find_conflict_sibling(&db, mount_id, &canonical).await.unwrap();

        assert!(found.is_some(), "should find conflict sibling from canonical");
        assert_eq!(found.unwrap().inode, sibling_inode);
    }

    #[tokio::test]
    async fn find_canonical_from_sibling() {
        let (db, mount_id) = setup_db().await;
        let canonical_inode = insert_canonical(&db, mount_id, "report.pdf", None).await;
        let sibling_inode =
            insert_sibling(&db, mount_id, "report.conflict.20250101T000000Z.deadbeef.pdf").await;

        let sibling = db.get_by_inode(sibling_inode).await.unwrap().unwrap();
        let found = find_conflict_sibling(&db, mount_id, &sibling).await.unwrap();

        assert!(found.is_some(), "should find canonical from sibling");
        assert_eq!(found.unwrap().inode, canonical_inode);
    }

    /// A copy is shown next to its file but stored elsewhere in the cloud, so
    /// the path the user sees matches no cloud path.
    #[tokio::test]
    async fn a_copy_is_found_by_the_path_the_user_sees() {
        let (db, mount_id) = setup_db().await;
        let file = insert_canonical(&db, mount_id, "report.pdf", None).await;
        let name = "report.conflict.20250101T000000Z.deadbeef.pdf";
        let copy = insert_sibling(&db, mount_id, name).await;
        insert_canonical(&db, mount_id, "report", None).await; // not its file

        for path in [name.to_owned(), format!(".stratosync-conflicts/{name}")] {
            let row = find_row(&db, mount_id, &path).await.unwrap().unwrap();
            assert_eq!(row.inode, copy);
            let (f, c) = db.conflict_pair(&row).await.unwrap().unwrap();
            assert_eq!((f.inode, c.inode), (file, copy));
        }
        let row = db.get_by_inode(file).await.unwrap().unwrap();
        assert_eq!(db.conflict_pair(&row).await.unwrap().unwrap().1.inode, copy);
        let other = db.get_by_remote_path(mount_id, "/report").await.unwrap().unwrap();
        assert!(db.conflict_pair(&other).await.unwrap().is_none());
        assert!(find_row(&db, mount_id, "nothing/here").await.unwrap().is_none());
    }

    #[test]
    fn printed_commands_are_safe_to_paste() {
        for name in ["plain.txt", "it's; $(touch oops) `x`.txt", r"a\'; echo oops; '\\", r"end\", "é \"q\" !x"] {
            let q = quoted(Path::new(name)).unwrap();
            for shell in ["sh", "bash"] {
                let out = std::process::Command::new(shell)
                    .args(["-c", &format!("printf %s {q}")]).output().unwrap();
                assert_eq!(String::from_utf8(out.stdout).unwrap(), name, "{shell}: {q}");
            }
            // fish also reads backslashes inside quotes: there must be none.
            assert!(!q.replace(r"'\''", "").replace(r"'\\'", "").contains('\\'), "{q}");
        }
        for name in ["two\nlines", "esc\u{1b}[2J", "c1\u{9b}"] { assert_eq!(quoted(Path::new(name)), None); }
    }

    #[test]
    fn drafts_never_replace_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let a = save_draft(dir.path(), "m", 7, "notes.txt", b"a").unwrap();
        let b = save_draft(dir.path(), "m", 8, "notes.txt", b"b").unwrap();
        assert_eq!((std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()), (b"a".to_vec(), b"b".to_vec()));
        assert_eq!(a.file_name().unwrap(), "notes.txt");
    }

    /// `cleanup` deletes what this returns from the cloud, and the path of a
    /// waiting file is where the other person's version is.
    #[tokio::test]
    async fn a_waiting_file_is_not_a_copy() {
        let (db, mount_id) = setup_db().await;
        let file = insert_canonical(&db, mount_id, "a.txt", Some("/c/a.txt".into())).await;
        db.set_status(file, SyncStatus::Dirty).await.unwrap();
        let mock = MockBackend::default();
        mock.seed_file("/a.txt", b"theirs");
        let there = mock.stat("/a.txt").await.unwrap();
        assert!(db.open_conflict(file, "/a.txt", &there, "copies/a").await.unwrap());
        assert!(collect_conflict_entries(&db, mount_id).await.unwrap().is_empty());

        let c = db.conflict_of(file).await.unwrap().unwrap();
        let text = describe(&c, Path::new("/m/a.txt"), c.detected_at + 3 * 86400);
        for part in ["/m/a.txt", "yours: 100 B", "cloud: 6 B", "none yet", "3 days"] {
            assert!(text.contains(part), "{part:?} missing in {text}");
        }
        db.conflict_copied(&c).await.unwrap();
        db.set_conflict_remote(c.id, None).await.unwrap();
        let text = describe(&db.conflict_of(file).await.unwrap().unwrap(), Path::new("a"), c.detected_at);
        assert!(text.contains("cloud: deleted") && text.contains("up to date"), "{text}");
    }

    /// `collect_conflict_entries` must return each sibling exactly once even
    /// though it matches BOTH the status='conflict' and name LIKE conditions.
    #[tokio::test]
    async fn collect_conflict_entries_no_duplicates() {
        let (db, mount_id) = setup_db().await;
        insert_canonical(&db, mount_id, "file.txt", None).await;
        insert_sibling(&db, mount_id, "file.conflict.20250101T000000Z.deadbeef.txt").await;

        let entries = collect_conflict_entries(&db, mount_id).await.unwrap();
        assert_eq!(entries.len(), 1, "sibling should appear exactly once, got: {entries:?}");
    }
}
