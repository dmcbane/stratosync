//! Tests for the rclone transfer stall watchdog.
//!
//! Background: `RcloneBackend` used to wrap every rclone invocation —
//! including multi-gigabyte transfers — in a single fixed wall-clock
//! timeout (120 s). Any upload/download that couldn't finish in that
//! window was killed mid-stream, mapped to a retryable `Network` error,
//! and restarted from byte zero forever. A real 2.4 GB upload to Google
//! Drive failed 613 times in a row this way.
//!
//! The fix replaces the fixed wall-clock with a *stall* watchdog: a
//! transfer is only aborted when it makes no progress (no rclone stats
//! output) for `stall_timeout`. An actively-progressing transfer runs to
//! completion regardless of total size.
//!
//! These tests substitute a fake `rclone` shell script (via the explicit
//! `RcloneBackend::with_binary` constructor) so they exercise the real
//! `run_with_progress` path with no cloud, no FUSE, and no network.

mod common;

use std::time::Duration;

use common::write_fake_rclone;
use stratosync_core::{Backend, RcloneBackend, SyncError};

/// Run a download through the backend with a 1 s stall timeout, against
/// the given fake-rclone body. Returns the `download_with_progress`
/// result.
async fn run_download(script_body: &str) -> Result<(), SyncError> {
    let tmp = tempfile::tempdir().unwrap();
    let script = write_fake_rclone(tmp.path(), script_body);

    let be = RcloneBackend::with_binary("fake:/", &script)
        .with_stall_timeout(Duration::from_secs(1));

    let local = tmp.path().join("out.bin");
    let (tx, _rx) = tokio::sync::mpsc::channel::<u64>(8);
    let res = be.download_with_progress("remote/file", &local, tx).await;
    // Keep tmp alive until the call returns (script must remain on disk).
    drop(tmp);
    res
}

/// Regression: a transfer that keeps making progress for ~3 s — far
/// longer than the 1 s stall window — must SUCCEED. Under the old fixed
/// 1 s timeout this would be killed at 1 s; the stall watchdog resets the
/// deadline on every progress line, so it runs to completion.
#[tokio::test]
async fn progressing_transfer_outlives_stall_window() {
    // 15 stats lines, 0.2 s apart on stderr = ~3 s of steady progress.
    let body = r#"#!/usr/bin/env bash
for i in $(seq 1 15); do
  printf '{"level":"error","msg":"x","stats":{"bytes":%d,"totalBytes":15000}}\n' "$((i*1000))" >&2
  sleep 0.2
done
exit 0
"#;
    let res = run_download(body).await;
    assert!(res.is_ok(), "progressing transfer should succeed, got {res:?}");
}

/// A genuinely wedged transfer — one line then silence — must still be
/// aborted, mapped to a retryable `Network` error. (Never swallow: it
/// must surface as an error, not a false success.)
#[tokio::test]
async fn stalled_transfer_is_aborted() {
    let body = r#"#!/usr/bin/env bash
printf '{"level":"error","msg":"x","stats":{"bytes":0,"totalBytes":10000}}\n' >&2
sleep 5
exit 0
"#;
    let res = run_download(body).await;
    match res {
        Err(SyncError::Network(msg)) => {
            assert!(msg.contains("stall"), "expected a stall message, got {msg:?}");
        }
        other => panic!("expected Network(stall) error, got {other:?}"),
    }
}

/// rclone exit-code → `SyncError` mapping must be unchanged by the
/// watchdog: a fast non-zero exit (code 3 = directory not found) still
/// maps to `NotFound`, not a stall/timeout.
#[tokio::test]
async fn exit_code_mapping_preserved() {
    let body = r#"#!/usr/bin/env bash
echo "directory not found" >&2
exit 3
"#;
    let res = run_download(body).await;
    assert!(
        matches!(res, Err(SyncError::NotFound(_))),
        "exit 3 should map to NotFound, got {res:?}",
    );
}

/// Run `download_range` with a 1 s *wall-clock* timeout and a 1 s stall
/// window against the given fake-rclone body.
async fn run_range(script_body: &str) -> Result<Vec<u8>, SyncError> {
    let tmp = tempfile::tempdir().unwrap();
    let script = write_fake_rclone(tmp.path(), script_body);
    let mut be = RcloneBackend::with_binary("fake:/", &script)
        .with_stall_timeout(Duration::from_secs(1));
    be.timeout = Duration::from_secs(1);
    let res = be.download_range("remote/file", 0, 4).await;
    drop(tmp);
    res
}

/// Live failure: `rclone cat --offset/--count` (the range read FUSE uses
/// to serve the first bytes of an unhydrated file) ran under the fixed
/// metadata timeout. On a throttled OneDrive a 3 MB file's range read hit
/// it four times in a row ("range download failed … rclone timed out"),
/// stalling the reader. Range reads are transfers: a slow-but-alive one
/// must complete, and the bytes on stdout must come back intact.
#[tokio::test]
async fn progressing_range_download_outlives_wall_clock_timeout() {
    let body = r#"#!/usr/bin/env bash
for i in $(seq 1 15); do
  printf '{"level":"error","msg":"x","stats":{"bytes":%d,"totalBytes":4}}\n' "$i" >&2
  sleep 0.2
done
printf 'DATA'
exit 0
"#;
    let res = run_range(body).await;
    assert_eq!(res.ok().as_deref(), Some(&b"DATA"[..]),
        "a progressing range read must not be killed by the wall-clock timeout");
}

#[tokio::test]
async fn stalled_range_download_is_aborted() {
    let body = r#"#!/usr/bin/env bash
printf '{"level":"error","msg":"x","stats":{"bytes":0,"totalBytes":4}}\n' >&2
sleep 5
exit 0
"#;
    match run_range(body).await {
        Err(SyncError::Network(msg)) => assert!(msg.contains("stall"), "{msg:?}"),
        other => panic!("expected Network(stall), got {other:?}"),
    }
}

/// With `--stats=1s`, the last JSON log line before rclone exits is
/// usually a stats line. The error message must come from the real error
/// line — not surface as "read: not found: 0 B / 0 B, -, 0 B/s, ETA -".
#[tokio::test]
async fn error_message_ignores_trailing_stats_lines() {
    let body = r#"#!/usr/bin/env bash
printf '{"level":"error","msg":"error listing: directory not found"}\n' >&2
printf '{"level":"error","msg":"0 B / 0 B, -, 0 B/s, ETA -","stats":{"bytes":0,"totalBytes":0}}\n' >&2
exit 3
"#;
    match run_download(body).await {
        Err(SyncError::NotFound(msg)) => assert_eq!(msg, "error listing: directory not found"),
        other => panic!("expected NotFound with the real message, got {other:?}"),
    }
}

/// Real rclone with `--stats=1s` prints a stats line every second even
/// when nothing moves (observed live: `"bytes":0` lines from a stuck
/// read). Counting every stderr line as liveness meant the watchdog
/// could never fire. Unchanged byte counts are not progress.
#[tokio::test]
async fn stats_lines_without_byte_progress_are_a_stall() {
    let body = r#"#!/usr/bin/env bash
for i in $(seq 1 25); do
  printf '{"level":"error","msg":"x","stats":{"bytes":0,"totalBytes":10000}}\n' >&2
  sleep 0.2
done
exit 0
"#;
    match run_download(body).await {
        Err(SyncError::Network(msg)) => assert!(msg.contains("stall"), "{msg:?}"),
        other => panic!("expected Network(stall) for a transfer stuck at 0 bytes, got {other:?}"),
    }
}

/// After the last byte, rclone can wait a long time for the provider to
/// commit a large upload. That is not a stall — killing it restarts the
/// transfer from zero (the beta.16 613-retry loop).
#[tokio::test]
async fn finalizing_after_all_bytes_sent_is_not_a_stall() {
    let body = r#"#!/usr/bin/env bash
for i in $(seq 1 15); do
  printf '{"level":"error","msg":"x","stats":{"bytes":10000,"totalBytes":10000}}\n' >&2
  sleep 0.2
done
exit 0
"#;
    let res = run_download(body).await;
    assert!(res.is_ok(), "finalizing transfer must not be killed, got {res:?}");
}

/// rclone prints a folder only once it has read all of it, so listing a huge
/// one is silent for longer than any healthy transfer.
#[tokio::test]
async fn full_listing_may_be_silent_longer_than_a_transfer() {
    let tmp = tempfile::tempdir().unwrap();
    let script = write_fake_rclone(tmp.path(), "#!/usr/bin/env bash\nsleep 3\necho '[]'\n");
    let be = RcloneBackend::with_binary("fake:/", &script)
        .with_stall_timeout(Duration::from_secs(1));
    assert!(be.list_recursive("/").await.expect("not a stall").is_empty());
}

/// OneDrive's Personal Vault is locked for every program, whatever it is
/// called in the account's language. rclone then fails the whole listing.
#[tokio::test]
async fn full_listing_leaves_out_a_locked_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let script = write_fake_rclone(tmp.path(), r#"#!/usr/bin/env bash
vault='{"Path":"Tre[s]or","Name":"Tre[s]or","Size":-1,"ModTime":"2024-11-29T12:01:53Z","IsDir":true}'
file='{"Path":"a.txt","Name":"a.txt","Size":1,"ModTime":"2024-11-29T12:01:53Z","IsDir":false}'
case "$*" in
  *--recursive*'--exclude /Tre\[s\]or/**'*) echo "[$file]" ;;
  *--recursive*) echo "[$vault,$file"
    echo '{"level":"error","msg":"error listing: couldn'"'"'t list files: invalidRequest: invalidResourceId: ObjectHandle is Invalid","object":"Tre[s]or"}' >&2
    echo 'Failed to lsjson with 2 errors' >&2; exit 1 ;;
  *) echo "[$vault,$file]" ;;
esac
"#);
    let be = RcloneBackend::with_binary("fake:/", &script);
    let mut paths: Vec<_> = be.list_recursive("/").await.expect("the rest can be listed")
        .into_iter().map(|m| (m.path, m.is_dir)).collect();
    paths.sort();
    assert_eq!(paths, [("Tre[s]or".to_owned(), true), ("a.txt".to_owned(), false)]);
}

/// Any other folder that can't be listed must fail the listing: what is in
/// it would look deleted.
#[tokio::test]
async fn full_listing_fails_if_a_folder_cannot_be_read() {
    for line in [
        r#"{"level":"error","msg":"error listing: couldn't list files: 503 try later","object":"Docs"}"#,
        r#"{"level":"error","msg":"error listing: invalidResourceId: ObjectHandle is Invalid","object":"Docs/sub"}"#,
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let script = write_fake_rclone(tmp.path(), &format!(
            "#!/usr/bin/env bash\ncase \"$*\" in *--exclude*) echo '[]'; exit 0;; esac\necho '['\ncat >&2 <<'X'\n{line}\nX\nexit 1\n"));
        let be = RcloneBackend::with_binary("fake:/", &script);
        assert!(be.list_recursive("/").await.is_err(), "{line}");
    }
}

/// Changes are matched to rows by id, so a listing must give the same id as
/// the change feed. rclone puts the drive (OneDrive) or the target of a
/// shortcut (Google) in front of it.
#[tokio::test]
async fn listed_ids_are_those_of_the_change_feed() {
    let tmp = tempfile::tempdir().unwrap();
    let script = write_fake_rclone(tmp.path(), r#"#!/usr/bin/env bash
e() { printf '{"Path":"%s","Name":"%s","Size":1,"ModTime":"2024-11-29T12:01:53Z","IsDir":false,"ID":"%s"}' "$1" "$1" "$2"; }
echo "[$(e a 'D#D!s1'),$(e b 'target\tshortcut'),$(e c '1AbC_-d')]"
"#);
    let be = RcloneBackend::with_binary("fake:/", &script);
    let ids: Vec<_> = be.list_recursive("/").await.unwrap().into_iter().map(|m| m.item_id.unwrap()).collect();
    assert_eq!(ids, ["D!s1", "shortcut", "1AbC_-d"]);
}
