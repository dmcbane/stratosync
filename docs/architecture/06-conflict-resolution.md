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

`stratosync conflicts` lists the files that wait for a decision, then the conflict
copies. These commands take the path of the file or of its copy:

```
$ stratosync conflicts diff    ~/GoogleDrive/Documents/report.pdf
$ stratosync conflicts resolve ~/GoogleDrive/Documents/report.pdf --keep mine|cloud|both
$ stratosync conflicts merge   ~/GoogleDrive/Documents/notes.md
$ stratosync conflicts cleanup [--dry-run]
```

- **resolve**: asks the daemon to keep one version or both. After both were kept,
  the file has the cloud version and the copy has yours: `mine` puts the copy's
  content into the file, `cloud` deletes the copy. `keep-local` and `keep-remote`
  are short for these.
- **merge**: 3-way merge via `git merge-file` with the base version store. If
  edits overlap, the file is left alone and a draft is saved in
  `~/.local/share/stratosync/merges/`.
- **diff**: unified diff from the cloud version to yours
- **cleanup**: walks `.stratosync-conflicts/` and drops siblings whose content
  is byte-equal to the canonical file (the common case after a transient
  false-positive). Has a stat-based fast path before the byte-compare and
  shows live per-entry progress. `--dry-run` reports what would be removed
  without modifying anything.

---

## Design: resolve now or later

**Status: the first step works since 0.15.0**, if you turn it on with
`on_conflict = "ask"`: conflicts wait, and `stratosync conflicts resolve`
settles them. The notification has buttons since 0.16.0, and there are reminders since 0.17.0.
The lists in the tray and dashboard don't exist yet; see
[Order of work](#order-of-work).

By default (`keep_both`) the remote version still takes the file's name, the
local version becomes a conflict copy, and the user is told afterwards.

### What the user sees

When a conflict is found, a notification offers the choice:

> **report.pdf was changed here and in the cloud**
> Yours: 1.2 MB, 2027-01-01 14:23. Cloud: 1.1 MB, 2027-01-01 14:20.
> [Keep mine] [Keep cloud] [Keep both]

- Closing the notification, not answering, and having no desktop session all
  mean "decide later": the conflict waits. Nothing is decided by a timeout.
  There is no button for it, because GNOME shows three at most.
- If the file was deleted in the cloud, the buttons are [Keep mine] and
  [Delete here too].
- While it waits, the file in the mount stays **the user's own version** and
  can be read and edited. Its name doesn't change.
- Waiting conflicts are listed in the tray, the dashboard and
  `stratosync conflicts`, and can be resolved from there at any time.
- Several conflicts give one notification ("12 files were changed here and in
  the cloud") with [One at a time] and [Keep both for all]. The other choices
  give up a version, so they are only offered per file. Closing one of the
  notifications that follow "One at a time" also leaves the remaining files.
- After a restart, waiting files are asked about again.
- Reminders: once a day (`conflict_reminder`) while anything is waiting, with one
  notification for each mount, about all its waiting files. Details
  [below](#notifications).

Text files that merge cleanly are still merged without asking when
`text_conflict_strategy = "merge"`.

```toml
[daemon.sync]
on_conflict = "ask"               # or "keep_both": today's behaviour
conflict_reminder = "24h"         # ask again this often; "0" turns reminders off
conflict_copy_max_size = "2 GiB"  # larger files get no safety copy; "0": none do
```

```
stratosync conflicts                              # list, oldest first
stratosync conflicts resolve PATH --keep mine|cloud|both
stratosync conflicts resolve --all --keep both
```

`keep-local` and `keep-remote` are shorthands for `--keep mine` and `--keep
cloud`. `merge` combines text versions. If edits overlap it doesn't touch the
file: it saves a draft with both versions and prints the commands to finish.
These also work on conflicts where both versions were kept: "mine" is then the
conflict copy.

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
separates it from the row of a conflict *copy*, which has none. Details are in
the tables `conflicts` and `expiring_copies`; see
[04-state-db.md](04-state-db.md#conflicts-and-expiring_copies-migration-0016).

A conflict belongs to a **name**, not to a file's inode. Many programs save by
deleting or renaming the old file and putting a new one in its place. So when a
waiting file disappears, its conflict is kept for 5 seconds without a file. A
new file with that name takes it over and waits in turn.

Every part of the daemon has to respect the waiting state:

| Part | Behaviour for a waiting file |
|------|------------------------------|
| Read | Serve the local version. |
| Write, truncate | Allowed. Status stays `conflict`; only the copy is refreshed. |
| Upload queue | Never upload to the original path. |
| Poller | Update `conflicts.remote_*` only. If the cloud now has the same bytes as the local file, close the conflict. |
| Deleted in the cloud | Keep the local file; record it as "deleted there". |
| Eviction, `cache clear` | Skip: this may be the newest version. |
| Rename | Keeps both: your version becomes a normal new file with the new name, and the cloud version comes back under the old one. |
| Delete | Counts as choosing "keep cloud", so the file comes back. See below. |
| Something else gets the name | Refused with "busy": a folder, or a file that isn't downloaded. |
| Replaced by a rename, as many programs save | An edit, not a delete. |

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
come back.

### Applying a choice

The daemon does this, on the IPC request `resolve`. The CLI only sends it.

| Choice | Steps |
|--------|-------|
| Keep mine | Upload with `if_match = remote_etag`, then delete the copy. |
| Keep cloud | Save your version in the version history if that is on, mark the file as outdated so the next open downloads the cloud version, then delete the copy. |
| Keep both | As "keep cloud", but leave the copy and give it its own row. This is today's result. If the copy is missing or out of date, upload it first, whatever its size, and stop if that fails. |

"Keep mine" becomes an ordinary upload. The conflict and its copy go when that
has arrived; if the cloud version changes before, the file waits again. "Keep
cloud" and "keep both" are refused while a program has the file open for
writing. If the file was deleted in the cloud, "keep cloud" deletes it here and
"keep both" does the same as "keep mine".

A file that was already waiting keeps waiting if you set `on_conflict` back to
`keep_both`.

### Notifications

`notify-send --action` (libnotify 0.7.10 or later) prints the chosen action
and waits until the notification is closed (`sync/notification.rs`). Older
versions and desktops without buttons show the same text, which names the CLI.
If there is no desktop yet, the daemon tries again after 30 seconds, then less
and less often, up to an hour.

Each mount has one open question at a time (`sync/questions.rs`), because GNOME
drops notifications when an app has more than three. The first one waits 3 to 9
seconds for more files. Files that come in while it is open are added by replacing
it, at most every 30 seconds, or come last when going through them one at a time.

A notification can be answered hours later, when it is no longer true:

- It is withdrawn when its files are settled in another way or the cloud version
  changes.
- An answer is carried out only for the same conflict and the same cloud version
  as shown. "Keep cloud" also requires that the file wasn't edited since. Otherwise
  nothing is changed, the user is told why, and asked again.

A reminder comes when any waiting file was last asked about, closed or answered
`conflict_reminder` ago (`conflicts.asked_at`), and then covers all of them. So
there is never more than one per period, and new conflicts don't put it off. It
replaces a notification that is still open. The time is the clock's, so a laptop that
was asleep reminds soon after it wakes up. Files whose answer is still being
carried out are left out.

When the service stops, its notification can stay on the screen. Its buttons then
do nothing.

### Order of work

1. ~~State table, rules above, IPC request, CLI `resolve`; opt-in through
   `on_conflict = "ask"`.~~ Done in 0.15.0.
2. ~~Notification buttons and grouping.~~ Done in 0.16.0. ~~Reminders
   (`conflict_reminder`).~~ Done in 0.17.0.
3. Tray and dashboard lists with the same four choices.
4. Make `ask` the default.

The `ask_*`, `merge_*` and `notification_*` scenarios in `tests/transfer-lab` test
what is done.
