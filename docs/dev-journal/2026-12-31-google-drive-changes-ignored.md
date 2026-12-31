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
