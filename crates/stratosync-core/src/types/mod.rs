/// Central domain types shared across all stratosync crates.
use std::time::SystemTime;
use serde::{Deserialize, Serialize};

// ── Inode number ──────────────────────────────────────────────────────────────

/// Inode number. Allocated from SQLite's auto-increment; never reused within a
/// DB lifetime. Inode 1 is always the root of a mount.
pub type Inode = u64;
pub const FUSE_ROOT_INODE: Inode = 1;

/// Remote path prefix where conflict files are stored, keeping them
/// out of the user-visible namespace on the cloud backend.
pub const CONFLICT_PREFIX: &str = ".stratosync-conflicts/";

// ── File kind ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    File,
    Directory,
    Symlink,
}

// ── Hydration / sync status ───────────────────────────────────────────────────

/// The lifecycle state of a file entry in the daemon.
/// See docs/architecture/03-sync-engine.md for the full state machine diagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncStatus {
    /// Metadata known; no local data. Will hydrate on open().
    Remote,
    /// Download in progress. FUSE open() blocks until this resolves.
    Hydrating,
    /// Local cache is fresh and matches remote (by ETag).
    Cached,
    /// Local cache has unsaved writes; upload pending.
    Dirty,
    /// Upload in progress.
    Uploading,
    /// Remote changed while we had a cached copy; re-hydrate on next open().
    Stale,
    /// Both local and remote changed concurrently. Conflict file created.
    Conflict,
}

impl SyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remote    => "remote",
            Self::Hydrating => "hydrating",
            Self::Cached    => "cached",
            Self::Dirty     => "dirty",
            Self::Uploading => "uploading",
            Self::Stale     => "stale",
            Self::Conflict  => "conflict",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "remote"    => Some(Self::Remote),
            "hydrating" => Some(Self::Hydrating),
            "cached"    => Some(Self::Cached),
            "dirty"     => Some(Self::Dirty),
            "uploading" => Some(Self::Uploading),
            "stale"     => Some(Self::Stale),
            "conflict"  => Some(Self::Conflict),
            _           => None,
        }
    }

    /// Returns true if the file has local data that must not be evicted.
    pub fn has_local_data(self) -> bool {
        matches!(self, Self::Cached | Self::Dirty | Self::Uploading | Self::Conflict)
    }

    /// Returns true if a hydration is already in progress or queued.
    pub fn is_hydrating(self) -> bool {
        self == Self::Hydrating
    }

    /// Returns true if the file needs to be fetched before it can be read.
    pub fn needs_hydration(self) -> bool {
        matches!(self, Self::Remote | Self::Stale)
    }
}

// ── File entry (the core record in file_index) ────────────────────────────────

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub inode:       Inode,
    pub mount_id:    u32,
    pub parent:      Inode,
    pub name:        String,
    pub remote_path: String,
    pub kind:        FileKind,
    pub size:        u64,
    pub mtime:       SystemTime,
    pub etag:        Option<String>,
    pub status:      SyncStatus,
    pub cache_path:  Option<std::path::PathBuf>,
    pub cache_size:  Option<u64>,
    pub dir_listed:  Option<SystemTime>,
}

impl FileEntry {
    /// Returns the file extension (without leading dot), if any.
    pub fn extension(&self) -> Option<&str> {
        std::path::Path::new(&self.name)
            .extension()
            .and_then(|e| e.to_str())
    }

    /// Returns the file stem (name without extension).
    pub fn stem(&self) -> &str {
        std::path::Path::new(&self.name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.name)
    }
}

// ── Remote metadata (what rclone returns from lsjson) ─────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RcloneLsJsonEntry {
    pub path:      String,
    pub name:      String,
    pub size:      i64,
    #[serde(rename = "MimeType")]
    pub mime_type: Option<String>,
    pub mod_time:  String,   // RFC3339
    pub is_dir:    bool,
    pub hashes:    Option<std::collections::HashMap<String, String>>,
    #[serde(rename = "ID")]
    pub id:        Option<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteMetadata {
    pub path:      String,
    pub name:      String,
    pub size:      u64,
    pub mtime:     SystemTime,
    pub is_dir:    bool,
    pub etag:      Option<String>,
    pub checksum:  Option<String>,
    pub mime_type: Option<String>,
    /// Backend-stable identifier — Microsoft Graph item ID, Google
    /// Drive file ID, etc. Survives renames and moves: same item, same
    /// ID. None for backends without a stable ID concept (S3, plain
    /// WebDAV) or for items returned by paths that don't expose one.
    /// The poller uses this (when present) to detect renames as
    /// in-place updates of the existing row instead of "delete old +
    /// insert new" — which avoids the OneDrive-delta stale-row class
    /// of bugs that drove the v0.12.3 self-heal band-aid.
    pub item_id:   Option<String>,
}

impl TryFrom<RcloneLsJsonEntry> for RemoteMetadata {
    type Error = anyhow::Error;

    fn try_from(e: RcloneLsJsonEntry) -> Result<Self, Self::Error> {
        let mtime = chrono::DateTime::parse_from_rfc3339(&e.mod_time)
            .map(SystemTime::from)
            .map_err(|err| anyhow::anyhow!("{:?}: bad time {:?}: {err}", e.path, e.mod_time))?;

        // Prefer SHA-1 or MD5 as a stable content identifier; fall back to
        // provider-specific ID (Google Drive file ID, etc.) as a poor-man's
        // etag. rclone uses lowercase hash names (sha1, md5) in its JSON.
        let etag = e.hashes.as_ref()
            .and_then(|h| {
                h.get("sha1").or_else(|| h.get("SHA-1"))
                    .or_else(|| h.get("md5")).or_else(|| h.get("MD5"))
                    // OneDrive: rclone exposes only quickxor.
                    .or_else(|| h.get("quickxor"))
                    .cloned()
            })
            .or_else(|| e.id.clone());

        let checksum = e.hashes.as_ref()
            .and_then(|h| h.get("sha256").or_else(|| h.get("SHA-256")).cloned());

        Ok(Self {
            path:      e.path,
            name:      e.name,
            size:      e.size.max(0) as u64,
            mtime,
            is_dir:    e.is_dir,
            etag,
            checksum,
            mime_type: e.mime_type,
            // We forward the rclone ID as item_id even though it's
            // already serving as the etag fallback above. The two roles
            // are different: etag is "did the content change?", item_id
            // is "is this the same item across renames?". Using the
            // same value for both is a transitional convenience —
            // backends with real etags get to keep them, and item_id
            // still serves rename detection.
            // rclone gives a shortcut as `target\tshortcut` and a OneDrive
            // item as `drive#item`; changes are reported with the last part.
            item_id:   e.id.map(|id| id.rsplit(['\t', '#']).next().unwrap_or(&id).to_owned()),
        })
    }
}

// ── Remote change (detected by poller) ───────────────────────────────────────

#[derive(Debug, Clone)]
pub enum RemoteChange {
    Added    { meta: RemoteMetadata },
    Modified { meta: RemoteMetadata, old_etag: Option<String> },
    /// `item_id` is the backend's stable identifier, when known. The
    /// poller prefers ID-based deletion (so renamed-then-deleted items
    /// still resolve to the right row even if our cached `path` is
    /// stale) and falls back to path matching when None. OneDrive and
    /// Google Drive both expose IDs on delete events; backends without
    /// a stable-ID concept pass None and the path fallback handles them.
    Deleted  { path: String, item_id: Option<String> },
    /// Something changed in folder `dir`, but only a listing tells what the
    /// item is called for us (rclone shows a Google document as `x.docx`).
    Relist   { dir: String, item_id: String },
    /// A change we can't place at all. Only a full listing helps.
    Unresolved { what: String },
}

// ── Sync queue operations ─────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncOp {
    Upload,
    Delete,
    Mkdir,
    Rmdir,
    Rename,
    Move,
}

impl SyncOp {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Delete => "delete",
            Self::Mkdir  => "mkdir",
            Self::Rmdir  => "rmdir",
            Self::Rename => "rename",
            Self::Move   => "move",
        }
    }
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("not found: {0}")]
    NotFound(String),

    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("etag conflict: local={local:?} remote={remote:?}")]
    Conflict { local: Option<String>, remote: Option<String> },

    #[error("quota exceeded")]
    QuotaExceeded,

    #[error("network error: {0}")]
    Network(String),

    #[error("transient error (will retry): {0}")]
    Transient(String),

    #[error("change token expired or invalidated")]
    TokenExpired,

    #[error("operation not supported")]
    NotSupported,

    #[error("backend fatal: {0}")]
    Fatal(String),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl SyncError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Network(_) | Self::Transient(_) | Self::QuotaExceeded)
    }
}

#[cfg(test)]
mod lsjson_etag_tests {
    use super::*;

    fn entry(hashes: &[(&str, &str)]) -> RcloneLsJsonEntry {
        RcloneLsJsonEntry {
            path: "f".into(), name: "f".into(), size: 1, mime_type: None,
            mod_time: "2024-01-01T00:00:00Z".into(), is_dir: false,
            hashes: Some(hashes.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()),
            id: Some("4139BC84D0721EB5#4139BC84D0721EB5!16481".into()),
        }
    }

    /// OneDrive lsjson only offers `quickxor`. Without picking it, the
    /// etag fell back to the item ID, which says nothing about content.
    #[test]
    fn onedrive_quickxor_is_used_instead_of_item_id() {
        let m = RemoteMetadata::try_from(entry(&[("quickxor", "043b02bc1c911f62aa943274ad2da35c3ea1dd26")])).unwrap();
        assert_eq!(m.etag.as_deref(), Some("043b02bc1c911f62aa943274ad2da35c3ea1dd26"));
    }

    /// gdrive's preference must not change: stored sha1 etags are
    /// compared verbatim by the full-listing poller, so switching the
    /// family would mark every cached row stale.
    #[test]
    fn gdrive_keeps_sha1_preference() {
        let m = RemoteMetadata::try_from(entry(&[
            ("md5", "8cdbe53eaf2dcf885824a5c1563e2a4a"),
            ("sha1", "847bfc9ae8a6ad75e03bbda5b0200194d2be6049"),
        ])).unwrap();
        assert_eq!(m.etag.as_deref(), Some("847bfc9ae8a6ad75e03bbda5b0200194d2be6049"));
    }
}
