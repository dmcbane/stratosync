# Google Drive changes made elsewhere never showed up

**Symptom:** Files added, changed, renamed or deleted on another device or in
the browser didn't show up on a Google mount. Nothing was logged above debug
level, and the poller looked healthy.

**Root cause:** Four faults hid each other.

1. Google sends only the parent's *id* with a change, so parents are looked
   up. The request asked for `name,parents`, but the struct also needs `id`,
   so parsing always failed. `if let Ok(Some(..))` dropped that error.
2. The path was complete once a parent equalled `"root"`. Google accepts that
   alias in requests but always replies with the real id.
3. A change without a path was skipped, yet the change token moved on.
4. A full listing would have repaired the index, but it was stopped after
   120 s. A drive with 280,000 items needs over nine minutes.

**Fix:** Any failure to place a change now fails the poll, so the token stays
and the change is asked for again. Migration 0013 marks every mount as due
for a full listing, which stays due until one succeeds.

**Lessons:** Test a provider's parser against its real replies. A skipped item
combined with an advancing token is data loss, never "skip and carry on".

**Follow-up (beta.25):** Two more faults showed up only on real accounts.

- The listing was still stopped, now as "stalled": rclone prints a folder only
  once it has read all of it, so silence is not a stall there.
- Once changes did arrive, a renamed folder could answer "No such file" for a
  while. A listing had found the new name first, then the change moved the old
  row there and deleted the listed one, but the kernel had cached its inode.
  Any change to rows made outside a FUSE callback must be passed on to the
  kernel (`KernelCache::forget`), never from inside a callback: it can block
  until that callback is answered.

**Follow-up (beta.26):** With the listing complete, applying it failed on
`UNIQUE constraint failed: parent_inode, name`. 186 rows sat in the folder
`Songs` but had paths under `songs`, from a rename by an older version that
didn't move the children's paths. Migration 0014 rebuilds such paths from the
tree. This only showed up by rehearsing the update on a copy of a real
database: old data holds states the current code can no longer create.

**Follow-up (beta.29):** The first full OneDrive listing that succeeded
(beta.28 leaves out the locked Personal Vault) replaced every item id with
rclone's `drive#item`, while the change feed says `item`. Nothing failed; rows
just stopped matching. Compare ids, not only paths, when checking a listing
against the change feed, for each provider.
