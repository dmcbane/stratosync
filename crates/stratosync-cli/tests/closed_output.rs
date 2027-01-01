//! `stratosync ... | head` closes our output early. That must not stop a command.

use std::fs::OpenOptions;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Output, Stdio};

/// Prints several lines and needs neither a config nor the daemon.
fn completions(stdout: Stdio) -> Output {
    Command::new(env!("CARGO_BIN_EXE_stratosync"))
        .arg("completions")
        .stdout(stdout)
        .output()
        .unwrap()
}

#[test]
fn a_reader_that_went_away_is_no_error() {
    let (ours, reader) = UnixStream::pair().unwrap();
    drop(reader);
    let out = completions(OwnedFd::from(ours).into());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{}: {stderr}", out.status);
    assert_eq!(stderr, "");
}

#[test]
fn a_full_disk_is_still_an_error() {
    let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
    let out = completions(full.into());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("No space left on device"), "{stderr}");
}

#[test]
fn normal_output_is_complete() {
    let out = completions(Stdio::piped());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success());
    assert!(stdout.starts_with("Add one of the following"), "{stdout}");
    assert!(stdout.ends_with("source the config file.\n"), "{stdout}");
}
