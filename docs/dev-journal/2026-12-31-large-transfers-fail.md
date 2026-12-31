# 2026-12-31 — large transfers fail through stratosync but not rclone

## Symptom
Copying many 1-2 GB files through a mount routinely failed, while plain
rclone moved the same files fine. The journal showed failed reads, uploads
failing with "directory not found", and once:
`systemd-oomd killed 107 process(es) ... due to memory pressure`. After that
the service was running but its drives were gone.

## Root causes
There was no single bug. The ones that did the most damage:

1. **No limit on rclone processes.** One process per operation, 40-70 MB
   each, inside a 512 MB `MemoryHigh`. At that limit the kernel stalls the
   service rather than failing it, and systemd-oomd kills stalled services.
   The machine had plenty of free memory. This is the likely cause, not a
   proven one: a burst of 400 deletes on the old build hit the limit and
   stalled (16% over 10 s), but not the 50% that triggers a kill.
2. **Dead mounts.** After a kill the FUSE mount stays, answering `ENOTCONN`.
   `create_dir_all` on it reports `File exists`, and the mount thread gave up.
3. **Fire-and-forget cloud operations.** mkdir, delete and rename were
   spawned tasks racing the uploads. For example, saving by rename could
   upload the new file and *then* delete it.
4. **Temporary errors taken as permanent.** Google reports rate limits as
   HTTP 403, which matched the "permission denied" check.
5. **State overwritten without looking.** `set_uploaded` marked a file clean
   even if it was written during the upload; the poller replaced the etag of
   files being edited, which disabled conflict detection.

6. **Parent rows deleted before their children.** Foreign keys are on, so
   when another device deleted a folder with contents, every later poll
   failed with "FOREIGN KEY constraint failed". Found by review, not seen in
   the live log.

## Fix
- `RcloneBackend` has separate process limits for metadata and range reads.
- `sync/remote_ops.rs` records cloud operations and orders them against
  uploads by path.
- State changes are conditional updates (`claim_*`, `finish_*`,
  `release_*`), so whoever finishes late can't undo newer work.
- `sync/open_table.rs` tracks open files and locks content swaps.

## Lessons
- Reproduce with `tests/transfer-lab`. The old build failed 20 of the first
  24 scenarios; unit tests had passed throughout.
- Page cache is not the problem: 14 GB through a 512 MB limit stalled under
  1% (`memory_limits.py`). Hundreds of processes are.
- The lab uses a local folder. It can't show Google-specific behaviour such
  as listing delay or duplicate folder names, beyond the errors it injects.
- The lab polls by full listing, but Google Drive and OneDrive mounts poll by
  change token (`mode="delta"` in the log). That path is only covered by the
  unit tests in `sync/poller.rs`. Test changes there against a real account.
