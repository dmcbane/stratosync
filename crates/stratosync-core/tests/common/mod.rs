//! Helpers shared by the integration tests that fake the `rclone` binary.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Write `body` as an executable fake-rclone script and return its path.
///
/// The file is written by a child process, never by this one. Tests run on
/// parallel threads and each spawns processes: if this process held the
/// script open for writing, a fork on another thread would inherit that
/// descriptor until its own exec, and running the script in that window
/// fails with ETXTBSY ("Text file busy").
pub fn write_fake_rclone(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("fake-rclone");
    let mut child = Command::new("sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn sh to write fake rclone");
    // `take` drops our end of the pipe after the write, so `cat` sees EOF.
    child.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "writing fake rclone failed: {status}");
    path
}
