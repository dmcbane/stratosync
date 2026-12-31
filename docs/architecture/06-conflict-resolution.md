# Conflict Resolution

## Conflict Taxonomy

Not all conflicts are equal. We distinguish three categories:

### Type 1: Clean Remote Win
The local file is unmodified (status=CACHED) and the remote has changed.  
**Resolution**: Evict local cache, re-hydrate on next open. No conflict file created.

### Type 2: Clean Local Win  
The local file is dirty (status=DIRTY) and the remote has not changed since we last synced (ETags match).  
**Resolution**: Normal upload. No conflict.

### Type 3: True Conflict
Both local and remote have been modified since the last known-good sync point.  
**Resolution**: Both versions are preserved. This is the case that requires active handling.

---

## Detection Points

True conflicts are detected at two points:

**A. Upload time (optimistic lock failure)**  
When uploading, we check the remote ETag. If `remote_etag != known_etag`, a concurrent edit happened.

Before calling it a conflict we compare checksums: if the remote already holds exactly our bytes (our own upload whose confirmation got lost), there is none.

**B. Remote poll time**  
Not implemented. The poller leaves the ETag of DIRTY, UPLOADING and CONFLICT rows alone, so that the upload-time check still sees the difference.

---

## Resolution Algorithm

```
Inputs:
  - local_path:    path to dirty local cache file
  - local_etag:    ETag of the version we based our edits on (known_etag)
  - remote_path:   canonical remote path
  - remote_etag:   current ETag on the remote
  - remote_mtime:  mtime of the remote version

Steps:

1. IDENTIFY winner
   Canonical (winning) path = remote_path (remote always wins the name)
   The remote version is what other clients see; we don't rename it.

2. BUILD conflict filename
   stem = remote_path.file_stem()       // "report"
   ext  = remote_path.extension()       // "pdf"
   ts   = mtime(local_path).format("%Y%m%dT%H%M%SZ") // "20250315T142301Z"
                                        // not now(): a retry reuses the name
   hash = local_content_sha256()[..8]   // "a3f2e1b9"

   conflict_name = "{stem}.conflict.{ts}.{hash}.{ext}"
   // → "report.conflict.20250315T142301Z.a3f2e1b9.pdf"

   conflict_remote = ".stratosync-conflicts/" + parent(remote_path)
                   + "/" + conflict_name
   // Conflicts live under a dedicated remote prefix, NOT alongside the
   // canonical file. Keeps the user-visible namespace clean.

3. UPLOAD the local (conflicting) version under the conflict name
   backend.upload(local_path, conflict_remote, if_match=None)

4. DOWNLOAD the winning (remote) version to replace the cache
   backend.download(remote_path, local_path)
   Update file_index: etag=remote_etag, status=CACHED

5. INSERT a new file_index row for the conflict file
   (same parent_inode, kind=file, status=CONFLICT, no cache_path)

6. NOTIFY the user
   - emit a desktop notification via libnotify / notify-send
   - log to daemon journal at WARN level
   - set xattr user.stratosync.has_conflict = "1" on the parent directory
     (allows file manager integration to show conflict badge)
```

---

## Conflict-namespace isolation (`.stratosync-conflicts/`)

Conflict siblings live under a dedicated remote prefix, mirroring the
canonical directory tree:

```
gdrive:/Documents/report.pdf                              # canonical
gdrive:/.stratosync-conflicts/Documents/report.conflict.20260403T142301Z.a3f2e1b9.pdf
```

This is a deliberate departure from the v0.11.0 behavior, where conflict
files lived next to the canonical version. Reasons:

- **Clean user-visible namespace.** A directory full of `.conflict.*` files
  is noisy; isolation hides them by default but keeps them recoverable.
- **Bulk cleanup is trivial.** `stratosync conflicts cleanup` just walks
  the prefix; it doesn't have to scan the whole tree.
- **Round-trip safety.** The poller, watcher, and upload queue all filter
  the conflict prefix at every ingress point, so a conflict file isn't
  re-imported as regular content or re-uploaded as a new conflict-of-a-
  conflict.

A startup tree walk migrates any pre-existing conflict siblings (from older
deployments) into the new namespace.

The `.stratosync-conflicts` name is a reserved filename — `validate_filename`
in the FUSE layer rejects it on `create`/`mkdir` so user code can't collide
with the prefix.

---

## Conflict Filename Design

`report.conflict.20250315T142301Z.a3f2e1b9.pdf`

Key properties:
- **Human-readable**: date/time is ISO 8601, immediately scannable.
- **Sortable**: conflicts for the same file sort together.
- **Disambiguating**: SHA256 prefix distinguishes multiple conflicts at the same second.
- **Extension preserved**: file managers open it with the right app.
- **Doesn't hide in plain sight**: unlike Dropbox's `(conflicted copy)` suffix which appears at the end, ours makes the conflict status the first thing you read after the stem.

Comparison with existing tools:

| Tool | Conflict name |
|------|---------------|
| Syncthing | `report.sync-conflict-20250315-142301-DEVICEID.pdf` |
| Nextcloud | `report (conflicted copy 2025-03-15 142301).pdf` |
| Dropbox | `report (Dale's conflicted copy 2025-03-15).pdf` |
| **stratosync** | `report.conflict.20250315T142301Z.a3f2e1b9.pdf` |

---

## Text File 3-Way Merge (Optional)

For plain text files, a 3-way merge can often resolve conflicts automatically. This requires knowing the common ancestor — the version of the file when both sides last agreed.

### Base Version Store

Base versions are stored locally in a content-addressed object store at
`~/.cache/stratosync/{mount_name}/.bases/objects/`, following git's layout
convention (`{sha256[..2]}/{sha256[2..]}`). Content-addressing gives free
deduplication.

Bases are captured at two points:
- **On hydration**: when a file is first downloaded from the remote
- **On upload**: when a file is successfully uploaded, the uploaded content becomes the new base

Only text-mergeable files get base snapshots (gated by extension allowlist,
size threshold ≤ `base_max_file_size`, and NUL-byte binary detection).

The `base_versions` table in StateDb maps `(inode, mount_id)` → `object_hash`.
Stale entries are evicted every 6 hours based on `base_retention_days`.

```toml
[sync]
text_conflict_strategy = "merge"   # default: "keep_both"
text_extensions = ["md", "txt", "rs", "py", "toml", "yaml", "json"]
base_retention_days = 30           # how long to keep base objects
base_max_file_size = "10 MB"       # skip base capture for larger files
```

### Merge Algorithm

When `text_conflict_strategy = "merge"` and a base version exists:

```
base   = content-addressed blob from .bases/objects/
local  = current dirty cache file
remote = downloaded from backend to temp file

result = git merge-file --stdout local base remote

exit 0 (clean merge):
    write merged content to canonical path
    upload merged result (no ETag check)
    update base version to merged result
    no conflict file created

exit 1 (conflict markers):
    write merged-with-markers to canonical path
    create .conflict.* sibling with original local version
    notify user: "Partial merge — review conflict markers"

other/failed/git not found:
    fall back to keep_both (existing behavior)
```

We shell out to `git merge-file` — it is the gold standard for 3-way text
merge, available on virtually all Linux systems, and produces standard
`<<<<<<<` / `=======` / `>>>>>>>` conflict markers. If `git` is not
installed, merge is silently skipped and the keep-both strategy applies.

---

## Directory Conflicts

Directory-level conflicts (e.g., same directory deleted remotely while files were added locally) are handled conservatively:

1. Remote delete of a directory that has local `DIRTY` files → abort the remote delete, keep the directory, log a warning.
2. Local rename of a directory while remote renamed the same directory → local rename wins for paths we own; add both to file_index; flag for user review.

---

## Conflict Resolution CLI

The `stratosync conflicts` command lists all conflict files, and four subcommands resolve them:

```
$ stratosync conflicts
Mount: gdrive
────────────────────────────────────────────────────────────
  CONFLICT  report.pdf
            inode=42  size=12 KB  modified=2025-03-15 14:23 UTC
            remote: Documents/report.pdf

$ stratosync conflicts keep-local  ~/GoogleDrive/Documents/report.pdf
$ stratosync conflicts keep-remote ~/GoogleDrive/Documents/report.pdf
$ stratosync conflicts merge       ~/GoogleDrive/Documents/report.pdf
$ stratosync conflicts diff        ~/GoogleDrive/Documents/report.pdf
$ stratosync conflicts cleanup [--dry-run]
```

- **keep-local**: uploads the local cached version, deletes the `.conflict.*` sibling
- **keep-remote**: downloads the remote version, deletes the `.conflict.*` sibling
- **merge**: attempts 3-way merge via `git merge-file` using the base version
  store; on conflict markers, writes them to the file for manual editing
- **diff**: shows a unified diff between local and remote versions
- **cleanup**: walks `.stratosync-conflicts/` and drops siblings whose content
  is byte-equal to the canonical file (the common case after a transient
  false-positive). Has a stat-based fast path before the byte-compare and
  shows live per-entry progress. `--dry-run` reports what would be removed
  without modifying anything.

---

## Design: resolve now or later

**Status: proposed, not implemented.** Today the remote version always takes
the file's name, the local version becomes a conflict copy, and the user is
told afterwards. This design asks first.

### What the user sees

When a conflict is found, a notification offers the choice:

> **report.pdf was changed here and in the cloud**
> Here: today 14:23, 1.2 MB. Cloud: today 14:20, 1.1 MB.
> [Keep mine] [Keep cloud] [Keep both] [Decide later]

- **Decide later**, closing the notification, not answering, and having no
  desktop session all mean the same: the conflict waits. Nothing is decided
  by a timeout.
- While it waits, the file in the mount stays **the user's own version** and
  can be read and edited. Its name doesn't change.
- Waiting conflicts are listed in the tray, the dashboard and
  `stratosync conflicts`, and can be resolved from there at any time.
- Several conflicts within a few seconds give one notification ("12 files
  were changed in both places") with [Review] and [Decide later]. Choices can
  be applied to all listed files.
- Reminders: once a day while anything is waiting. Never one per poll.

Text files that merge cleanly are still merged without asking when
`text_conflict_strategy = "merge"`.

```toml
[daemon.sync]
on_conflict = "ask"               # or "keep_both": today's behaviour
conflict_reminder = "24h"         # "0" turns reminders off
conflict_copy_max_size = "2 GiB"  # larger files get no safety copy; "0": none do
```

```
stratosync conflicts                              # list, oldest first
stratosync conflicts resolve PATH --keep mine|cloud|both
stratosync conflicts resolve --all --keep both
```

`keep-local`, `keep-remote` and `merge` stay as shorthands.

### Rules

1. **Nothing is lost while undecided.** Before asking, upload the local
   version to `.stratosync-conflicts/` (steps 2-3 of the algorithm above).
   A disk failure while a conflict waits then loses nothing. Edits made
   while waiting refresh this copy, using the normal upload delay.
   Files larger than `conflict_copy_max_size` (default 2 GiB) are the
   exception: every refresh uploads the whole file again, so until the choice
   is made only this computer has the local version. The notification and the
   conflict list say so. The limit is checked again at every refresh; a copy
   that already exists is kept when the file grows past it, and is marked as
   out of date.
2. **Nothing else waits.** A conflict must not hold up other files.
3. **A choice applies to what was shown.** If the cloud version changed
   again since the question was asked, don't act on the answer: show the new
   details and ask again.
4. **Waiting survives restarts**, because it is stored in the state DB.

### State

The original row gets status `conflict` and keeps its `cache_path`. That
separates it from the row of a conflict *copy*, which has none. Details go in
a new table:

```sql
CREATE TABLE conflicts (
    inode        INTEGER PRIMARY KEY REFERENCES file_index(inode) ON DELETE CASCADE,
    base_etag    TEXT,              -- version the local edit started from
    remote_etag  TEXT,              -- cloud version shown to the user;
    remote_size  INTEGER,           --   NULL etag: deleted in the cloud
    remote_mtime INTEGER,
    copy_path    TEXT,              -- in .stratosync-conflicts/; NULL: too large
    copy_stale   INTEGER NOT NULL DEFAULT 0, -- 1: copy is older than the file
    detected_at  INTEGER NOT NULL,
    reminded_at  INTEGER            -- NULL: not asked yet
);
```

Every part of the daemon has to respect the waiting state:

| Part | Behaviour for a waiting file |
|------|------------------------------|
| Read | Serve the local version. |
| Write, truncate | Allowed. Status stays `conflict`; only the copy is refreshed. |
| Upload queue | Never upload to the original path. |
| Poller | Update `conflicts.remote_*` only. If the cloud now has the same bytes as the local file, close the conflict. |
| Deleted in the cloud | Keep the local file; record it as "deleted there". |
| Eviction, `cache clear` | Skip: this may be the newest version. |
| Rename | Allowed. The cloud file keeps its old name until the choice is made. |
| Delete | Counts as choosing "keep cloud", so the file comes back. See below. |
| Replaced by a rename, as many programs save | An edit, not a delete. |

Already in place since 0.13.0-beta.23: the poller, full-listing cleanup and
eviction leave `conflict` rows alone. Before that, a waiting file would have
become `stale` and been overwritten by the next open. **Still missing:** a
write currently turns any row `dirty`, which would upload over the cloud
version, so this must change before `conflict` rows may hold local content.

### Deleting a waiting file

A delete could mean "drop my version" or "remove this file everywhere". The
second would also delete changes made elsewhere that the user may never have
seen, so it counts as "keep cloud":

1. The file comes back with the cloud version, as a normal synced file.
2. A notification says: "report.pdf is back with the cloud version. Delete it
   again to remove it everywhere." That second delete is an ordinary one.
3. The safety copy, if there is one, stays in `.stratosync-conflicts/` for 30
   days in case the delete was a mistake, and is then removed. It doesn't
   count as a waiting conflict.

If the file was deleted in the cloud too, it stays deleted, without a
notification.

The file comes back after a few seconds, not at once: some programs save by
deleting the file and creating it again. A new file with the same name in that
time is an edit, and the conflict keeps waiting. Deleting a whole folder with
waiting files in it fails with "directory not empty" if the files are known to
come back; several of them give one notification.

### Applying a choice

The daemon does this, as a new IPC request. The CLI, tray and notification
only send it. (Today the CLI transfers files itself, which can race the
daemon.)

| Choice | Steps |
|--------|-------|
| Keep mine | Upload with `if_match = remote_etag`, then delete the copy. |
| Keep cloud | Download to a temporary file, check the etag, swap it in, then delete the copy. |
| Keep both | As "keep cloud", but leave the copy and give it its own row. This is today's result. If the copy is missing or out of date, upload it first, whatever its size, and stop if that fails. |

The `conflicts` row is removed last, so an interrupted choice can be repeated.
A failure leaves the conflict waiting and says so. "Keep mine" can keep the
replaced cloud version through file versioning, if that is enabled.

### Notifications

`notify-send --action` (libnotify 0.7.10 or later) prints the chosen action
and waits, so each question needs a background task that ends with the
daemon. Without action support, show a plain notification that names the tray
and the CLI.

### Order of work

1. State table, rules above, IPC request, CLI `resolve`; opt-in through
   `on_conflict = "ask"`.
2. Notification buttons, grouping and reminders.
3. Tray and dashboard lists with the same four choices.
4. Make `ask` the default.

Tests needed in `tests/transfer-lab`: decide later, then restart, then each
choice; edits while waiting; a file above the copy limit, and one that grows
past it, with "keep both"; deleting a waiting file, also by a program that
saves through delete and create; the cloud version changing between question and
answer; the cloud file deleted while waiting; 50 conflicts at once; and other
files still syncing meanwhile.
