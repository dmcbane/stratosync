//! Delta (change token) providers for cloud backends.
//!
//! Each cloud provider that supports incremental change feeds gets a struct
//! implementing `DeltaProvider`. The `RcloneBackend` delegates `changes_since()`
//! to the appropriate provider when available.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::types::{RemoteChange, RemoteMetadata, SyncError};
use super::rclone_config::{self, OAuthToken};

// ── DeltaProvider trait ──────────────────────────────────────────────────────

/// Provider-agnostic delta change feed.
#[async_trait]
pub(crate) trait DeltaProvider: Send + Sync {
    /// Get the initial start token (for fresh mounts with no prior token).
    async fn start_token(&self) -> Result<String, SyncError>;

    /// Fetch all changes since the given token.
    /// Returns (changes, next_token). Paginates internally.
    async fn changes_since(&self, token: &str) -> Result<(Vec<RemoteChange>, String), SyncError>;
}

// ── Google Drive delta provider ──────────────────────────────────────────────

const GDRIVE_API: &str = "https://www.googleapis.com/drive/v3";
const GOOGLE_FOLDER: &str = "application/vnd.google-apps.folder";
/// Fields to request from the Changes API. Minimized to reduce response size.
const GDRIVE_CHANGES_FIELDS: &str = "\
    nextPageToken,newStartPageToken,\
    changes(removed,fileId,\
    file(id,name,mimeType,size,modifiedTime,md5Checksum,trashed,parents))";

pub(crate) struct GoogleDriveDelta {
    client: reqwest::Client,
    api: String,
    /// The folder rclone treats as the top of the remote: an id, or "root".
    root_folder_id: String,
    /// Path below that folder, for remotes like `gdrive:Work/2026`.
    root_path: String,
    folders: Mutex<GoogleFolders>,
    /// rclone binary path + remote name for fallback token refresh.
    rclone_bin: PathBuf,
    remote_name: String,
    /// OAuth state, refreshed as needed.
    auth: Mutex<GoogleAuth>,
}

/// Folders seen so far. Google reports only a parent id with each change.
#[derive(Default)]
struct GoogleFolders {
    /// Real id of the folder our mount shows. Never the alias "root", which
    /// Google accepts in requests but does not use in replies.
    root_id: Option<String>,
    /// id → (name, parents)
    known: HashMap<String, (String, Vec<String>)>,
}

/// A client that can't wait forever for an answer.
fn http_client() -> reqwest::Client {
    reqwest::Client::builder().timeout(std::time::Duration::from_secs(120)).build()
        .expect("setting up HTTPS")
}

fn parse_time(s: Option<&str>, path: &str) -> SystemTime {
    match s.map(DateTime::parse_from_rfc3339) {
        Some(Ok(t)) => t.into(),
        Some(Err(e)) => { warn!(path, time = ?s, "unreadable modification time: {e}"); SystemTime::UNIX_EPOCH }
        None => SystemTime::UNIX_EPOCH,
    }
}

/// The name rclone gives an item, since not every name is a valid file name.
fn rclone_name(name: &str) -> String {
    match name { "." => return "．".into(), ".." => return "．．".into(), _ => {} }
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '/' => out.push('／'),
            '\u{7f}' => out.push('␡'),
            c if (c as u32) < 0x20 => out.push(char::from_u32(0x2400 + c as u32).unwrap_or(c)),
            // Looks like a replaced character already: rclone marks it.
            '／' | '␡' | '‛' | '\u{2400}'..='\u{241f}' => { out.push('‛'); out.push(c); }
            c => out.push(c),
        }
    }
    out
}

struct GoogleAuth {
    access_token: String,
    expiry: DateTime<Utc>,
}

impl GoogleDriveDelta {
    pub(crate) fn new(
        oauth_token: OAuthToken,
        root_folder_id: String,
        root_path: String,
        rclone_bin: PathBuf,
        remote_name: String,
    ) -> Self {
        Self {
            client: http_client(),
            api: GDRIVE_API.into(),
            root_folder_id,
            root_path,
            folders: Mutex::default(),
            rclone_bin,
            remote_name,
            auth: Mutex::new(GoogleAuth {
                access_token: oauth_token.access_token,
                expiry: oauth_token.expiry,
            }),
        }
    }

    /// Ensure we have a valid access token, refreshing if needed.
    ///
    /// Get a valid access token, refreshing via rclone if expired.
    async fn ensure_valid_token(&self) -> Result<String, SyncError> {
        let mut auth = self.auth.lock().await;
        let now = Utc::now();

        if auth.expiry <= now + chrono::Duration::seconds(60) {
            debug!("refreshing Google OAuth token via rclone");
            let oauth = rclone_config::get_fresh_oauth_token(
                &self.rclone_bin, &self.remote_name,
            ).await.map_err(|e| SyncError::Transient(format!("token refresh: {e}")))?;

            auth.access_token = oauth.access_token;
            auth.expiry = oauth.expiry;
            debug!("Google OAuth token refreshed");
        }

        Ok(auth.access_token.clone())
    }

    /// Force-refresh the token (used after receiving a 401 from the API).
    async fn force_refresh_token(&self) -> Result<String, SyncError> {
        let mut auth = self.auth.lock().await;
        debug!("force-refreshing Google OAuth token via rclone");
        let oauth = rclone_config::get_fresh_oauth_token(
            &self.rclone_bin, &self.remote_name,
        ).await.map_err(|e| SyncError::Transient(format!("token refresh: {e}")))?;

        auth.access_token = oauth.access_token;
        auth.expiry = oauth.expiry;
        Ok(auth.access_token.clone())
    }

    /// Map an HTTP response status to a SyncError, if it's an error.
    ///
    /// Google Drive returns rate limits as HTTP 403 with "rateLimitExceeded"
    /// or "RATE_LIMIT_EXCEEDED" in the body, not always as 429.
    fn map_http_error(status: reqwest::StatusCode, body: &str) -> SyncError {
        // Check for rate limiting first — GDrive uses 403 for quota errors
        if body.contains("rateLimitExceeded") || body.contains("RATE_LIMIT_EXCEEDED")
            || body.contains("userRateLimitExceeded")
        {
            return SyncError::Transient(format!("rate limited: {body}"));
        }

        match status.as_u16() {
            410 => SyncError::TokenExpired,
            401 | 403 => SyncError::PermissionDenied(format!("HTTP {status}: {body}")),
            429 => SyncError::Transient(format!("rate limited: {body}")),
            500..=599 => SyncError::Transient(format!("server error HTTP {status}: {body}")),
            _ => SyncError::Fatal(format!("HTTP {status}: {body}")),
        }
    }

    /// Call the API. `None` means "not found".
    async fn get<T: serde::de::DeserializeOwned>(
        &self, what: &str, query: &[(&str, &str)],
    ) -> Result<Option<T>, SyncError> {
        let mut token = self.ensure_valid_token().await?;
        let mut retried = false;
        loop {
            let resp = self.client.get(format!("{}/{what}", self.api))
                .bearer_auth(&token).query(query).send().await
                .map_err(|e| SyncError::Network(format!("Google Drive {what}: {e}")))?;
            let status = resp.status();
            // The token may have expired between our check and the call.
            if status == reqwest::StatusCode::UNAUTHORIZED && !retried {
                warn!("Google API returned 401; refreshing the login and retrying");
                token = self.force_refresh_token().await?;
                retried = true;
                continue;
            }
            if status == reqwest::StatusCode::NOT_FOUND { return Ok(None); }
            let body = resp.text().await
                .map_err(|e| SyncError::Network(format!("Google Drive {what}: {e}")))?;
            if !status.is_success() { return Err(Self::map_http_error(status, &body)); }
            return serde_json::from_str(&body).map(Some)
                .map_err(|e| SyncError::Fatal(format!("Google Drive {what}: unexpected answer: {e}")));
        }
    }

    /// The real id of the folder our mount shows.
    async fn root_id(&self, folders: &mut GoogleFolders) -> Result<String, SyncError> {
        if let Some(id) = &folders.root_id { return Ok(id.clone()); }
        let missing = |what: &str| SyncError::Fatal(format!("Google Drive: folder {what:?} not found"));
        let top: GDriveId = self.get(&format!("files/{}", self.root_folder_id), &[("fields", "id")]).await?
            .ok_or_else(|| missing(&self.root_folder_id))?;
        let mut id = top.id;
        for name in self.root_path.split('/').filter(|n| !n.is_empty()) {
            let quoted = name.replace('\\', "\\\\").replace('\'', "\\'");
            let q = format!("'{id}' in parents and name = '{quoted}' and mimeType = '{GOOGLE_FOLDER}' and trashed = false");
            let found: GDriveIdList = self.get("files", &[("q", &q), ("fields", "files(id)")]).await?
                .ok_or_else(|| missing(name))?;
            id = found.files.into_iter().next().ok_or_else(|| missing(name))?.id;
        }
        folders.root_id = Some(id.clone());
        Ok(id)
    }

    /// Path of an item below our root, or `None` if it isn't below it. Not
    /// being able to find out is an error: skipping the change would lose it.
    async fn path_of(
        &self, folders: &mut GoogleFolders, root: &str, name: &str, parents: &[String],
    ) -> Result<Option<String>, SyncError> {
        let mut parts = vec![rclone_name(name)];
        let mut next = parents.first().cloned(); // never more than one
        for _ in 0..200 {
            let Some(id) = next else { return Ok(None) };
            if id == root {
                parts.reverse();
                return Ok(Some(parts.join("/")));
            }
            if !folders.known.contains_key(&id) {
                let Some(f) = self.get::<GDriveFileMetadata>(
                    &format!("files/{id}"), &[("fields", "id,name,parents")]).await?
                else { return Ok(None) }; // not ours to see
                folders.known.insert(id.clone(), (f.name, f.parents.unwrap_or_default()));
            }
            let (name, parents) = &folders.known[&id];
            parts.push(rclone_name(name));
            next = parents.first().cloned();
        }
        Err(SyncError::Fatal(format!("Google Drive: folders of {name:?} are nested too deeply")))
    }
}

#[async_trait]
impl DeltaProvider for GoogleDriveDelta {
    async fn start_token(&self) -> Result<String, SyncError> {
        let r: Option<GDriveStartTokenResponse> = self.get("changes/startPageToken", &[]).await?;
        r.map(|r| r.start_page_token)
            .ok_or_else(|| SyncError::Fatal("Google Drive has no change feed for this account".into()))
    }

    async fn changes_since(&self, page_token: &str) -> Result<(Vec<RemoteChange>, String), SyncError> {
        let mut raw: Vec<GDriveChange> = Vec::new();
        let mut page_token = page_token.to_string();
        let next_token = loop {
            let page: GDriveChangesResponse = self.get("changes", &[
                ("pageToken", page_token.as_str()),
                ("pageSize", "1000"),
                ("fields", GDRIVE_CHANGES_FIELDS),
                ("includeRemoved", "true"),
                ("restrictToMyDrive", "true"),
            ]).await?.ok_or_else(|| SyncError::Fatal("Google Drive changes: not found".into()))?;
            raw.extend(page.changes);
            match (page.new_start_page_token, page.next_page_token) {
                (Some(done), _)    => break done,
                (None, Some(next)) => page_token = next,
                (None, None) => return Err(SyncError::Fatal(
                    "changes response has neither nextPageToken nor newStartPageToken".into())),
            }
        };
        if raw.is_empty() { return Ok((Vec::new(), next_token)); }

        let mut folders = self.folders.lock().await;
        let folders = &mut *folders;
        let root = self.root_id(folders).await?;
        // All of them first: a file can be reported before its folder.
        for f in raw.iter().filter_map(|c| c.file.as_ref()).filter(|f| f.is_folder()) {
            folders.known.insert(f.id.clone(), (f.name.clone(), f.parents.clone().unwrap_or_default()));
        }

        let mut changes = Vec::with_capacity(raw.len());
        for change in raw {
            let Some(id) = change.file_id else { continue }; // about a shared drive, not a file
            if id == root { continue; }
            let deleted = |path: Option<String>| RemoteChange::Deleted {
                path: path.unwrap_or_default(), item_id: Some(id.clone()) };
            let Some(file) = change.file.filter(|_| !change.removed) else {
                // Carries only the id, which is enough to find the row.
                changes.push(deleted(None));
                continue;
            };
            let path = self.path_of(folders, &root, &file.name, file.parents.as_deref().unwrap_or(&[])).await?;
            // Outside our root: perhaps it was moved there.
            let Some(path) = path.clone().filter(|_| !file.trashed) else {
                changes.push(deleted(path));
                continue;
            };
            if file.mime_type.as_deref().is_some_and(|m| m.starts_with("application/vnd.google-apps.")) && !file.is_folder() {
                let dir = path.rsplit_once('/').map_or("/", |(d, _)| d).to_owned();
                changes.push(RemoteChange::Relist { dir, item_id: id });
                continue;
            }
            changes.push(RemoteChange::Added { meta: RemoteMetadata {
                name:      rclone_name(&file.name),
                size:      file.size.unwrap_or(0).max(0) as u64,
                mtime:     parse_time(file.modified_time.as_deref(), &path),
                is_dir:    file.is_folder(),
                etag:      file.md5_checksum,
                checksum:  None,
                mime_type: file.mime_type,
                item_id:   Some(id),
                path,
            }});
        }
        debug!(change_count = changes.len(), "Google Drive delta fetch complete");
        Ok((changes, next_token))
    }
}

// ── Google Drive API response types ──────────────────────────────────────────

#[derive(Deserialize)]
struct GDriveStartTokenResponse {
    #[serde(rename = "startPageToken")]
    start_page_token: String,
}

#[derive(Deserialize)]
struct GDriveChangesResponse {
    #[serde(default)]
    changes: Vec<GDriveChange>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(rename = "newStartPageToken")]
    new_start_page_token: Option<String>,
}

#[derive(Deserialize)]
struct GDriveChange {
    #[serde(default)]
    removed: bool,
    #[serde(rename = "fileId")]
    file_id: Option<String>,
    file: Option<GDriveFileMetadata>,
}

#[derive(Deserialize)]
struct GDriveId { id: String }

#[derive(Deserialize)]
struct GDriveIdList { files: Vec<GDriveId> }

impl GDriveFileMetadata {
    fn is_folder(&self) -> bool { self.mime_type.as_deref() == Some(GOOGLE_FOLDER) }
}

#[derive(Deserialize)]
struct GDriveFileMetadata {
    id: String,
    name: String,
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string_i64")]
    size: Option<i64>,
    #[serde(rename = "modifiedTime")]
    modified_time: Option<String>,
    #[serde(rename = "md5Checksum")]
    md5_checksum: Option<String>,
    #[serde(default)]
    trashed: bool,
    parents: Option<Vec<String>>,
}

// ── OneDrive delta provider ──────────────────────────────────────────────────

/// The OneDrive delta API uses a "deltaLink" URL pattern.
/// Initial request: GET /me/drive/root/delta
/// Subsequent requests: GET {deltaLink}
/// The response includes items with their full paths (via parentReference.path),
/// so no ID-based parent resolution is needed (unlike Google Drive).
pub(crate) struct OneDriveDelta {
    client: reqwest::Client,
    /// The drive path prefix corresponding to the rclone remote root.
    /// e.g., "" for the root, or "/Documents" for a sub-path.
    root_path: String,
    /// The Graph API base URL for this drive.
    /// Personal: "https://graph.microsoft.com/v1.0/me/drive"
    /// Business: may use a different drive_id
    drive_url: String,
    /// rclone binary path + remote name for fallback token refresh.
    rclone_bin: PathBuf,
    remote_name: String,
    /// OAuth state, refreshed as needed.
    auth: Mutex<OneDriveAuth>,
}

struct OneDriveAuth {
    access_token: String,
    expiry: DateTime<Utc>,
}

impl OneDriveDelta {
    pub(crate) fn new(
        oauth_token: OAuthToken,
        root_path: String,
        drive_url: String,
        rclone_bin: PathBuf,
        remote_name: String,
    ) -> Self {
        Self {
            client: http_client(),
            root_path,
            drive_url,
            rclone_bin,
            remote_name,
            auth: Mutex::new(OneDriveAuth {
                access_token: oauth_token.access_token,
                expiry: oauth_token.expiry,
            }),
        }
    }

    /// Ensure we have a valid access token, refreshing if needed.
    ///
    /// Re-reads the token from `rclone config show`, which always returns a
    /// valid token because rclone handles its own OAuth refresh internally.
    async fn ensure_valid_token(&self) -> Result<String, SyncError> {
        let mut auth = self.auth.lock().await;
        let now = Utc::now();

        if auth.expiry <= now + chrono::Duration::seconds(60) {
            debug!("refreshing OneDrive OAuth token via rclone");
            let oauth = rclone_config::get_fresh_oauth_token(
                &self.rclone_bin, &self.remote_name,
            ).await.map_err(|e| SyncError::Transient(format!("token refresh: {e}")))?;

            auth.access_token = oauth.access_token;
            auth.expiry = oauth.expiry;
            debug!("OneDrive OAuth token refreshed");
        }

        Ok(auth.access_token.clone())
    }

    /// Force-refresh the token (used after receiving a 401 from the API).
    async fn force_refresh_token(&self) -> Result<String, SyncError> {
        let mut auth = self.auth.lock().await;
        debug!("force-refreshing OneDrive OAuth token via rclone");
        let oauth = rclone_config::get_fresh_oauth_token(
            &self.rclone_bin, &self.remote_name,
        ).await.map_err(|e| SyncError::Transient(format!("token refresh: {e}")))?;

        auth.access_token = oauth.access_token;
        auth.expiry = oauth.expiry;
        Ok(auth.access_token.clone())
    }

    /// Map an HTTP response status to a SyncError.
    fn map_http_error(status: reqwest::StatusCode, body: &str) -> SyncError {
        match status.as_u16() {
            // OneDrive returns 410 Gone when a delta token is expired or invalid.
            410 => SyncError::TokenExpired,
            // OneDrive may also return a 404 with a resyncRequired error code
            // when the delta token is invalid — treat as token expired.
            404 if body.contains("resyncRequired") => SyncError::TokenExpired,
            401 | 403 => SyncError::PermissionDenied(format!("HTTP {status}: {body}")),
            429 => SyncError::Transient(format!("rate limited: {body}")),
            500..=599 => SyncError::Transient(format!("server error HTTP {status}: {body}")),
            _ => SyncError::Fatal(format!("HTTP {status}: {body}")),
        }
    }

    // (helper `strip_onedrive_root_prefix` defined below the impl block)

    /// Convert a OneDrive item's parentReference.path to a relative path
    /// within our mount root.
    ///
    /// Microsoft Graph returns the parent path in two equivalent forms
    /// depending on how the drive is being addressed:
    ///   - `/drive/root:/Documents/Sub`               — default drive
    ///   - `/drives/{drive_id}/root:/Documents/Sub`   — specific drive
    ///     (SharePoint, business OneDrive with a `drive_id`)
    ///
    /// Both must collapse to the same relative path. Pre-fix we only
    /// handled the first form; items from the second slipped through
    /// and got stored with the raw `drives/{id}/root:/…` path. Since
    /// the rclone poller reported the *same* item with its clean
    /// relative path, the DB ended up with two rows per entry and
    /// directories duplicated in the listing. Returns `None` if outside
    /// our `root_path`.
    ///
    /// **Unknown shapes are skipped, not passed through.** If Graph hands
    /// us a `parentReference.path` that matches neither documented form
    /// (`/drives/{id}/items/{id}` item-ID references, recyclebin paths,
    /// shared-with-me items, missing path, future API additions), the
    /// raw string is *not* a safe parent path — using it would let the
    /// item land somewhere wrong (mount root or a malformed
    /// `drives/{id}/root:/…` row, see the duplicate-folder regression
    /// test). The unknown case logs a diagnostic warn and returns
    /// `None`. Live items get re-discovered on the next rclone poll
    /// cycle; deletes are caught either by the id-aware dispatcher
    /// (milestone 3) on the next event, or by the verifying-stat
    /// self-heal on the next hydration. Soak target: this warn should
    /// be very rare; rising rates mean a real shape we should add
    /// support for.
    fn resolve_item_path(&self, item: &OneDriveItem) -> Option<String> {
        // Items without a name (rare, but they exist on the delta channel)
        // can't be turned into a path; skip them upstream.
        let name = item.name.as_ref()?;

        // Build the full path from parentReference.path + name
        let parent_path = {
            // No parentReference means the root item itself.
            let pr = item.parent_reference.as_ref()?;
            let raw = pr.path.as_deref().unwrap_or("");
            match strip_onedrive_root_prefix(raw) {
                Some(rest) => rest,
                None => {
                    warn!(
                        raw_path  = %raw,
                        id        = %item.id,
                        name      = %name,
                        deleted   = item.deleted.is_some(),
                        is_folder = item.folder.is_some(),
                        is_file   = item.file.is_some(),
                        "OneDrive parentReference.path has unrecognized \
                         shape; skipping item — rclone poller will \
                         pick it up on its next cycle if it's real",
                    );
                    return None;
                }
            }
        };

        let full_path = if parent_path.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", parent_path.trim_start_matches('/'), name)
        };

        // Check if this path is under our root_path
        if self.root_path.is_empty() || self.root_path == "/" {
            Some(full_path)
        } else {
            let root = self.root_path.trim_start_matches('/');
            if let Some(rest) = full_path.strip_prefix(root) {
                let rest = rest.trim_start_matches('/');
                if rest.is_empty() {
                    None // the root folder itself
                } else {
                    Some(rest.to_string())
                }
            } else {
                None // outside our root
            }
        }
    }
}

/// Strip whichever form Microsoft Graph used for the drive-root prefix.
/// Returns `None` if the path doesn't start with a recognized form, so the
/// caller can decide whether to log + pass-through or treat it as a hard
/// error. Recognized forms (with optional trailing `:` before the path):
///   - `/drive/root[:/...]`              — default drive
///   - `/drives/{drive_id}/root[:/...]`  — specific drive
fn strip_onedrive_root_prefix(raw: &str) -> Option<String> {
    if let Some(rest) = raw.strip_prefix("/drive/root:") {
        return Some(rest.to_string());
    }
    if raw == "/drive/root" {
        return Some(String::new());
    }
    // `/drives/{drive_id}/root[:/...]` — drive_id may contain alphanumerics,
    // hyphens, exclamation marks (SharePoint), commas, etc.; we don't parse
    // it, just split on the next `/` after `/drives/`.
    if let Some(after_drives) = raw.strip_prefix("/drives/") {
        if let Some(slash_idx) = after_drives.find('/') {
            let after_id = &after_drives[slash_idx..];
            if let Some(rest) = after_id.strip_prefix("/root:") {
                return Some(rest.to_string());
            }
            if after_id == "/root" {
                return Some(String::new());
            }
        }
    }
    None
}

#[async_trait]
impl DeltaProvider for OneDriveDelta {
    async fn start_token(&self) -> Result<String, SyncError> {
        let mut access_token = self.ensure_valid_token().await?;

        let delta_url = if self.root_path.is_empty() || self.root_path == "/" {
            format!("{}/root/delta", self.drive_url)
        } else {
            let path = self.root_path.trim_start_matches('/');
            format!("{}/root:/{path}:/delta", self.drive_url)
        };

        for attempt in 0..2 {
            let resp = self.client
                .get(&delta_url)
                .bearer_auth(&access_token)
                .query(&[("token", "latest")])
                .send()
                .await
                .map_err(|e| SyncError::Network(format!("OneDrive get start token: {e}")))?;

            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                warn!("OneDrive API returned 401 on start_token; force-refreshing");
                access_token = self.force_refresh_token().await?;
                continue;
            }

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(Self::map_http_error(status, &body));
            }

            let body = resp.text().await
                .map_err(|e| SyncError::Network(format!("OneDrive delta read body: {e}")))?;
            let page: OneDriveDeltaResponse = serde_json::from_str(&body)
                .map_err(|e| {
                    SyncError::Fatal(format!(
                        "parse OneDrive delta response: {e}; body[..512]={:?}",
                        body.chars().take(512).collect::<String>(),
                    ))
                })?;

            return page.delta_link.ok_or_else(|| {
                SyncError::Fatal("OneDrive delta response missing @odata.deltaLink".into())
            });
        }

        Err(SyncError::Fatal("start_token failed after retry".into()))
    }

    async fn changes_since(
        &self,
        delta_link: &str,
    ) -> Result<(Vec<RemoteChange>, String), SyncError> {
        let mut access_token = self.ensure_valid_token().await?;
        let mut changes = Vec::new();
        let mut current_url = delta_link.to_string();
        let mut retried_auth = false;

        // Paginate through all delta pages
        let next_delta_link = loop {
            let resp = self.client
                .get(&current_url)
                .bearer_auth(&access_token)
                .send()
                .await
                .map_err(|e| SyncError::Network(format!("OneDrive delta request: {e}")))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();

                if status == reqwest::StatusCode::UNAUTHORIZED && !retried_auth {
                    warn!("OneDrive API returned 401; force-refreshing token and retrying");
                    access_token = self.force_refresh_token().await?;
                    retried_auth = true;
                    continue;
                }

                return Err(Self::map_http_error(status, &body));
            }

            let body = resp.text().await
                .map_err(|e| SyncError::Network(format!("OneDrive delta read body: {e}")))?;
            let page: OneDriveDeltaResponse = serde_json::from_str(&body)
                .map_err(|e| {
                    SyncError::Fatal(format!(
                        "parse OneDrive delta: {e}; body[..512]={:?}",
                        body.chars().take(512).collect::<String>(),
                    ))
                })?;

            // Process items in this page
            for item in page.value {
                // Deleted items
                if item.deleted.is_some() {
                    let path = self.resolve_item_path(&item).unwrap_or_default();
                    changes.push(RemoteChange::Deleted { path, item_id: Some(item.id.clone()) });
                    continue;
                }

                // The root folder itself.
                let parent = item.parent_reference.as_ref().map(|p| p.path.as_deref().unwrap_or(""));
                if item.root.is_some() || parent.is_none()
                    || (parent == Some("") && item.folder.is_some() && item.name.as_deref() == Some("root"))
                {
                    continue;
                }
                let (Some(name), true) = (item.name.clone(), parent.and_then(strip_onedrive_root_prefix).is_some()) else {
                    changes.push(RemoteChange::Unresolved { what: format!("OneDrive item {} in {parent:?}", item.id) });
                    continue;
                };
                let Some(path) = self.resolve_item_path(&item) else {
                    // Outside our root: perhaps it was moved there.
                    changes.push(RemoteChange::Deleted { path: String::new(), item_id: Some(item.id) });
                    continue;
                };

                let is_dir = item.folder.is_some();

                let mtime = parse_time(item.last_modified_date_time.as_deref(), &path);

                let etag = item.file.as_ref()
                    .and_then(|f| f.hashes.as_ref())
                    .and_then(onedrive_content_etag);

                let meta = RemoteMetadata {
                    path,
                    name,
                    size: item.size.unwrap_or(0) as u64,
                    mtime,
                    is_dir,
                    etag,
                    checksum: None,
                    mime_type: item.file.as_ref()
                        .and_then(|f| f.mime_type.clone()),
                    item_id: Some(item.id.clone()),
                };

                changes.push(RemoteChange::Added { meta });
            }

            // Check for next page or final delta link
            if let Some(dl) = page.delta_link {
                break dl;
            } else if let Some(next) = page.next_link {
                current_url = next;
            } else {
                return Err(SyncError::Fatal(
                    "OneDrive delta response has neither @odata.deltaLink nor @odata.nextLink".into(),
                ));
            }
        };

        debug!(
            change_count = changes.len(),
            "OneDrive delta fetch complete"
        );

        Ok((changes, next_delta_link))
    }
}

// ── OneDrive API response types ──────────────────────────────────────────────

#[derive(Deserialize)]
struct OneDriveDeltaResponse {
    #[serde(default)]
    value: Vec<OneDriveItem>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    delta_link: Option<String>,
}

#[derive(Deserialize)]
struct OneDriveItem {
    /// Microsoft Graph item ID — stable across renames and moves. We
    /// rely on this for rename detection in `RemoteChange` consumers
    /// (see v0.13 milestone 1). Required by the Graph API; treating
    /// it as required is safe.
    id: String,

    /// Optional because Microsoft Graph occasionally omits this field on
    /// delta-channel items — observed live on a real account, where a
    /// page of ~25 items contained one stub with `id`, `createdDateTime`
    /// and `parentReference` but no `name`. Treating it as required failed
    /// the *entire* page (one nameless item kills 1000 good ones), so the
    /// whole sync stalled. We now skip nameless items in the per-item
    /// loop instead — they couldn't be meaningfully processed anyway,
    /// since path resolution needs the name.
    name: Option<String>,
    #[serde(default)]
    size: Option<i64>,
    #[serde(rename = "lastModifiedDateTime")]
    last_modified_date_time: Option<String>,
    #[serde(rename = "parentReference")]
    parent_reference: Option<OneDriveParentRef>,
    /// Present on the drive's top folder.
    root: Option<serde_json::Value>,
    /// Present if this item is a folder.
    folder: Option<serde_json::Value>,
    /// Present if this item is a file.
    file: Option<OneDriveFileInfo>,
    /// Present if this item was deleted.
    deleted: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct OneDriveParentRef {
    /// The full path of the parent, e.g. "/drive/root:/Documents"
    path: Option<String>,
}

#[derive(Deserialize)]
struct OneDriveFileInfo {
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
    hashes: Option<OneDriveHashes>,
}

#[derive(Deserialize)]
struct OneDriveHashes {
    #[serde(rename = "sha1Hash")]
    sha1_hash: Option<String>,
    #[serde(rename = "quickXorHash")]
    quick_xor_hash: Option<String>,
}

/// Content ETag for a OneDrive item, in the spelling rclone reports for
/// the same file. rclone only exposes `quickxor` on OneDrive (as lowercase
/// hex), while Graph sends `quickXorHash` as base64 and `sha1Hash` as
/// uppercase hex — storing Graph's form verbatim meant no later
/// comparison against rclone's view could ever match.
fn onedrive_content_etag(h: &OneDriveHashes) -> Option<String> {
    h.quick_xor_hash.as_deref()
        .or(h.sha1_hash.as_deref())
        .and_then(crate::hashes::hash_to_hex)
}

// ── Detect provider type from rclone remote name ─────────────────────────────

/// Which delta provider to use, based on the rclone remote type.
pub(crate) enum ProviderType {
    GoogleDrive,
    OneDrive,
}

/// Detect the provider type from the rclone remote's `type` field.
pub(crate) fn detect_provider(rclone_type: &str) -> Option<ProviderType> {
    match rclone_type {
        "drive" => Some(ProviderType::GoogleDrive),
        "onedrive" => Some(ProviderType::OneDrive),
        _ => None,
    }
}

/// Google Drive returns `size` as a string (e.g., `"1048576"`), not a number.
fn deserialize_optional_string_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrInt {
        Str(String),
        Int(i64),
    }

    let opt: Option<StringOrInt> = Option::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(StringOrInt::Int(n)) => Ok(Some(n)),
        Some(StringOrInt::Str(s)) => s.parse::<i64>()
            .map(Some)
            .map_err(|_| de::Error::custom(format!("invalid size string: {s}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── detect_provider tests ────────────────────────────────────────────

    #[test]
    fn test_detect_gdrive() {
        assert!(matches!(detect_provider("drive"), Some(ProviderType::GoogleDrive)));
    }

    #[test]
    fn test_detect_onedrive() {
        assert!(matches!(detect_provider("onedrive"), Some(ProviderType::OneDrive)));
    }

    #[test]
    fn test_detect_unknown() {
        assert!(detect_provider("s3").is_none());
        assert!(detect_provider("sftp").is_none());
    }

    // ── Google Drive JSON parsing tests ──────────────────────────────────

    #[test]
    fn test_parse_changes_response() {
        let json = r#"{
            "changes": [
                {
                    "removed": false,
                    "fileId": "abc123",
                    "file": {
                        "id": "abc123",
                        "name": "report.pdf",
                        "mimeType": "application/pdf",
                        "size": "1048576",
                        "modifiedTime": "2026-04-10T12:00:00Z",
                        "md5Checksum": "d41d8cd98f00b204e9800998ecf8427e",
                        "trashed": false,
                        "parents": ["root"]
                    }
                }
            ],
            "newStartPageToken": "token-999"
        }"#;
        let resp: GDriveChangesResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.changes.len(), 1);
        assert_eq!(resp.new_start_page_token.unwrap(), "token-999");
        assert!(!resp.changes[0].removed);
        let file = resp.changes[0].file.as_ref().unwrap();
        assert_eq!(file.name, "report.pdf");
        assert_eq!(file.size.unwrap(), 1048576);
    }

    #[test]
    fn test_parse_removed_change() {
        let json = r#"{
            "changes": [{"removed": true, "fileId": "del456"}],
            "newStartPageToken": "token-100"
        }"#;
        let resp: GDriveChangesResponse = serde_json::from_str(json).unwrap();
        assert!(resp.changes[0].removed);
        assert!(resp.changes[0].file.is_none());
    }

    #[test]
    fn test_parse_trashed_file() {
        let json = r#"{
            "changes": [{
                "removed": false,
                "fileId": "trash789",
                "file": {
                    "id": "trash789",
                    "name": "old.txt",
                    "trashed": true,
                    "parents": ["root"]
                }
            }],
            "newStartPageToken": "token-101"
        }"#;
        let resp: GDriveChangesResponse = serde_json::from_str(json).unwrap();
        assert!(resp.changes[0].file.as_ref().unwrap().trashed);
    }

    #[test]
    fn test_parse_paginated_response() {
        let json = r#"{
            "changes": [],
            "nextPageToken": "page2-token"
        }"#;
        let resp: GDriveChangesResponse = serde_json::from_str(json).unwrap();
        assert!(resp.new_start_page_token.is_none());
        assert_eq!(resp.next_page_token.unwrap(), "page2-token");
    }

    #[test]
    fn test_parse_folder_mime_type() {
        let json = r#"{
            "id": "folder1",
            "name": "Documents",
            "mimeType": "application/vnd.google-apps.folder",
            "trashed": false,
            "parents": ["root"]
        }"#;
        let file: GDriveFileMetadata = serde_json::from_str(json).unwrap();
        assert_eq!(file.mime_type.as_deref(), Some("application/vnd.google-apps.folder"));
        assert!(file.size.is_none());
    }

    #[test]
    fn test_parse_start_token_response() {
        let json = r#"{"startPageToken": "12345"}"#;
        let resp: GDriveStartTokenResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.start_page_token, "12345");
    }


    // ── Path resolution tests ────────────────────────────────────────────

    fn make_gdrive_delta(root_path: &str) -> GoogleDriveDelta {
        GoogleDriveDelta::new(
            OAuthToken {
                access_token: String::new(),
                refresh_token: String::new(),
                expiry: Utc::now() + chrono::Duration::hours(1),
                token_type: "Bearer".into(),
            },
            "root".into(), root_path.into(), PathBuf::from("/nonexistent/rclone"), "test".into(),
        )
    }

    /// A stand-in for Google: answers by the start of the request path.
    async fn google(root_path: &str, answers: &[(&str, u16, &str)]) -> GoogleDriveDelta {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut d = make_gdrive_delta(root_path);
        d.api = format!("http://{}", listener.local_addr().unwrap());
        let answers: Vec<_> = answers.iter().map(|(p, s, b)| (p.to_string(), *s, b.to_string())).collect();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut req = Vec::new();
                while !req.ends_with(b"\r\n\r\n") { req.push(s.read_u8().await.unwrap()); }
                let req = String::from_utf8(req).unwrap();
                let path = req.split(' ').nth(1).unwrap();
                let (status, body) = answers.iter().find(|(p, _, _)| path.starts_with(p.as_str()))
                    .map_or((404, "{}".to_string()), |(_, s, b)| (*s, b.clone()));
                s.write_all(format!("HTTP/1.1 {status} x\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()).as_bytes()).await.unwrap();
            }
        });
        d
    }

    const ROOT: (&str, u16, &str) = ("/files/root?", 200, r#"{"id":"R1"}"#);

    fn feed(files: &str) -> String { format!(r#"{{"newStartPageToken":"t2","changes":[{files}]}}"#) }
    fn show(c: &RemoteChange) -> String {
        match c {
            RemoteChange::Added { meta } | RemoteChange::Modified { meta, .. } =>
                format!("+{}{}", meta.path, if meta.is_dir { "/" } else { "" }),
            RemoteChange::Deleted { path, item_id } => format!("-{path}#{}", item_id.as_deref().unwrap_or("")),
            RemoteChange::Relist { dir, item_id } => format!("?{dir}#{item_id}"),
            RemoteChange::Unresolved { what } => format!("!{what}"),
        }
    }

    /// Google reports the real id of the top folder, never "root", and only
    /// the direct parent of each item.
    #[tokio::test]
    async fn google_changes_are_placed_by_their_parents() {
        let folder = GOOGLE_FOLDER;
        let changes = feed(&[
            r#"{"fileId":"f0","file":{"id":"f0","name":"top.bin","size":"5","parents":["R1"]}}"#.to_string(),
            // Listed before the folder it is in.
            r#"{"fileId":"f1","file":{"id":"f1","name":"a/b","parents":["new"]}}"#.into(),
            format!(r#"{{"fileId":"new","file":{{"id":"new","name":"New","mimeType":"{folder}","parents":["p2"]}}}}"#),
            r#"{"fileId":"d1","file":{"id":"d1","name":"Letter","mimeType":"application/vnd.google-apps.document","parents":["p2"]}}"#.into(),
            r#"{"fileId":"g1","removed":true}"#.into(),
            r#"{"fileId":"g2","file":{"id":"g2","name":"old","trashed":true,"parents":["p2"]}}"#.into(),
            r#"{"fileId":"s1","file":{"id":"s1","name":"shared with me"}}"#.into(),
            r#"{"fileId":"s2","file":{"id":"s2","name":"x","parents":["hidden"]}}"#.into(),
            r#"{"removed":false}"#.into(),
        ].join(","));
        let d = google("", &[ROOT, ("/changes?", 200, &changes),
            ("/files/p2?", 200, r#"{"id":"p2","name":"Sub","parents":["p1"]}"#),
            ("/files/p1?", 200, r#"{"id":"p1","name":"Docs","parents":["R1"]}"#)]).await;
        let (got, token) = d.changes_since("t1").await.unwrap();
        assert_eq!(token, "t2");
        assert_eq!(got.iter().map(show).collect::<Vec<_>>(), [
            "+top.bin", "+Docs/Sub/New/a／b", "+Docs/Sub/New/", "?Docs/Sub#d1", "-#g1", "-Docs/Sub/old#g2", "-#s1", "-#s2"]);
    }

    /// Skipping a change we failed to look up would lose it for good.
    #[tokio::test]
    async fn google_failed_lookup_fails_the_poll() {
        let changes = feed(r#"{"fileId":"f","file":{"id":"f","name":"f","parents":["p"]}}"#);
        for bad in [(500, "oops"), (200, r#"{"unexpected":1}"#)] {
            let d = google("", &[ROOT, ("/changes?", 200, &changes), ("/files/p?", bad.0, bad.1)]).await;
            assert!(d.changes_since("t1").await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn google_remote_that_is_a_subfolder() {
        let changes = feed(r#"{"fileId":"a","file":{"id":"a","name":"a","parents":["W"]}},{"fileId":"b","file":{"id":"b","name":"b","parents":["R1"]}}"#);
        let answers = [ROOT, ("/changes?", 200, changes.as_str()), ("/files?q=", 200, r#"{"files":[{"id":"W"}]}"#),
            ("/files/R1?", 200, r#"{"id":"R1","name":"My Drive"}"#)];
        let d = google("Work", &answers).await;
        assert_eq!(d.changes_since("t1").await.unwrap().0.iter().map(show).collect::<Vec<_>>(), ["+a", "-#b"]);
        let d = google("Gone", &[ROOT, ("/changes?", 200, &changes), ("/files?q=", 200, r#"{"files":[]}"#)]).await;
        assert!(d.changes_since("t1").await.is_err());
    }

    // ── HTTP error mapping tests ─────────────────────────────────────────

    #[test]
    fn test_map_410_to_token_expired() {
        let err = GoogleDriveDelta::map_http_error(
            reqwest::StatusCode::GONE, "sync token expired",
        );
        assert!(matches!(err, SyncError::TokenExpired));
    }

    #[test]
    fn test_map_401_to_permission_denied() {
        let err = GoogleDriveDelta::map_http_error(
            reqwest::StatusCode::UNAUTHORIZED, "invalid credentials",
        );
        assert!(matches!(err, SyncError::PermissionDenied(_)));
    }

    #[test]
    fn test_map_429_to_transient() {
        let err = GoogleDriveDelta::map_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS, "rate limited",
        );
        assert!(matches!(err, SyncError::Transient(_)));
    }

    #[test]
    fn test_map_500_to_transient() {
        let err = GoogleDriveDelta::map_http_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR, "oops",
        );
        assert!(matches!(err, SyncError::Transient(_)));
    }

    #[test]
    fn test_map_403_rate_limit_to_transient() {
        // Google Drive returns quota errors as 403 with rateLimitExceeded in body
        let body = r#"{"error":{"code":403,"message":"Quota exceeded","errors":[{"reason":"rateLimitExceeded"}],"details":[{"reason":"RATE_LIMIT_EXCEEDED"}]}}"#;
        let err = GoogleDriveDelta::map_http_error(
            reqwest::StatusCode::FORBIDDEN, body,
        );
        assert!(matches!(err, SyncError::Transient(_)), "403 rate limit should be Transient, got: {err:?}");
    }

    #[test]
    fn test_map_403_user_rate_limit_to_transient() {
        let body = r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#;
        let err = GoogleDriveDelta::map_http_error(
            reqwest::StatusCode::FORBIDDEN, body,
        );
        assert!(matches!(err, SyncError::Transient(_)));
    }

    #[test]
    fn test_map_403_real_permission_denied() {
        // A genuine 403 without rate limit keywords should still be PermissionDenied
        let err = GoogleDriveDelta::map_http_error(
            reqwest::StatusCode::FORBIDDEN, "insufficient permissions",
        );
        assert!(matches!(err, SyncError::PermissionDenied(_)));
    }

    // ── OneDrive JSON parsing tests ─────────────────────────────────────

    #[test]
    fn test_parse_onedrive_delta_response() {
        let json = r#"{
            "value": [
                {
                    "id": "01ABCDEFG",
                    "name": "report.docx",
                    "size": 51200,
                    "lastModifiedDateTime": "2026-04-10T14:30:00Z",
                    "parentReference": {
                        "path": "/drive/root:/Documents"
                    },
                    "file": {
                        "mimeType": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                        "hashes": {
                            "sha1Hash": "aabbccdd",
                            "quickXorHash": "eeff0011"
                        }
                    }
                }
            ],
            "@odata.deltaLink": "https://graph.microsoft.com/v1.0/me/drive/root/delta?token=abc123"
        }"#;
        let resp: OneDriveDeltaResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.value.len(), 1);
        assert_eq!(resp.delta_link.unwrap(), "https://graph.microsoft.com/v1.0/me/drive/root/delta?token=abc123");
        assert!(resp.next_link.is_none());

        let item = &resp.value[0];
        assert_eq!(item.id, "01ABCDEFG");
        assert_eq!(item.name.as_deref(), Some("report.docx"));
        assert_eq!(item.size.unwrap(), 51200);
        assert!(item.folder.is_none());
        assert!(item.deleted.is_none());
        let hashes = item.file.as_ref().unwrap().hashes.as_ref().unwrap();
        assert_eq!(hashes.sha1_hash.as_deref(), Some("aabbccdd"));
    }

    /// rclone can only see `quickxor` on OneDrive (no sha1 on personal
    /// drives), so the delta-stored ETag must be quickxor in rclone's
    /// spelling (lowercase hex), not Graph's base64 — otherwise no upload
    /// precondition or full-listing comparison can ever match it.
    #[test]
    fn onedrive_etag_prefers_quickxor_as_lowercase_hex() {
        let h = OneDriveHashes {
            sha1_hash:      Some("847BFC9AE8A6AD75E03BBDA5B0200194D2BE6049".into()),
            quick_xor_hash: Some("U7+DihnRkOTG+YLW135a4acY6YQ=".into()),
        };
        assert_eq!(onedrive_content_etag(&h).as_deref(),
                   Some("53bf838a19d190e4c6f982d6d77e5ae1a718e984"));
        let sha1_only = OneDriveHashes {
            sha1_hash: Some("847BFC9AE8A6AD75E03BBDA5B0200194D2BE6049".into()),
            quick_xor_hash: None,
        };
        assert_eq!(onedrive_content_etag(&sha1_only).as_deref(),
                   Some("847bfc9ae8a6ad75e03bbda5b0200194d2be6049"));
    }

    #[test]
    fn test_parse_onedrive_deleted_item() {
        let json = r#"{
            "value": [{
                "id": "deleted-01",
                "name": "old.txt",
                "parentReference": {"path": "/drive/root:"},
                "deleted": {}
            }],
            "@odata.deltaLink": "https://example.com/delta?token=xyz"
        }"#;
        let resp: OneDriveDeltaResponse = serde_json::from_str(json).unwrap();
        assert!(resp.value[0].deleted.is_some());
        assert_eq!(resp.value[0].id, "deleted-01");
    }

    #[test]
    fn test_parse_onedrive_folder_item() {
        let json = r#"{
            "id": "folder-01",
            "name": "Photos",
            "parentReference": {"path": "/drive/root:"},
            "folder": {"childCount": 42}
        }"#;
        let item: OneDriveItem = serde_json::from_str(json).unwrap();
        assert!(item.folder.is_some());
        assert!(item.file.is_none());
        assert_eq!(item.id, "folder-01");
    }

    #[test]
    fn test_parse_onedrive_paginated_response() {
        let json = r#"{
            "value": [],
            "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/drive/root/delta?$skiptoken=abc"
        }"#;
        let resp: OneDriveDeltaResponse = serde_json::from_str(json).unwrap();
        assert!(resp.delta_link.is_none());
        assert_eq!(
            resp.next_link.unwrap(),
            "https://graph.microsoft.com/v1.0/me/drive/root/delta?$skiptoken=abc"
        );
    }

    // ── OneDrive path resolution tests ──────────────────────────────────

    fn make_onedrive_delta(root_path: &str) -> OneDriveDelta {
        OneDriveDelta::new(
            OAuthToken {
                access_token: String::new(),
                refresh_token: String::new(),
                expiry: Utc::now(),
                token_type: "Bearer".into(),
            },
            root_path.into(),
            "https://graph.microsoft.com/v1.0/me/drive".into(),
            PathBuf::from("/usr/bin/rclone"),
            "test".into(),
        )
    }

    fn make_onedrive_item(name: &str, parent_path: &str) -> OneDriveItem {
        OneDriveItem {
            root: None,
            id: format!("od-id-{name}"),
            name: Some(name.into()),
            size: Some(100),
            last_modified_date_time: Some("2026-04-10T12:00:00Z".into()),
            parent_reference: Some(OneDriveParentRef {
                path: Some(parent_path.into()),
            }),
            folder: None,
            file: None,
            deleted: None,
        }
    }

    /// Microsoft Graph occasionally returns a `driveItem` with no `name`
    /// field. Pre-fix this killed the entire delta page (and stalled every
    /// subsequent poll). Post-fix, `name` is `Option<String>` and the
    /// item is skipped on the per-item path. Verify both that the page
    /// still parses and that `resolve_item_path` returns `None`.
    #[test]
    fn test_onedrive_nameless_item_does_not_break_parse() {
        let json = r#"{
            "value": [
                {
                    "id":"abc",
                    "createdDateTime":"2024-11-29T12:01:52Z",
                    "parentReference":{"path":"/drive/root:/Documents"}
                },
                {
                    "id":"xyz",
                    "name":"keeper.txt",
                    "createdDateTime":"2024-11-29T12:01:52Z",
                    "parentReference":{"path":"/drive/root:"}
                }
            ],
            "@odata.deltaLink":"https://graph.microsoft.com/v1.0/me/drive/root/delta?token=fresh"
        }"#;
        let resp: OneDriveDeltaResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.value.len(), 2, "both items present in parsed value");
        assert!(resp.value[0].name.is_none(), "first item is nameless");
        assert!(resp.value[1].name.as_deref() == Some("keeper.txt"));

        // resolve_item_path: nameless → None, named → Some(...)
        let delta = make_onedrive_delta("");
        assert_eq!(delta.resolve_item_path(&resp.value[0]), None);
        assert_eq!(delta.resolve_item_path(&resp.value[1]).unwrap(), "keeper.txt");
    }

    #[test]
    fn test_onedrive_resolve_root_file() {
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item("readme.txt", "/drive/root:");
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.unwrap(), "readme.txt");
    }

    #[test]
    fn test_onedrive_resolve_root_file_alt() {
        let delta = make_onedrive_delta("/");
        let item = make_onedrive_item("readme.txt", "/drive/root:");
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.unwrap(), "readme.txt");
    }

    #[test]
    fn test_onedrive_resolve_nested_file() {
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item("report.pdf", "/drive/root:/Documents/Work");
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.unwrap(), "Documents/Work/report.pdf");
    }

    #[test]
    fn test_onedrive_resolve_with_sub_root() {
        let delta = make_onedrive_delta("/Documents");
        let item = make_onedrive_item("report.pdf", "/drive/root:/Documents/Work");
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.unwrap(), "Work/report.pdf");
    }

    #[test]
    fn test_onedrive_resolve_outside_root() {
        let delta = make_onedrive_delta("/Documents");
        let item = make_onedrive_item("photo.jpg", "/drive/root:/Photos");
        let path = delta.resolve_item_path(&item);
        assert!(path.is_none());
    }

    #[test]
    fn test_onedrive_resolve_no_parent() {
        let delta = make_onedrive_delta("");
        let item = OneDriveItem {
            root: None,
            id: "od-root-id".into(),
            name: Some("root".into()),
            size: None,
            last_modified_date_time: None,
            parent_reference: None,
            folder: Some(serde_json::json!({})),
            file: None,
            deleted: None,
        };
        let path = delta.resolve_item_path(&item);
        assert!(path.is_none());
    }

    #[test]
    fn test_onedrive_resolve_root_folder_with_sub_root() {
        // The root folder itself should be None when using a sub-root
        let delta = make_onedrive_delta("/Documents");
        let item = make_onedrive_item("Documents", "/drive/root:");
        let path = delta.resolve_item_path(&item);
        assert!(path.is_none(), "root folder itself should be skipped");
    }

    #[test]
    fn test_onedrive_resolve_drive_root_parent() {
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item("file.txt", "/drive/root");
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.unwrap(), "file.txt");
    }

    /// Microsoft Graph returns `parentReference.path` in the form
    /// `/drives/{drive_id}/root:/...` for non-default drives (SharePoint,
    /// business OneDrive with a specific drive_id). Pre-fix we only stripped
    /// `/drive/root:` (singular, no id) and fell through to passing the raw
    /// string. That meant the same item would land in the DB with a path
    /// like `drives/4139BC84D0721EB5/root:/test`, while the rclone poller
    /// reported it as `test` — two rows, identical (parent, name), no
    /// UNIQUE collision because remote_path differed. Reproducer for the
    /// duplicate-folder issue at the root of OneDrive mounts.
    #[test]
    fn test_onedrive_resolve_drives_id_root_prefix() {
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item(
            "test",
            "/drives/4139BC84D0721EB5/root:",
        );
        let path = delta.resolve_item_path(&item);
        assert_eq!(
            path.as_deref(), Some("test"),
            "must strip /drives/{{id}}/root: the same way it strips /drive/root:",
        );
    }

    #[test]
    fn test_onedrive_resolve_drives_id_root_nested() {
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item(
            "report.pdf",
            "/drives/4139BC84D0721EB5/root:/Documents/Work",
        );
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.as_deref(), Some("Documents/Work/report.pdf"));
    }

    #[test]
    fn test_onedrive_resolve_drives_id_root_no_colon() {
        // Some Graph responses give the bare `/drives/{id}/root` form when
        // the parent is the drive root itself.
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item(
            "file.txt",
            "/drives/4139BC84D0721EB5/root",
        );
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.as_deref(), Some("file.txt"));
    }

    #[test]
    fn test_onedrive_resolve_drives_id_with_sub_root() {
        let delta = make_onedrive_delta("/Documents");
        let item = make_onedrive_item(
            "report.pdf",
            "/drives/4139BC84D0721EB5/root:/Documents/Work",
        );
        let path = delta.resolve_item_path(&item);
        assert_eq!(path.as_deref(), Some("Work/report.pdf"));
    }

    // ── Unknown parentReference.path shapes (skip-not-root) ───────────────
    //
    // Microsoft Graph documents only the two shapes we handle, but reality
    // has a habit of producing surprises (recyclebin, shared-with-me,
    // future API additions, malformed responses). Pre-fix, an unknown
    // shape passed through and the raw string became the parent path —
    // which lets a genuinely-nested item land at our mount root, the same
    // class of bug as the SharePoint duplicate-folder issue. Skipping is
    // strictly safer: live items get re-discovered on the next rclone
    // poll cycle, and deletes are caught either by the id-aware dispatch
    // (milestone 3) or the verifying-stat self-heal on next hydration.

    #[test]
    fn test_onedrive_resolve_unknown_prefix_skipped() {
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item(
            "weird.txt",
            "/special/recyclebin/items/abc",
        );
        assert_eq!(
            delta.resolve_item_path(&item), None,
            "unrecognized parent path shape must NOT silently root the item",
        );
    }

    #[test]
    fn test_onedrive_resolve_empty_parent_path_skipped() {
        // parentReference.path is missing entirely (the field is None on
        // OneDriveParentRef). Pre-fix this fell through with raw="" and
        // the item landed at the mount root.
        let delta = make_onedrive_delta("");
        let item = OneDriveItem {
            root: None,
            id: "od-id".into(),
            name: Some("orphan.txt".into()),
            size: Some(1),
            last_modified_date_time: None,
            parent_reference: Some(OneDriveParentRef { path: None }),
            folder: None,
            file: None,
            deleted: None,
        };
        assert_eq!(
            delta.resolve_item_path(&item), None,
            "missing parent path is not a valid mount-root signal",
        );
    }

    #[test]
    fn test_onedrive_resolve_drives_items_id_form_skipped() {
        // Graph occasionally returns parent path as an item-ID reference
        // (`/drives/{drive_id}/items/{item_id}`) instead of a logical
        // path. We can't translate item IDs to paths without an extra
        // round-trip, so skip and let the next poll handle the item.
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item(
            "file.txt",
            "/drives/4139BC84D0721EB5/items/01ABC123",
        );
        assert_eq!(delta.resolve_item_path(&item), None);
    }

    #[test]
    fn test_onedrive_resolve_unknown_prefix_does_not_crash_with_special_chars() {
        // The parent path can contain anything — the warn! line includes
        // it as a tracing field, which must not panic on quotes, control
        // characters, or non-ASCII. Just verify None and no panic.
        let delta = make_onedrive_delta("");
        let item = make_onedrive_item(
            "x",
            "/some/weird/path/with \"quotes\" and \n newlines",
        );
        assert_eq!(delta.resolve_item_path(&item), None);
    }

    // ── OneDrive HTTP error mapping tests ────────────────────────────────

    #[test]
    fn test_onedrive_map_410_to_token_expired() {
        let err = OneDriveDelta::map_http_error(
            reqwest::StatusCode::GONE, "delta link expired",
        );
        assert!(matches!(err, SyncError::TokenExpired));
    }

    #[test]
    fn test_onedrive_map_404_resync_to_token_expired() {
        let err = OneDriveDelta::map_http_error(
            reqwest::StatusCode::NOT_FOUND,
            r#"{"error":{"code":"resyncRequired","message":"..."}}"#,
        );
        assert!(matches!(err, SyncError::TokenExpired));
    }

    #[test]
    fn test_onedrive_map_404_normal_is_fatal() {
        let err = OneDriveDelta::map_http_error(
            reqwest::StatusCode::NOT_FOUND, "not found",
        );
        assert!(matches!(err, SyncError::Fatal(_)));
    }

    #[test]
    fn test_onedrive_map_429_to_transient() {
        let err = OneDriveDelta::map_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS, "throttled",
        );
        assert!(matches!(err, SyncError::Transient(_)));
    }
}
