# `conflicts keep-local` deleted the user's version

**Symptom**: after a conflict, `stratosync conflicts keep-local FILE` (also in the
file manager menus) left the cloud version in place, and the user's version was
gone. `merge` "merged" the cloud version with itself, with the same result.

**Root cause**: both commands took the file's local cache for the user's version.
But when both versions are kept, the cloud version takes the file's name, and the
user's version is only in the `.conflict.` copy, which the commands then deleted.

**Fix**: the daemon carries out these choices (`sync/decisions.rs`), and "mine" is
the copy if there is one. `StateDb::conflict_pair` finds file and copy from either.

**Remember**: a row with status `conflict` means two different things. Without a
`cache_path` it is a conflict copy. With one it is a file waiting for a decision
(`on_conflict = "ask"`), and its cloud path holds someone else's version. Code that
cleans up "conflict rows" must tell them apart, or it deletes that version.

The unit tests missed this because they set up the file's cache by hand with the
content they expected. The lab scenario `merge_takes_both_versions` provokes a real
conflict; 0.14.0 fails it.
