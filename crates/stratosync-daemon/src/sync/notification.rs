//! Desktop notifications, with and without buttons, through `notify-send`.
//!
//! There may be no desktop: on servers, in CI, and before login.
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;

use tracing::debug;

/// A notification with buttons, as (id, label). GNOME shows three at most.
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub title:   String,
    pub body:    String,
    pub buttons: Vec<(&'static str, &'static str)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The id of the button.
    Button(String),
    /// Closed without an answer, or shown by a desktop without buttons.
    Closed,
    /// The user has not seen it.
    NotShown(String),
}

/// Shows a question until it is answered. Dropping the future withdraws it.
pub type Asker = Arc<dyn Fn(Question) -> Pin<Box<dyn Future<Output = Answer> + Send>> + Send + Sync>;

/// Send a desktop notification via `notify-send`.
pub fn send(title: &str, body: &str) {
    match std::process::Command::new("notify-send").args(plain_args(title, body)).status() {
        Ok(s) if s.success() => debug!("desktop notification sent: {title}"),
        Ok(s) => debug!("notify-send exited with {s}"),
        Err(e) => debug!("notify-send unavailable: {e}"),
    }
}

fn plain_args(title: &str, body: &str) -> Vec<String> {
    vec!["--urgency=normal".into(), "--icon=dialog-warning".into(), "--".into(), title.into(), escape(body)]
}

/// `notify-send` resolves backslashes in the body, and desktops read it as
/// markup. Neither applies to the title.
fn escape(body: &str) -> String {
    body.replace('\\', r"\\").replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A file name as part of a text: on one line, not endless, and without
/// characters that change how the rest is displayed.
pub fn clean(name: &str) -> String {
    const MAX: usize = 60;
    let odd = |c: char| c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let mut s: String = name.chars().take(MAX).map(|c| if odd(c) { '\u{fffd}' } else { c }).collect();
    if name.chars().nth(MAX).is_some() { s.push('…'); }
    s
}

/// The real thing, for `Asker`.
pub fn desktop() -> Asker { Arc::new(|q| Box::pin(ask("notify-send".into(), q))) }

async fn ask(program: std::ffi::OsString, q: Question) -> Answer {
    let mut args = vec!["--app-name=stratosync".to_owned(), "--icon=dialog-question".into(), "--expire-time=0".into()];
    args.extend(q.buttons.iter().map(|(id, label)| format!("--action={id}={label}")));
    args.extend(["--".into(), q.title.clone(), escape(&q.body)]);
    let out = match run(&program, &args).await { Ok(o) => o, Err(e) => return Answer::NotShown(e.to_string()) };
    let errors = String::from_utf8_lossy(&out.stderr);
    let answer = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if q.buttons.iter().any(|(id, _)| *id == answer) { return Answer::Button(answer); }
    if out.status.success() { return Answer::Closed; }
    // libnotify before 0.7.10 has no buttons.
    if errors.contains("Unknown option") {
        return match run(&program, &plain_args(&q.title, &q.body)).await {
            Ok(o) if o.status.success() => Answer::Closed,
            Ok(o)  => Answer::NotShown(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
            Err(e) => Answer::NotShown(e.to_string()),
        };
    }
    // A desktop without buttons shows the text, yet this counts as a failure.
    // Without any desktop the same message comes with another one.
    let other = errors.lines().any(|l| !l.trim().is_empty() && !l.contains("Actions are not supported"));
    if errors.contains("Actions are not supported") && !other { return Answer::Closed; }
    Answer::NotShown(format!("{}: {}", out.status, errors.trim()))
}

async fn run(program: &std::ffi::OsStr, args: &[String]) -> std::io::Result<std::process::Output> {
    /// Interrupted, `notify-send` takes the notification off the screen.
    struct Withdraw(Option<u32>);
    impl Drop for Withdraw {
        fn drop(&mut self) {
            // SAFETY: a plain system call. The process was not waited for yet, so the id is still its own.
            if let Some(pid) = self.0 { unsafe { libc::kill(pid as i32, libc::SIGINT); } }
        }
    }
    let mut command = tokio::process::Command::new(program);
    // SAFETY: only a system call that is allowed here. A daemon started in the
    // background of a script ignores this signal, and so would its children.
    unsafe { command.pre_exec(|| { libc::signal(libc::SIGINT, libc::SIG_DFL); Ok(()) }); }
    let child = command.args(args)
        .env("LC_ALL", "C.UTF-8") // its messages are read above
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let mut open = Withdraw(child.id());
    let out = child.wait_with_output().await;
    open.0 = None;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[test]
    fn send_does_not_panic_when_notify_send_missing() {
        // notify-send may or may not be available; either way, no panic.
        send("test title", "test body");
    }

    #[test]
    fn names_cannot_change_the_text_around_them() {
        assert_eq!(escape(r"<b>a\n&"), r"&lt;b&gt;a\\n&amp;");
        assert_eq!(clean("a\nb\u{1b}[1m\u{202e}txt"), "a\u{fffd}b\u{fffd}[1m\u{fffd}txt");
        assert_eq!(clean(&"é".repeat(300)).chars().count(), 61);
    }

    async fn with_script(script: &str) -> (Answer, String) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("fake");
        let text = format!("#!/bin/sh\necho \"$@\" >> {}/log\n{script}\n", dir.path().display());
        // Through a shell: a file just written can't always be run at once.
        std::fs::write(&program, text).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let q = Question { title: "-t".into(), body: "b".into(), buttons: vec![("mine", "Keep mine"), ("cloud", "Keep cloud")] };
        let mut answer = ask(program.clone().into(), q.clone()).await;
        for _ in 0..20 {
            if !matches!(&answer, Answer::NotShown(e) if e.contains("busy")) { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
            answer = ask(program.clone().into(), q.clone()).await;
        }
        (answer, std::fs::read_to_string(dir.path().join("log")).unwrap_or_default())
    }

    #[tokio::test]
    async fn answers_are_told_apart() {
        let none = "echo 'Actions are not supported by this notifications server. Displaying non-interactively.' >&2;";
        let (answer, log) = with_script("echo cloud").await;
        assert_eq!(answer, Answer::Button("cloud".into()));
        assert!(log.contains("--action=mine=Keep mine --action=cloud=Keep cloud -- -t b"), "{log}");
        assert_eq!(with_script("").await.0, Answer::Closed);
        assert_eq!(with_script("echo else").await.0, Answer::Closed);
        assert_eq!(with_script(&format!("{none} exit 1")).await.0, Answer::Closed);
        let (answer, _) = with_script(&format!("{none} echo 'GDBus.Error: ServiceUnknown' >&2; exit 1")).await;
        assert!(matches!(&answer, Answer::NotShown(e) if e.contains("ServiceUnknown")), "{answer:?}");
        // An old version: shown without buttons.
        let old = "case \"$*\" in *--action*) echo 'Unknown option --action=x' >&2; exit 1;; esac";
        let (answer, log) = with_script(old).await;
        assert_eq!((answer, log.lines().count()), (Answer::Closed, 2));
        let missing = ask("/no/such/program".into(), Question { title: "t".into(), body: "b".into(), buttons: vec![] }).await;
        assert!(matches!(missing, Answer::NotShown(_)));
    }

    #[tokio::test]
    async fn an_unfinished_question_is_withdrawn() {
        let dir = tempfile::tempdir().unwrap();
        let flag = |n: &str| dir.path().join(n);
        let script = format!("trap 'touch {}; exit' INT; touch {}; while :; do sleep 0.05; done",
            flag("closed").display(), flag("open").display());
        let args = ["-c".to_owned(), script];
        let task = tokio::spawn(async move { run("sh".as_ref(), &args).await });
        let until = async |n: &str| for _ in 0..200 {
            if flag(n).exists() { return; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        until("open").await;
        assert!(flag("open").exists() && !flag("closed").exists());
        task.abort();
        until("closed").await;
        assert!(flag("closed").exists());
    }
}
