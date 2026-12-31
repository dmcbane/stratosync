/// Backend abstraction: the `Backend` trait and `RcloneBackend` implementation.
///
/// See docs/architecture/05-backend.md for design rationale.
pub(crate) mod delta;
pub(crate) mod rclone_config;
pub mod webdav;

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Result};
use async_trait::async_trait;
use tracing::{debug, info, warn};

use crate::types::{RemoteMetadata, RcloneLsJsonEntry, SyncError};

// ── Remote About ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct RemoteAbout {
    /// Total capacity in bytes (None if unknown).
    pub total: Option<u64>,
    /// Used bytes (None if unknown).
    pub used:  Option<u64>,
    /// Free bytes (None if unknown).
    pub free:  Option<u64>,
}

// ── Backend trait ─────────────────────────────────────────────────────────────

#[async_trait]
pub trait Backend: Send + Sync + 'static {
    // Metadata -----------------------------------------------------------

    /// Stat a single remote path. Returns `SyncError::NotFound` if absent.
    async fn stat(&self, path: &str) -> Result<RemoteMetadata, SyncError>;

    /// List the immediate children of a remote directory.
    async fn list(&self, path: &str) -> Result<Vec<RemoteMetadata>, SyncError>;

    /// Recursively list all files under a remote path.
    /// For large remotes this may be slow; callers should run it in a background task.
    async fn list_recursive(&self, path: &str) -> Result<Vec<RemoteMetadata>, SyncError>;

    // Data transfer ------------------------------------------------------

    /// Download a remote file to a local path.
    /// The local path must be a full file path (not a directory).
    async fn download(&self, remote: &str, local: &Path) -> Result<(), SyncError>;

    /// Download with periodic progress callbacks. Each call to `progress`
    /// reports total bytes transferred so far for this attempt. Default
    /// impl falls back to `download` and never fires the callback —
    /// backends that can't surface progress (mock, webdav-via-GET)
    /// inherit this. RcloneBackend overrides to pipe rclone's
    /// `--stats=1s --stats-one-line` output through the channel.
    async fn download_with_progress(
        &self,
        remote:    &str,
        local:     &Path,
        _progress: tokio::sync::mpsc::Sender<u64>,
    ) -> Result<(), SyncError> {
        self.download(remote, local).await
    }

    /// Download a byte range of a remote file into memory.
    /// Returns the bytes `[offset .. offset+len]` (or fewer if past EOF).
    /// Default returns `NotSupported` — backends that don't support ranges
    /// fall back to blocking on the full download.
    async fn download_range(
        &self,
        _remote: &str,
        _offset: u64,
        _len: u64,
    ) -> Result<Vec<u8>, SyncError> {
        Err(SyncError::NotSupported)
    }

    // Mutations ----------------------------------------------------------

    /// Upload a local file to a remote path.
    /// `if_match` is an optional ETag for optimistic concurrency;
    /// if the remote ETag doesn't match, returns `SyncError::Conflict`.
    async fn upload(
        &self,
        local:    &Path,
        remote:   &str,
        if_match: Option<&str>,
    ) -> Result<RemoteMetadata, SyncError>;

    /// Upload with periodic progress callbacks. Each call to `progress`
    /// reports total bytes transferred so far for this attempt. The
    /// default implementation falls back to `upload` and never fires
    /// the callback — backends that can't surface progress (mock,
    /// webdav-via-PUT) inherit this. RcloneBackend overrides to pipe
    /// rclone's `--stats=1s --stats-one-line` output through the
    /// callback.
    async fn upload_with_progress(
        &self,
        local:    &Path,
        remote:   &str,
        if_match: Option<&str>,
        _progress: tokio::sync::mpsc::Sender<u64>,
    ) -> Result<RemoteMetadata, SyncError> {
        self.upload(local, remote, if_match).await
    }

    /// Create a remote directory (and any missing parents).
    async fn mkdir(&self, path: &str) -> Result<(), SyncError>;

    /// Delete a remote file.
    async fn delete(&self, path: &str) -> Result<(), SyncError>;

    /// Remove an empty remote directory.
    async fn rmdir(&self, path: &str) -> Result<(), SyncError>;

    /// Move/rename a remote path.
    async fn rename(&self, from: &str, to: &str) -> Result<(), SyncError>;

    // Quota / info -------------------------------------------------------

    /// Query the remote's storage quota.
    async fn about(&self) -> Result<RemoteAbout, SyncError>;

    // Change detection ---------------------------------------------------

    /// Whether this backend supports efficient delta change detection
    /// (e.g. Google Drive pageToken, OneDrive deltaLink).
    fn supports_delta(&self) -> bool;

    /// Fetch changes since a token. Returns (changes, next_token).
    /// If `!supports_delta()` this always returns `Err(SyncError::Fatal(...))`.
    async fn changes_since(
        &self,
        token: &str,
    ) -> Result<(Vec<crate::types::RemoteChange>, String), SyncError>;

    /// Get the initial change token for delta polling.
    /// Only valid when `supports_delta()` returns true.
    async fn get_start_token(&self) -> Result<String, SyncError> {
        Err(SyncError::Fatal("delta not supported for this backend".into()))
    }
}

// ── Rclone error parsing ─────────────────────────────────────────────────────

/// Extract human-readable message from rclone's JSON stderr.
/// Rclone outputs lines like: {"level":"error","msg":"the actual message",...}
/// Falls back to first line of stderr (truncated to 200 chars) if not JSON.
fn parse_rclone_error(stderr: &str) -> String {
    // Try to find the last "msg" value from rclone's JSON log lines
    for line in stderr.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
                // `--stats=1s` stats lines are logged at the same level
                // as errors and usually come last; their `msg` is the
                // progress summary ("0 B / 0 B, -, 0 B/s, ETA -"), never
                // the failure reason.
                if parsed.get("stats").is_some() {
                    continue;
                }
                if let Some(msg) = parsed.get("msg").and_then(|v| v.as_str()) {
                    return msg.to_string();
                }
            }
        }
    }
    // Fall back: first meaningful line, truncated
    let first = stderr.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(stderr);
    if first.len() > 200 {
        format!("{}...", &first[..200])
    } else {
        first.to_string()
    }
}

/// Top-level folders that OneDrive won't open for any program: its Personal
/// Vault. rclone fails the whole listing because of it.
fn locked_folders(stderr: &str) -> Vec<String> {
    stderr.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
        .filter(|v| v["msg"].as_str().is_some_and(|m|
            m.contains("invalidResourceId") && m.contains("ObjectHandle is Invalid")))
        .filter_map(|v| v["object"].as_str().map(str::to_owned))
        .filter(|f| !f.is_empty() && !f.contains('/'))
        .collect()
}

/// A name as an rclone filter that matches only that name.
fn escape_glob(name: &str) -> String {
    name.chars().flat_map(|c| "\\*?[]{}".contains(c).then_some('\\').into_iter().chain([c])).collect()
}

/// `(stats.bytes, stats.totalBytes)` from a JSON-log stats line.
fn parse_json_stats(line: &str) -> Option<(u64, Option<u64>)> {
    let parsed: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let stats = parsed.get("stats")?;
    Some((stats.get("bytes")?.as_u64()?, stats.get("totalBytes").and_then(|t| t.as_u64())))
}

/// Does this stderr line show the transfer is alive? rclone with
/// `--stats=1s` prints a stats line every second even when nothing
/// moves, so a stats line only counts when the byte count changed (a
/// change, not an increase: a retry restarts from 0) or every byte is
/// already sent (the provider may take minutes to commit a large
/// upload). Any other log line is rclone doing something, so it counts.
fn stderr_line_shows_liveness(line: &str, last_bytes: &mut Option<u64>) -> bool {
    let Some((bytes, total)) = parse_json_stats(line) else { return true };
    let changed = *last_bytes != Some(bytes);
    *last_bytes = Some(bytes);
    changed || total.is_some_and(|t| t > 0 && bytes >= t)
}

/// Parse the bytes-uploaded value from a single line of `rclone --stats=1s
/// --stats-one-line` output. Returns `None` for lines that aren't
/// transfer-progress lines (rclone emits other log lines too — debug,
/// info about the transfer plan, errors).
///
/// Supports two formats:
/// 1. **JSON-log mode** (active when rclone is invoked with
///    `--use-json-log`, which we always do). Each line is a JSON
///    envelope; periodic stats lines have a top-level `stats.bytes`
///    field with the bytes-so-far count. The visible `msg` string
///    *does NOT* include the literal "Transferred:" prefix in this
///    mode — rclone strips it. We rely on `stats.bytes` instead.
///    This was the regression that made beta.5/beta.6 in-flight
///    progress always read 0 in production: the parser was looking
///    for a "Transferred:" substring that never appears in JSON-log
///    mode.
/// 2. **Plain-text mode** (rclone without --use-json-log). Lines
///    look like:
///
///    ```text
///    Transferred:        1.234 MiB / 5.678 MiB, 22%, 100 KiB/s, ETA 1m
///    2026/05/07 12:34:56 INFO  : Transferred:   1 MiB / 1 MiB, ...
///    Transferred:        0 / 0 Bytes, -, 0 B/s, ETA -
///    ```
///
///    We extract the first quantity (left of the `/`), reusing the
///    project's `parse_size` so byte/KiB/MiB/GiB/TiB units are
///    handled the same way as the rest of the config pipeline.
pub(crate) fn parse_rclone_progress_line(line: &str) -> Option<u64> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('{') {
        // JSON-log mode. Read stats.bytes; bail on anything that
        // doesn't have it (other log entries like errors and notes).
        return parse_json_stats(trimmed).map(|(bytes, _)| bytes);
    }
    // Plain-text fallback.
    let (_, after) = line.split_once("Transferred:")?;
    let after = after.trim_start();
    // Some rclone output forms put a count of files here (e.g.
    // "Transferred:           5 / 10, 50%" — the multi-file overall
    // line). We only care about the *byte* line, which always has a
    // unit on the second quantity. Detect by scanning for "Bytes",
    // "iB", or "B/" — if the line doesn't contain a byte-unit at all,
    // it's a file-count line and we skip.
    if !after.contains("Bytes") && !after.contains("iB") && !after.contains(" B,") {
        return None;
    }
    let (qty, _) = after.split_once('/')?;
    let qty = qty.trim();
    // rclone occasionally pads with tabs; `trim` handles that.
    crate::config::parse_size(qty).ok()
}

// ── RcloneBackend ─────────────────────────────────────────────────────────────

/// Drives rclone as an external subprocess.
/// One instance per configured mount.
pub struct RcloneBackend {
    /// The rclone remote+path prefix, e.g. "gdrive:/" or "onedrive:/Documents"
    pub remote_root: String,
    /// Path to the rclone binary (resolved at construction time).
    pub rclone_bin:  std::path::PathBuf,
    /// Extra flags to pass to every rclone invocation.
    pub extra_flags: Vec<String>,
    /// Wall-clock timeout for quick metadata operations (`stat`, `lsjson`,
    /// `mkdir`, `delete`, …) that go through `run`. These should always
    /// complete fast, so a fixed deadline is appropriate.
    pub timeout:     Duration,
    /// Stall timeout for data transfers (upload/download) that go through
    /// `run_with_progress`. A transfer is aborted only after making *no*
    /// progress for this long — not on a fixed wall-clock — so an
    /// arbitrarily large but actively-progressing transfer runs to
    /// completion. A fixed deadline here is what made large uploads to
    /// Google Drive fail forever (see docs/dev-journal).
    pub stall_timeout: Duration,
    /// Limits on simultaneous rclone processes. Each one costs 40-70 MB, so
    /// an unbounded burst (a recursive delete, a file manager probing a
    /// folder) could exhaust memory and get the whole daemon killed. No
    /// call holds two permits. Transfers are limited by their callers.
    meta_slots:  tokio::sync::Semaphore,
    range_slots: tokio::sync::Semaphore,
    /// Optional delta provider for efficient change detection.
    delta: Option<Box<dyn delta::DeltaProvider>>,
}

const META_SLOTS: usize = 6;
const RANGE_SLOTS: usize = 4;

impl RcloneBackend {
    /// Locate the rclone binary on $PATH or via $STRATOSYNC_RCLONE.
    pub fn which_rclone() -> Result<std::path::PathBuf> {
        which_rclone()
    }

    pub fn new(remote_root: impl Into<String>) -> Result<Self> {
        let rclone_bin = which_rclone()?;
        Ok(Self::with_binary(remote_root, rclone_bin))
    }

    /// Construct a backend with an explicit rclone binary path, bypassing
    /// PATH / `STRATOSYNC_RCLONE` resolution. Used by tests that
    /// substitute a fake rclone, and by callers that have already
    /// resolved the binary.
    pub fn with_binary(
        remote_root: impl Into<String>,
        rclone_bin:  impl Into<std::path::PathBuf>,
    ) -> Self {
        Self {
            delta: None, // initialized asynchronously via init_delta()
            remote_root: remote_root.into(),
            rclone_bin:  rclone_bin.into(),
            extra_flags: vec![
                "--log-level".into(), "ERROR".into(),
                "--use-json-log".into(),
            ],
            timeout:       Duration::from_secs(120),
            stall_timeout: Duration::from_secs(120),
            meta_slots:    tokio::sync::Semaphore::new(META_SLOTS),
            range_slots:   tokio::sync::Semaphore::new(RANGE_SLOTS),
        }
    }

    /// Override the transfer stall timeout (default 120 s of no progress).
    pub fn with_stall_timeout(mut self, d: Duration) -> Self {
        self.stall_timeout = d;
        self
    }

    /// Apply per-mount `[mount.rclone]` config: append `extra_flags`,
    /// `--bwlimit`, `--transfers`, `--checkers`, and override the stall
    /// timeout if `stall_timeout_secs` is set. These knobs were defined
    /// in the config schema but silently dropped before this was wired in.
    pub fn with_rclone_config(mut self, cfg: &crate::config::RcloneConfig) -> Self {
        self.extra_flags.extend(cfg.extra_flags.iter().cloned());
        if let Some(bw) = &cfg.bwlimit {
            self.extra_flags.push("--bwlimit".into());
            self.extra_flags.push(bw.clone());
        }
        if let Some(t) = cfg.transfers {
            self.extra_flags.push("--transfers".into());
            self.extra_flags.push(t.to_string());
        }
        if let Some(c) = cfg.checkers {
            self.extra_flags.push("--checkers".into());
            self.extra_flags.push(c.to_string());
        }
        if let Some(s) = cfg.stall_timeout_secs {
            self.stall_timeout = Duration::from_secs(s);
        }
        self
    }

    /// Attempt to initialize delta (change token) support by reading the
    /// rclone config for this remote. Called once during daemon startup.
    /// On failure, logs a warning and leaves delta as None (falls back to
    /// full listing).
    pub async fn init_delta(&mut self) {
        let remote_name = rclone_config::extract_remote_name(&self.remote_root);

        let config = match rclone_config::rclone_config_show(&self.rclone_bin, remote_name).await {
            Ok(c) => c,
            Err(e) => {
                warn!("delta init: could not read rclone config for {remote_name}: {e}");
                return;
            }
        };

        let rclone_type = match config.get("type") {
            Some(t) => t.as_str(),
            None => {
                debug!("delta init: no 'type' field in rclone config for {remote_name}");
                return;
            }
        };

        let provider_type = match delta::detect_provider(rclone_type) {
            Some(p) => p,
            None => {
                debug!("delta init: provider {rclone_type} does not support delta");
                return;
            }
        };

        match provider_type {
            delta::ProviderType::GoogleDrive => {
                let token_json = match config.get("token") {
                    Some(t) => t,
                    None => {
                        warn!("delta init: no 'token' field in rclone config for {remote_name} — delta disabled");
                        return;
                    }
                };
                let oauth = match rclone_config::parse_oauth_token(token_json) {
                    Ok(t) => t,
                    Err(e) => {
                        warn!("delta init: failed to parse OAuth token for {remote_name}: {e}");
                        return;
                    }
                };

                let set = |key: &str| config.get(key).filter(|v| !v.is_empty());
                // The change feed we use covers "My Drive" only.
                if set("team_drive").is_some() || set("shared_with_me").is_some_and(|v| v == "true") {
                    info!("{remote_name}: shared drives have no change feed here; listing everything instead");
                    return;
                }
                let root_folder_id = set("root_folder_id").cloned().unwrap_or_else(|| "root".to_string());
                let root_path = self.remote_root.split_once(':').map_or("", |(_, p)| p).to_owned();

                self.delta = Some(Box::new(delta::GoogleDriveDelta::new(
                    oauth,
                    root_folder_id,
                    root_path,
                    self.rclone_bin.clone(),
                    remote_name.to_string(),
                )));
                debug!("delta init: Google Drive delta enabled for {remote_name}");
            }
            delta::ProviderType::OneDrive => {
                let token_json = match config.get("token") {
                    Some(t) => t,
                    None => {
                        warn!("delta init: no 'token' field in rclone config for {remote_name} — delta disabled");
                        return;
                    }
                };
                let oauth = match rclone_config::parse_oauth_token(token_json) {
                    Ok(t) => t,
                    Err(e) => {
                        warn!("delta init: failed to parse OAuth token for {remote_name}: {e}");
                        return;
                    }
                };

                // Determine the remote sub-path. For "onedrive:/Documents",
                // extract "/Documents" as the root_path.
                let root_path = self.remote_root
                    .find(':')
                    .map(|i| &self.remote_root[i + 1..])
                    .unwrap_or("/")
                    .to_string();

                // OneDrive uses Microsoft Graph API
                let drive_url = config.get("drive_id")
                    .map(|id| format!("https://graph.microsoft.com/v1.0/drives/{id}"))
                    .unwrap_or_else(|| "https://graph.microsoft.com/v1.0/me/drive".to_string());

                self.delta = Some(Box::new(delta::OneDriveDelta::new(
                    oauth,
                    root_path,
                    drive_url,
                    self.rclone_bin.clone(),
                    remote_name.to_string(),
                )));
                debug!("delta init: OneDrive delta enabled for {remote_name}");
            }
        }
    }

    /// Build a fully-qualified rclone path: `{remote_root}{rel_path}`
    fn rpath(&self, rel: &str) -> String {
        // Avoid double slashes
        let root = self.remote_root.trim_end_matches('/');
        let rel  = rel.trim_start_matches('/');
        if rel.is_empty() {
            root.to_string()
        } else {
            format!("{}/{}", root, rel)
        }
    }

    /// Run an rclone command, returning stdout bytes.
    /// Kills the process on timeout. Limits output to 256MB.
    async fn run(&self, args: &[&str]) -> Result<Vec<u8>, SyncError> {
        use tokio::process::Command as TokioCommand;

        let mut cmd = TokioCommand::new(&self.rclone_bin);
        cmd.args(args);
        for f in &self.extra_flags {
            cmd.arg(f);
        }
        // Kill the process if it outlives the timeout (don't orphan it)
        cmd.kill_on_drop(true);

        // Wait for a slot before starting the clock.
        let _slot = self.meta_slots.acquire().await
            .map_err(|e| SyncError::Fatal(e.to_string()))?;
        debug!(args = ?args, "rclone invocation");

        let output = match tokio::time::timeout(self.timeout, cmd.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(SyncError::Fatal(format!("failed to spawn rclone: {e}"))),
            Err(_) => {
                // kill_on_drop handles cleanup
                return Err(SyncError::Network("rclone timed out".into()));
            }
        };

        // Guard against pathologically large output
        const MAX_OUTPUT: usize = 256 * 1024 * 1024;
        if output.stdout.len() > MAX_OUTPUT {
            return Err(SyncError::Fatal(format!(
                "rclone output exceeded {}MB limit", MAX_OUTPUT / (1024 * 1024),
            )));
        }

        if output.status.success() {
            return Ok(output.stdout);
        }

        let raw_stderr = String::from_utf8_lossy(&output.stderr);
        let code       = output.status.code().unwrap_or(-1);
        let msg        = parse_rclone_error(&raw_stderr);

        debug!(code, stderr = %msg, "rclone non-zero exit");

        Err(classify_failure(code, msg))
    }

    /// Run an rclone command and stream byte-progress through `progress`
    /// while the subprocess runs. Identical exit-code mapping to `run`,
    /// but stderr is captured line-by-line so each `Transferred:` line
    /// fires a `progress.send(bytes_uploaded)`. Best-effort: if the
    /// channel is closed (dashboard disconnected), progress sends are
    /// silently dropped — we never block the upload on a slow consumer.
    ///
    /// Used by `upload_with_progress`. Other rclone calls (lsjson,
    /// download, mkdir, …) don't need progress and stay on plain `run`.
    async fn run_with_progress(
        &self,
        args: &[&str],
        progress: tokio::sync::mpsc::Sender<u64>,
    ) -> Result<Vec<u8>, SyncError> {
        self.run_watched(args, progress, self.stall_timeout).await
    }

    /// `run_with_progress`, given up after `stall_timeout` without a sign of life.
    async fn run_watched(
        &self,
        args: &[&str],
        progress: tokio::sync::mpsc::Sender<u64>,
        stall_timeout: Duration,
    ) -> Result<Vec<u8>, SyncError> {
        self.run_watched_raw(args, progress, stall_timeout).await?.map_err(|(code, stderr)| {
            let msg = parse_rclone_error(&stderr);
            debug!(code, stderr = %msg, "rclone non-zero exit (with-progress)");
            classify_failure(code, msg)
        })
    }

    /// `run_watched`, with rclone's exit code and error output if it failed.
    async fn run_watched_raw(
        &self,
        args: &[&str],
        progress: tokio::sync::mpsc::Sender<u64>,
        stall_timeout: Duration,
    ) -> Result<Result<Vec<u8>, (i32, String)>, SyncError> {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::process::Command as TokioCommand;

        let mut cmd = TokioCommand::new(&self.rclone_bin);
        cmd.args(args);
        for f in &self.extra_flags {
            cmd.arg(f);
        }
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        debug!(args = ?args, "rclone invocation (with progress)");

        let mut child = cmd.spawn()
            .map_err(|e| SyncError::Fatal(format!("failed to spawn rclone: {e}")))?;

        let stdout = child.stdout.take()
            .ok_or_else(|| SyncError::Fatal("rclone stdout pipe missing".into()))?;
        let stderr = child.stderr.take()
            .ok_or_else(|| SyncError::Fatal("rclone stderr pipe missing".into()))?;

        // Liveness signal shared with the stall watchdog below. The stderr
        // task bumps it whenever a line shows real progress (see
        // `stderr_line_shows_liveness`); a counter that stops advancing
        // means the transfer is wedged.
        use std::sync::atomic::{AtomicU64, Ordering};
        let activity = std::sync::Arc::new(AtomicU64::new(0));
        let activity_stderr = std::sync::Arc::clone(&activity);

        let activity_stdout = std::sync::Arc::clone(&activity);

        // Drain stdout into memory in parallel so the pipe doesn't fill
        // and block rclone (it's normally small for `copyto` but we
        // want to be safe).
        let stdout_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut rd = BufReader::new(stdout);
            // Output is progress too: a listing prints as it goes.
            while tokio::io::AsyncReadExt::read_buf(&mut rd, &mut buf).await? > 0 {
                activity_stdout.fetch_add(1, Ordering::Relaxed);
            }
            Ok::<_, std::io::Error>(buf)
        });

        // Drain stderr line-by-line; emit progress on transfer lines,
        // collect everything for error mapping if the process fails.
        let stderr_task = tokio::spawn(async move {
            let mut full = String::new();
            let mut rd = BufReader::new(stderr);
            let mut last_bytes = None;
            let mut raw = Vec::new();
            // As bytes: file names in messages need not be valid text, and
            // giving up on one would make a healthy transfer look stalled.
            while { raw.clear(); rd.read_until(b'\n', &mut raw).await? > 0 } {
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim_end();
                if line.contains("\"level\":\"warning\"") { warn!("rclone: {}", parse_rclone_error(line)); }
                if stderr_line_shows_liveness(line, &mut last_bytes) {
                    activity_stderr.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(bytes) = parse_rclone_progress_line(line) {
                    // Channel closed = consumer gone; drop the value.
                    let _ = progress.try_send(bytes);
                }
                full.push_str(line);
                full.push('\n');
            }
            Ok::<_, std::io::Error>(full)
        });

        // Stall watchdog. Wait for rclone to exit, but abort if it makes
        // no progress for `stall_timeout`. Unlike a fixed wall-clock
        // deadline, this lets an arbitrarily large but progressing
        // transfer finish while still killing a genuinely wedged rclone.
        // `child.wait()` is cancel-safe, so re-racing it each loop is fine;
        // dropping the child on early return triggers `kill_on_drop`.
        let status = {
            let mut last_seen = activity.load(Ordering::Relaxed);
            loop {
                tokio::select! {
                    res = child.wait() => break match res {
                        Ok(s)  => s,
                        Err(e) => return Err(SyncError::Fatal(format!("rclone wait: {e}"))),
                    },
                    _ = tokio::time::sleep(stall_timeout) => {
                        let now = activity.load(Ordering::Relaxed);
                        if now == last_seen {
                            let secs = stall_timeout.as_secs();
                            return Err(SyncError::Network(format!(
                                "rclone stalled (no progress for {secs}s)"
                            )));
                        }
                        last_seen = now;
                    }
                }
            }
        };

        let stdout_bytes = stdout_task.await
            .map_err(|e| SyncError::Fatal(format!("stdout reader join: {e}")))?
            .map_err(SyncError::Io)?;
        let stderr_str = stderr_task.await
            .map_err(|e| SyncError::Fatal(format!("stderr reader join: {e}")))?
            .map_err(SyncError::Io)?;

        // Output-size cap mirrors `run`.
        const MAX_OUTPUT: usize = 256 * 1024 * 1024;
        if stdout_bytes.len() > MAX_OUTPUT {
            return Err(SyncError::Fatal(format!(
                "rclone output exceeded {}MB limit", MAX_OUTPUT / (1024 * 1024),
            )));
        }

        if status.success() {
            return Ok(Ok(stdout_bytes));
        }
        Ok(Err((status.code().unwrap_or(-1), stderr_str)))
    }

    /// Metadata of a file we just uploaded. The cloud's listing can lag
    /// behind the upload, so "not found" means "ask again", not "failed".
    async fn stat_after_upload(&self, remote: &str) -> Result<RemoteMetadata, SyncError> {
        for wait_ms in [500, 1000, 2000] {
            match self.stat(remote).await {
                Err(SyncError::NotFound(_)) => tokio::time::sleep(Duration::from_millis(wait_ms)).await,
                other => return other,
            }
        }
        self.stat(remote).await.map_err(|e| match e {
            SyncError::NotFound(m) => SyncError::Transient(format!("uploaded file not listed yet: {m}")),
            e => e,
        })
    }

    /// True if the remote already holds exactly the local file's bytes, as
    /// after an upload whose confirmation got lost. Hashes locally with one
    /// algorithm the remote reports, so nothing is downloaded.
    async fn remote_has_local_bytes(
        &self, local: &Path, hashes: &std::collections::HashMap<String, String>,
    ) -> Result<bool, SyncError> {
        let Some(kind) = ["md5", "sha1", "quickxor", "sha256"].into_iter()
            .find(|k| hashes.contains_key(*k)) else { return Ok(false) };
        let local = local.to_str()
            .ok_or_else(|| SyncError::Fatal("non-UTF8 local path".into()))?;
        // Hashing gigabytes takes a while: no fixed deadline.
        let (progress, _) = tokio::sync::mpsc::channel(1);
        let out = self.run_with_progress(
            &["hashsum", kind, local, "--stats=1s", "--stats-one-line", "--stats-log-level=ERROR"],
            progress,
        ).await?;
        let out = String::from_utf8_lossy(&out);
        Ok(out.split_whitespace().next() == hashes.get(kind).map(String::as_str))
    }

    /// `if_match` precondition for uploads. The stored ETag may be any
    /// spelling of any content hash (gdrive delta stores md5, `stat`
    /// prefers sha1; Graph sends uppercase sha1 or base64 quickxor while
    /// rclone reports hex), so compare it against *every* hash the remote
    /// lists, normalized — not only the one `stat` picks as its etag.
    /// Exact equality against that single value made every upload a
    /// conflict. Remotes with no content hashes (Google-native docs) keep
    /// the plain etag comparison.
    async fn check_if_match(&self, local: &Path, remote: &str, expected: &str) -> Result<(), SyncError> {
        let rp = self.rpath(remote);
        let bytes = match self.run(&["lsjson", "--no-modtime=false", "--hash", &rp]).await {
            Ok(b) => b,
            // File doesn't exist remotely yet — new file, safe to upload.
            Err(SyncError::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let entries: Vec<RcloneLsJsonEntry> = serde_json::from_slice(&bytes)
            .map_err(|e| SyncError::Fatal(format!("lsjson parse error: {e}")))?;
        let Some(entry) = entries.into_iter().next() else { return Ok(()) };

        let hashes = entry.hashes.clone().unwrap_or_default();
        let meta = RemoteMetadata::try_from(entry)
            .map_err(|e| SyncError::Fatal(e.to_string()))?;
        let matches = if hashes.is_empty() {
            meta.etag.as_deref().is_none_or(|remote_etag| remote_etag == expected)
        } else {
            crate::hashes::etag_matches_hashes(expected, &hashes)
        };
        if matches || self.remote_has_local_bytes(local, &hashes).await? {
            Ok(())
        } else {
            Err(SyncError::Conflict {
                local:  Some(expected.to_owned()),
                remote: meta.etag,
            })
        }
    }

    /// Parse rclone lsjson output into `Vec<RemoteMetadata>`.
    fn parse_lsjson(bytes: &[u8]) -> Result<Vec<RemoteMetadata>, SyncError> {
        let entries: Vec<RcloneLsJsonEntry> = serde_json::from_slice(bytes)
            .map_err(|e| SyncError::Fatal(format!("lsjson parse error: {e}")))?;
        entries.into_iter()
            .map(|e| RemoteMetadata::try_from(e)
                .map_err(|e| SyncError::Fatal(e.to_string())))
            .collect()
    }
}

#[async_trait]
impl Backend for RcloneBackend {
    async fn stat(&self, path: &str) -> Result<RemoteMetadata, SyncError> {
        let rp    = self.rpath(path);
        let bytes = self.run(&["lsjson", "--no-modtime=false", "--hash", &rp]).await?;
        let mut list = Self::parse_lsjson(&bytes)?;
        list.pop().ok_or_else(|| SyncError::NotFound(path.to_owned()))
    }

    async fn list(&self, path: &str) -> Result<Vec<RemoteMetadata>, SyncError> {
        let rp    = self.rpath(path);
        // --hash: without it every row stores the item ID as its etag,
        // which can never prove the remote unchanged at upload time.
        let bytes = self.run(&["lsjson", "--hash", &rp]).await?;
        Self::parse_lsjson(&bytes)
    }

    async fn list_recursive(&self, path: &str) -> Result<Vec<RemoteMetadata>, SyncError> {
        let rp    = self.rpath(path);
        // --hash requests content hashes (MD5/SHA-1) for reliable change detection.
        // Google Drive returns MD5 for free; other backends may compute on the fly.
        // Hundreds of thousands of files take many minutes, so there is no
        // time limit as long as rclone keeps listing. It prints a folder only
        // once it has all of it, and notices dead connections itself.
        const LONGEST_SILENCE: Duration = Duration::from_secs(30 * 60);
        let mut locked: Vec<String> = Vec::new();
        let bytes = loop {
            let mut args = vec!["lsjson", "--recursive", "--hash", &rp];
            let filters: Vec<String> = locked.iter().map(|f| format!("/{}/**", escape_glob(f))).collect();
            for f in &filters { args.extend(["--exclude", f]); }
            let (progress, _) = tokio::sync::mpsc::channel(1);
            let (code, stderr) = match self.run_watched_raw(&args, progress,
                LONGEST_SILENCE.max(self.stall_timeout)).await? {
                Ok(bytes) => break bytes,
                Err(e) => e,
            };
            let mut more = locked_folders(&stderr);
            more.retain(|f| !locked.contains(f));
            if more.is_empty() { return Err(classify_failure(code, parse_rclone_error(&stderr))); }
            warn!(remote = %rp, folders = ?more, "the cloud keeps these folders locked; listing everything else");
            locked.append(&mut more);
        };
        let mut found = Self::parse_lsjson(&bytes)?;
        if !locked.is_empty() {
            // The folders themselves are there, only not what is in them.
            found.extend(self.list(path).await?.into_iter().filter(|m| locked.contains(&m.name)));
        }
        Ok(found)
    }

    async fn download(&self, remote: &str, local: &Path) -> Result<(), SyncError> {
        // A transfer of any size: use the stall watchdog, not `run`'s deadline.
        let (progress, _) = tokio::sync::mpsc::channel(1);
        self.download_with_progress(remote, local, progress).await
    }

    async fn download_range(
        &self, remote: &str, offset: u64, len: u64,
    ) -> Result<Vec<u8>, SyncError> {
        let rp = self.rpath(remote);
        let offset_str = offset.to_string();
        let count_str = len.to_string();
        // A range read is a transfer, not a metadata call: run it under
        // the stall watchdog (fed by `--stats=1s`) rather than the fixed
        // wall-clock `timeout`, which killed slow-but-alive reads on a
        // throttled remote. Nobody consumes the byte count, so the
        // progress receiver is dropped up front.
        let (progress, _) = tokio::sync::mpsc::channel(1);
        let _slot = self.range_slots.acquire().await
            .map_err(|e| SyncError::Fatal(e.to_string()))?;
        self.run_with_progress(
            &[
                "cat", &rp, "--offset", &offset_str, "--count", &count_str,
                "--stats=1s",
                "--stats-one-line",
                "--stats-log-level=ERROR",
                "--timeout", "120s",
                "--contimeout", "60s",
            ],
            progress,
        ).await
    }

    /// Same as `download` but pipes byte-progress through the channel.
    /// Uses `--stats-log-level=ERROR` for the same reason as
    /// `upload_with_progress` — see that comment.
    async fn download_with_progress(
        &self,
        remote:   &str,
        local:    &Path,
        progress: tokio::sync::mpsc::Sender<u64>,
    ) -> Result<(), SyncError> {
        let local_dir = local.parent()
            .ok_or_else(|| SyncError::Fatal("download target has no parent dir".into()))?;
        tokio::fs::create_dir_all(local_dir).await
            .map_err(SyncError::Io)?;

        let rp = self.rpath(remote);
        self.run_with_progress(
            &[
                "copyto",
                &rp,
                local.to_str().ok_or_else(|| SyncError::Fatal("non-UTF8 path".into()))?,
                "--no-traverse",
                // Write front to back, so readers can use what has arrived.
                "--multi-thread-streams", "0",
                "--stats=1s",
                "--stats-one-line",
                "--stats-log-level=ERROR",
                // rclone's own idle/connection timeouts: backstop the stall
                // watchdog by letting rclone self-abort a dead socket.
                "--timeout", "120s",
                "--contimeout", "60s",
            ],
            progress,
        ).await?;
        Ok(())
    }

    async fn upload(
        &self,
        local:    &Path,
        remote:   &str,
        if_match: Option<&str>,
    ) -> Result<RemoteMetadata, SyncError> {
        let (progress, _) = tokio::sync::mpsc::channel(1);
        self.upload_with_progress(local, remote, if_match, progress).await
    }

    /// Same as `upload` but pipes byte-progress through the channel.
    /// Adds `--stats=1s --stats-one-line --stats-log-level=ERROR` so
    /// rclone emits one transfer-summary line per second AT ERROR level,
    /// where the master `--log-level=ERROR` (set in `extra_flags`) lets
    /// it through. Setting stats-log-level to NOTICE looks tempting, but
    /// the master log-level filter would then drop the stats lines on
    /// the floor — we observed exactly that on a live OneDrive upload:
    /// rclone was actively transferring (3.4 MB queued in the kernel
    /// send buffer) but our parser saw nothing because rclone never
    /// emitted the `Transferred:` line at all. The if_match phase and
    /// post-stat are unchanged.
    async fn upload_with_progress(
        &self,
        local:    &Path,
        remote:   &str,
        if_match: Option<&str>,
        progress: tokio::sync::mpsc::Sender<u64>,
    ) -> Result<RemoteMetadata, SyncError> {
        let local_str = local.to_str()
            .ok_or_else(|| SyncError::Fatal("non-UTF8 local path".into()))?;
        let rp = self.rpath(remote);

        if let Some(expected) = if_match {
            self.check_if_match(local, remote, expected).await?;
        }

        self.run_with_progress(
            &[
                "copyto",
                local_str,
                &rp,
                "--checksum",
                "--stats=1s",
                "--stats-one-line",
                "--stats-log-level=ERROR",
                // rclone's own idle/connection timeouts: backstop the stall
                // watchdog by letting rclone self-abort a dead socket.
                "--timeout", "120s",
                "--contimeout", "60s",
            ],
            progress,
        ).await?;

        self.stat_after_upload(remote).await
    }

    async fn mkdir(&self, path: &str) -> Result<(), SyncError> {
        let rp = self.rpath(path);
        self.run(&["mkdir", &rp]).await?;
        Ok(())
    }

    async fn delete(&self, path: &str) -> Result<(), SyncError> {
        let rp = self.rpath(path);
        self.run(&["deletefile", &rp]).await?;
        Ok(())
    }

    async fn rmdir(&self, path: &str) -> Result<(), SyncError> {
        let rp = self.rpath(path);
        // Never `purge`: the folder may hold files we don't know about, such
        // as ones another device just added or ones matching
        // `ignore_patterns`. The caller deletes known contents first.
        self.run(&["rmdir", &rp]).await?;
        Ok(())
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), SyncError> {
        let rf = self.rpath(from);
        let rt = self.rpath(to);
        self.run(&["moveto", &rf, &rt]).await?;
        Ok(())
    }

    async fn about(&self) -> Result<RemoteAbout, SyncError> {
        #[derive(serde::Deserialize)]
        struct AboutJson {
            total: Option<u64>,
            used:  Option<u64>,
            free:  Option<u64>,
        }

        let bytes = self.run(&["about", "--json", &self.remote_root]).await?;
        let a: AboutJson = serde_json::from_slice(&bytes)
            .map_err(|e| SyncError::Fatal(format!("about parse error: {e}")))?;

        Ok(RemoteAbout { total: a.total, used: a.used, free: a.free })
    }

    fn supports_delta(&self) -> bool {
        self.delta.is_some()
    }

    async fn changes_since(
        &self,
        token: &str,
    ) -> Result<(Vec<crate::types::RemoteChange>, String), SyncError> {
        match &self.delta {
            Some(provider) => provider.changes_since(token).await,
            None => Err(SyncError::Fatal("delta not supported for this backend".into())),
        }
    }

    async fn get_start_token(&self) -> Result<String, SyncError> {
        match &self.delta {
            Some(provider) => provider.start_token().await,
            None => Err(SyncError::Fatal("delta not supported for this backend".into())),
        }
    }
}

/// Turn a failed rclone run into a `SyncError`.
///
/// The distinction that matters is temporary versus permanent. Google
/// reports rate limits as HTTP 403, so those must be recognised before the
/// permission check; dropped connections and 5xx carry rclone's catch-all
/// exit code 1 and are only recognisable by their text.
fn classify_failure(code: i32, msg: String) -> SyncError {
    let lower = msg.to_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|p| lower.contains(p));

    if has(&["ratelimitexceeded", "rate limit", "too many requests",
             "toomanyrequests", "error 429", "sharingratelimit"]) {
        return SyncError::Transient(msg);
    }
    match code {
        3 | 4 => return SyncError::NotFound(msg),
        8     => return SyncError::QuotaExceeded,
        _     => {}
    }
    if has(&["storagequota", "storage full", "insufficient storage", "quota has been exceeded"]) {
        return SyncError::QuotaExceeded;
    }
    if code == 5 || code == 6 {
        return SyncError::Transient(msg);
    }
    if has(&["didn't match", "sourcemd5"]) {
        warn!("ETag conflict detected: {msg}");
        return SyncError::Conflict { local: None, remote: Some(msg) };
    }
    if has(&["timeout", "timed out", "deadline", "connection refused", "connection reset",
             "broken pipe", "unexpected eof", ": eof", "no such host", "dns", "tls handshake",
             "network is unreachable", "no route to host", "connection closed"]) {
        return SyncError::Network(msg);
    }
    if has(&["error 500", "error 502", "error 503", "error 504", "backenderror",
             "internal error", "internalerror", "service unavailable", "bad gateway",
             "temporarily", "source file is being updated", "corrupted on transfer"]) {
        return SyncError::Transient(msg);
    }
    if has(&["invalid_grant", "403", "permission denied"])
        || (has(&["token"]) && has(&["expired", "revoked"])) {
        return SyncError::PermissionDenied(msg);
    }
    if has(&["doesn't exist", "not found", "no such file or directory", "404"]) {
        return SyncError::NotFound(msg);
    }
    if has(&["quota"]) {
        return SyncError::QuotaExceeded;
    }
    SyncError::Fatal(msg)
}

// ── Locate rclone binary ──────────────────────────────────────────────────────

fn which_rclone() -> Result<std::path::PathBuf> {
    // Check STRATOSYNC_RCLONE env var first, then PATH
    if let Ok(path) = std::env::var("STRATOSYNC_RCLONE") {
        let p = std::path::PathBuf::from(&path);
        if p.is_file() {
            return Ok(p);
        }
        bail!("STRATOSYNC_RCLONE={path:?} does not point to a file");
    }

    // Walk PATH
    let path_var = std::env::var("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("rclone");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    bail!(
        "rclone not found. Install from https://rclone.org/install/ \
         or set STRATOSYNC_RCLONE=/path/to/rclone"
    )
}

// ── Tests for pure helpers ────────────────────────────────────────────────────

#[cfg(test)]
mod parse_progress_tests {
    use super::*;

    #[test]
    fn parses_basic_byte_progress() {
        let line = "Transferred:   	    1.234 MiB / 5.678 MiB, 22%, 100 KiB/s, ETA 1m";
        let n = parse_rclone_progress_line(line).unwrap();
        // 1.234 * 2^20 = 1_293_942.784, truncated to u64 → 1_293_942
        assert!((1_290_000..=1_295_000).contains(&n), "got {n}");
    }

    #[test]
    fn parses_with_log_prefix() {
        let line = "2026/05/07 12:34:56 INFO  : Transferred:   100 MiB / 200 MiB, 50%, 5 MiB/s, ETA 20s";
        assert_eq!(parse_rclone_progress_line(line).unwrap(), 100u64 << 20);
    }

    /// `--use-json-log` (which we always pass via `extra_flags`) wraps
    /// each rclone log line in a JSON envelope. Critically, the visible
    /// `msg` string does NOT contain the literal "Transferred:" prefix
    /// — rclone strips it. The structured byte count is in
    /// `stats.bytes`. Captured payload from a live `rclone copyto …
    /// onedrv:/test --stats=1s --stats-one-line --stats-log-level=ERROR
    /// --log-level ERROR --use-json-log` invocation. Regression target:
    /// beta.5 and beta.6 shipped with a parser that searched for
    /// "Transferred:" in the line, which never appears in this mode —
    /// in-flight uploads always read 0 bytes in production until this
    /// test was added.
    #[test]
    fn parses_json_log_envelope_uses_stats_bytes() {
        let line = r#"{"time":"2026-05-09T17:21:21.488896966-04:00","level":"error","msg":"          0 B / 10 B, 0%, 0 B/s, ETA -\n","stats":{"bytes":0,"totalBytes":10,"totalTransfers":1},"source":"accounting/stats.go:551"}"#;
        assert_eq!(parse_rclone_progress_line(line), Some(0),
            "JSON-log shape with stats.bytes=0 must parse as 0, not None");

        let line2 = r#"{"time":"2026-05-09T17:21:22.489361621-04:00","level":"error","msg":"         10 B / 10 B, 100%, 0 B/s, ETA -\n","stats":{"bytes":10,"totalBytes":10},"source":"accounting/stats.go:551"}"#;
        assert_eq!(parse_rclone_progress_line(line2), Some(10));

        // Bigger transfer: 7_340_032 == 7 MiB
        let line3 = r#"{"level":"error","msg":"  7 MiB / 100 MiB, ...","stats":{"bytes":7340032,"totalBytes":104857600},"source":"accounting/stats.go:551"}"#;
        assert_eq!(parse_rclone_progress_line(line3), Some(7_340_032));
    }

    /// JSON envelopes WITHOUT a `stats.bytes` field (regular error logs,
    /// info notes, etc.) must return None — never default-to-zero,
    /// which would clobber a real progress reading.
    #[test]
    fn skips_json_lines_without_stats_bytes() {
        let err = r#"{"level":"error","msg":"failed to upload","source":"backend.go:42"}"#;
        assert_eq!(parse_rclone_progress_line(err), None);
        let info = r#"{"level":"info","msg":"checked","source":"check.go:1"}"#;
        assert_eq!(parse_rclone_progress_line(info), None);
        // Malformed JSON falls through to None too.
        assert_eq!(parse_rclone_progress_line("{not json"), None);
    }

    #[test]
    fn parses_zero_bytes_initial_state() {
        // The very first --stats tick before any bytes have moved.
        let line = "Transferred:        0 / 0 Bytes, -, 0 B/s, ETA -";
        assert_eq!(parse_rclone_progress_line(line).unwrap(), 0);
    }

    #[test]
    fn parses_completed_transfer() {
        let line = "Transferred:   42 MiB / 42 MiB, 100%, 5 MiB/s, ETA 0s";
        assert_eq!(parse_rclone_progress_line(line).unwrap(), 42u64 << 20);
    }

    #[test]
    fn parses_gib_units() {
        let line = "Transferred:   2.5 GiB / 10 GiB, 25%, 50 MiB/s, ETA 2m30s";
        let n = parse_rclone_progress_line(line).unwrap();
        // 2.5 GiB ≈ 2_684_354_560
        assert!((2_684_000_000..=2_685_000_000).contains(&n), "got {n}");
    }

    #[test]
    fn ignores_file_count_lines() {
        // rclone also emits "Transferred:   5 / 10," for total file counts
        // when transferring multiple files. We only care about the byte
        // line — the count line has no byte units.
        let line = "Transferred:           5 / 10, 50%";
        assert_eq!(parse_rclone_progress_line(line), None);
    }

    #[test]
    fn ignores_unrelated_lines() {
        assert_eq!(parse_rclone_progress_line("Checks:                 1 / 1, 100%"), None);
        assert_eq!(parse_rclone_progress_line("Errors:                 0"), None);
        assert_eq!(parse_rclone_progress_line(""), None);
        assert_eq!(parse_rclone_progress_line("garbage"), None);
    }

    #[test]
    fn ignores_malformed_lines() {
        // Has "Transferred:" but no '/' separator
        assert_eq!(parse_rclone_progress_line("Transferred: nothing useful"), None);
        // No quantity at all
        assert_eq!(parse_rclone_progress_line("Transferred:    /  Bytes"), None);
    }
}

// ── Mock backend for testing ──────────────────────────────────────────────────

pub mod mock {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;
    use crate::types::RemoteChange;

    #[derive(Default, Clone)]
    pub struct MockBackend {
        inner: Arc<Mutex<MockInner>>,
    }

    #[derive(Default)]
    struct MockInner {
        files:           HashMap<String, (RemoteMetadata, Vec<u8>)>,
        fail_paths:      std::collections::HashSet<String>,
        /// Paths whose `download` and `download_range` should return
        /// `SyncError::NotFound` even if the file is seeded. Lets tests
        /// simulate "stat says the path exists, but the actual download
        /// blob is missing on the backend" — the exact divergence we
        /// see in real life when a OneDrive delta missed a rename.
        download_not_found_paths: std::collections::HashSet<String>,
        call_log:        Vec<String>,
        delta_enabled:   bool,
        pending_changes: Vec<RemoteChange>,
        change_token:    u64,
        /// If set, `changes_since` returns this error instead of draining.
        delta_error:     Option<SyncError>,
        enforce_if_match: bool,
        hold_uploads:    Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    impl MockBackend {
        pub fn seed_file(&self, path: &str, content: &[u8]) {
            self.seed_file_with_id(path, content, None);
        }

        /// Seed a file with an explicit backend item ID. Use this in
        /// tests that exercise rename-detection — same item_id, different
        /// path simulates the OneDrive delta rename event.
        pub fn seed_file_with_id(
            &self, path: &str, content: &[u8], item_id: Option<&str>,
        ) {
            let mut inner = self.inner.lock().unwrap();
            inner.files.insert(path.to_owned(), (
                RemoteMetadata {
                    path:      path.to_owned(),
                    name:      std::path::Path::new(path)
                                   .file_name().unwrap()
                                   .to_str().unwrap().to_owned(),
                    size:      content.len() as u64,
                    mtime:     SystemTime::now(),
                    is_dir:    false,
                    etag:      Some(format!("mock-{}", content.len())),
                    checksum:  None,
                    mime_type: None,
                    item_id:   item_id.map(str::to_owned),
                },
                content.to_vec(),
            ));
        }

        /// Listings name folders too, like rclone's.
        pub fn seed_dir(&self, path: &str) {
            self.seed_file(path, b"");
            self.inner.lock().unwrap().files.get_mut(path).unwrap().0.is_dir = true;
        }

        pub fn set_etag_and_size(&self, path: &str, etag: Option<String>, size: u64) {
            let mut inner = self.inner.lock().unwrap();
            let meta = &mut inner.files.get_mut(path).unwrap().0;
            (meta.etag, meta.size) = (etag, size);
        }

        /// Remove a file from the mock (simulates remote deletion).
        pub fn remove_file(&self, path: &str) {
            self.inner.lock().unwrap().files.remove(path);
        }

        /// Modify a file's content (simulates remote edit — changes etag).
        pub fn modify_file(&self, path: &str, new_content: &[u8]) {
            let mut inner = self.inner.lock().unwrap();
            if let Some((meta, data)) = inner.files.get_mut(path) {
                *data = new_content.to_vec();
                meta.size = new_content.len() as u64;
                meta.etag = Some(format!("mock-{}", new_content.len()));
                meta.mtime = SystemTime::now();
            }
        }

        pub fn fail_on(&self, path: &str) {
            self.inner.lock().unwrap().fail_paths.insert(path.to_owned());
        }

        /// Make `download` / `download_range` return `NotFound` for this
        /// path while leaving `stat` / `list` working normally. Models
        /// the post-rename state where our cached `remote_path` is
        /// out-of-date but the file still exists at a different path.
        pub fn fail_download_not_found(&self, path: &str) {
            self.inner.lock().unwrap()
                .download_not_found_paths.insert(path.to_owned());
        }

        pub fn call_log(&self) -> Vec<String> {
            self.inner.lock().unwrap().call_log.clone()
        }

        /// Refuse uploads whose `if_match` isn't the current etag. An etag
        /// is just the size here, so give versions different sizes.
        pub fn enforce_if_match(&self) { self.inner.lock().unwrap().enforce_if_match = true; }

        pub fn paths(&self) -> Vec<String> { self.inner.lock().unwrap().files.keys().cloned().collect() }

        /// Enable delta (change token) support on this mock.
        pub fn enable_delta(&self) {
            self.inner.lock().unwrap().delta_enabled = true;
        }

        /// Uploads signal the first and wait for the second before they read
        /// the local file.
        pub fn hold_uploads(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
            let pair = (Arc::default(), Arc::default());
            self.inner.lock().unwrap().hold_uploads = Some(Clone::clone(&pair));
            pair
        }

        pub fn clear_failures(&self) { self.inner.lock().unwrap().fail_paths.clear(); }

        /// Push a change that will be returned by the next `changes_since` call.
        pub fn push_change(&self, change: RemoteChange) {
            self.inner.lock().unwrap().pending_changes.push(change);
        }

        /// Make the next `changes_since` call return this error.
        pub fn set_delta_error(&self, err: SyncError) {
            self.inner.lock().unwrap().delta_error = Some(err);
        }
    }

    #[async_trait]
    impl Backend for MockBackend {
        async fn stat(&self, path: &str) -> Result<RemoteMetadata, SyncError> {
            let inner = self.inner.lock().unwrap();
            if inner.fail_paths.contains(path) {
                return Err(SyncError::Transient(format!("mock fail: {path}")));
            }
            inner.files.get(path)
                .map(|(m, _)| m.clone())
                .ok_or_else(|| SyncError::NotFound(path.to_owned()))
        }

        async fn list(&self, _path: &str) -> Result<Vec<RemoteMetadata>, SyncError> {
            let inner = self.inner.lock().unwrap();
            Ok(inner.files.values().map(|(m, _)| m.clone()).collect())
        }

        async fn list_recursive(&self, path: &str) -> Result<Vec<RemoteMetadata>, SyncError> {
            if self.inner.lock().unwrap().fail_paths.contains(path) {
                return Err(SyncError::Network(format!("injected failure: {path}")));
            }
            self.list(path).await
        }

        async fn download(&self, remote: &str, local: &Path) -> Result<(), SyncError> {
            let data = {
                let inner = self.inner.lock().unwrap();
                if inner.download_not_found_paths.contains(remote) {
                    return Err(SyncError::NotFound(remote.to_owned()));
                }
                inner.files.get(remote)
                    .map(|(_, d)| d.clone())
                    .ok_or_else(|| SyncError::NotFound(remote.to_owned()))?
            };
            tokio::fs::create_dir_all(local.parent().unwrap()).await?;
            tokio::fs::write(local, &data).await?;
            Ok(())
        }

        async fn download_range(
            &self, remote: &str, offset: u64, len: u64,
        ) -> Result<Vec<u8>, SyncError> {
            let inner = self.inner.lock().unwrap();
            if inner.download_not_found_paths.contains(remote) {
                return Err(SyncError::NotFound(remote.to_owned()));
            }
            let (_, data) = inner.files.get(remote)
                .ok_or_else(|| SyncError::NotFound(remote.to_owned()))?;
            let start = (offset as usize).min(data.len());
            let end = ((offset + len) as usize).min(data.len());
            Ok(data[start..end].to_vec())
        }

        async fn upload(
            &self,
            local:    &Path,
            remote:   &str,
            if_match: Option<&str>,
        ) -> Result<RemoteMetadata, SyncError> {
            {
                let inner = self.inner.lock().unwrap();
                if inner.enforce_if_match && inner.fail_paths.contains(remote) {
                    return Err(SyncError::Transient(format!("mock fail: {remote}")));
                }
                let there = inner.files.get(remote).map(|(m, _)| m.etag.clone());
                if let (true, Some(expected), Some(there)) = (inner.enforce_if_match, if_match, there) {
                    if there.as_deref() != Some(expected) {
                        return Err(SyncError::Conflict { local: Some(expected.into()), remote: there });
                    }
                }
            }
            let hold = self.inner.lock().unwrap().hold_uploads.clone();
            if let Some((started, go)) = hold {
                started.notify_one();
                go.notified().await;
            }
            let data = tokio::fs::read(local).await?;
            let meta = RemoteMetadata {
                path:      remote.to_owned(),
                name:      std::path::Path::new(remote)
                               .file_name().unwrap()
                               .to_str().unwrap().to_owned(),
                size:      data.len() as u64,
                mtime:     SystemTime::now(),
                is_dir:    false,
                etag:      Some(format!("mock-{}", data.len())),
                checksum:  None,
                mime_type: None,
                item_id:   None,
            };
            self.inner.lock().unwrap().files.insert(remote.to_owned(), (meta.clone(), data));
            Ok(meta)
        }

        async fn mkdir(&self, _path: &str) -> Result<(), SyncError> { Ok(()) }
        async fn rmdir(&self, _path: &str) -> Result<(), SyncError> { Ok(()) }
        async fn delete(&self, path: &str) -> Result<(), SyncError> {
            let mut inner = self.inner.lock().unwrap();
            if inner.fail_paths.contains(path) {
                return Err(SyncError::Transient(format!("mock fail: {path}")));
            }
            inner.files.remove(path);
            Ok(())
        }
        async fn rename(&self, from: &str, to: &str) -> Result<(), SyncError> {
            let mut inner = self.inner.lock().unwrap();
            if inner.fail_paths.contains(from) {
                return Err(SyncError::Transient(format!("mock fail: {from}")));
            }
            let entry = inner.files.remove(from)
                .ok_or_else(|| SyncError::NotFound(from.to_owned()))?;
            inner.files.insert(to.to_owned(), entry);
            Ok(())
        }
        async fn about(&self) -> Result<RemoteAbout, SyncError> {
            Ok(RemoteAbout { total: Some(100 << 30), used: Some(1 << 30), free: Some(99 << 30) })
        }
        fn supports_delta(&self) -> bool {
            self.inner.lock().unwrap().delta_enabled
        }

        async fn changes_since(
            &self, _token: &str,
        ) -> Result<(Vec<RemoteChange>, String), SyncError> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(err) = inner.delta_error.take() {
                return Err(err);
            }
            let changes: Vec<RemoteChange> = std::mem::take(&mut inner.pending_changes);
            inner.change_token += 1;
            Ok((changes, format!("mock-token-{}", inner.change_token)))
        }

        async fn get_start_token(&self) -> Result<String, SyncError> {
            Ok("mock-start-0".to_string())
        }
    }
}

#[cfg(test)]
mod classify_tests {
    use super::*;

    fn retryable(code: i32, msg: &str) -> bool { classify_failure(code, msg.into()).is_retryable() }

    #[test]
    fn temporary_failures_are_retryable() {
        for msg in [
            "googleapi: Error 403: User Rate Limit Exceeded, userRateLimitExceeded",
            "googleapi: Error 403: Rate Limit Exceeded, rateLimitExceeded",
            "googleapi: Error 429: Too Many Requests",
            "googleapi: Error 500: Internal Error, internalError",
            "googleapi: Error 503: Backend Error, backendError",
            "read tcp 10.0.0.1:443: read: connection reset by peer",
            "Put \"https://x\": write: broken pipe",
            "unexpected EOF",
            "dial tcp: lookup www.googleapis.com: no such host",
            "can't copy - source file is being updated (size changed)",
        ] {
            assert!(retryable(1, msg), "should retry: {msg}");
        }
        assert!(retryable(5, "anything") && retryable(6, "anything"));
    }

    #[test]
    fn permanent_failures_keep_their_type() {
        let c = |code, m: &str| classify_failure(code, m.into());
        assert!(matches!(c(1, "googleapi: Error 403: Insufficient Permission"), SyncError::PermissionDenied(_)));
        assert!(matches!(c(1, "oauth2: \"invalid_grant\""), SyncError::PermissionDenied(_)));
        assert!(matches!(c(3, "directory not found"), SyncError::NotFound(_)));
        assert!(matches!(c(4, "object not found"), SyncError::NotFound(_)));
        assert!(matches!(c(1, "rename a b: no such file or directory"), SyncError::NotFound(_)));
        assert!(matches!(c(1, "Error 403: The user's Drive storage quota has been exceeded., storageQuotaExceeded"), SyncError::QuotaExceeded));
        assert!(matches!(c(1, "something new"), SyncError::Fatal(_)));
    }
}
