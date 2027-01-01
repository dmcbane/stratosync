//! Asking about waiting conflicts with buttons in a notification.
//!
//! One notification at a time for each mount: desktops drop some if there are
//! many. Files that come in while one is open are added to it.
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use bytesize::ByteSize;
use stratosync_core::{ipc::Keep, state::Conflict};
use tokio::time::Instant;
use tracing::{info, warn};

use super::decisions::{Decisions, News};
use super::notification::{clean, Answer, Question};

/// Conflicts often come in groups; wait for the rest.
const GATHER: Duration = Duration::from_millis(if cfg!(test) { 150 } else { 3000 });
/// How long an open notification is left alone when more files come in. Uploads
/// find conflicts one after the other, and each replacement pops up again.
const LEAVE_OPEN: Duration = Duration::from_millis(if cfg!(test) { 1200 } else { 30_000 });
/// Pause if there is no desktop yet. Doubles up to an hour.
const NO_DESKTOP: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 30_000 });

const LATER: &str = "Nothing is overwritten until you choose. Close this to decide later";

/// What is being asked.
#[derive(Default)]
pub struct Questions {
    /// Not answered yet, as the user is or will be told about them.
    list:       Vec<Conflict>,
    /// How many of these, from the first on, the open notification is about.
    on_screen:  usize,
    open:       Option<Pin<Box<dyn Future<Output = Answer> + Send>>>,
    one_by_one: bool,
    /// How many it mentions, as in "also the other 3".
    announced:  usize,
    shown_at:   Option<Instant>,
    /// Show a new notification then.
    show_at:    Option<Instant>,
    /// Since when there are files the user doesn't know about.
    gathering:  Option<Instant>,
    no_desktop: Option<Duration>,
    /// Shown or answered just now.
    seen:       Vec<i64>,
}

/// The same conflict, not just a later one that got the same id.
fn same(a: &Conflict, b: &Conflict) -> bool { a.id == b.id && a.copy_path == b.copy_path }

fn same_cloud_version(a: &Conflict, b: &Conflict) -> bool {
    (&a.remote_etag, a.remote_size, a.remote_mtime, a.remote_gone) == (&b.remote_etag, b.remote_size, b.remote_mtime, b.remote_gone)
}

impl Questions {
    /// Never ends while nothing is open.
    pub async fn answered(&mut self) -> Answer {
        let Some(open) = &mut self.open else { return std::future::pending().await };
        let answer = open.await;
        self.open = None;
        answer
    }

    /// Show one soon, but give others the chance to join.
    fn gather(&mut self) {
        let now = Instant::now();
        let first = *self.gathering.get_or_insert(now);
        let mut at = (now + GATHER).min(first + GATHER * 3);
        if let (Some(_), Some(shown)) = (&self.open, self.shown_at) { at = at.max(shown + LEAVE_OPEN); }
        self.show_at = Some(at);
    }

    pub fn update(&mut self, d: &Decisions, news: &News) {
        let mut outdated = false;
        let (mut on_screen, mut announced) = (0, 0);
        let mut list = Vec::new();
        for (i, c) in std::mem::take(&mut self.list).into_iter().enumerate() {
            // Settled in another way, or gone. One without a file may be in the
            // middle of a save, so it still counts.
            let Some(now) = news.waiting.iter().find(|w| same(w, &c)) else { continue };
            if i < self.announced { announced += 1; }
            if i < self.on_screen {
                on_screen += 1;
                // Don't let the user answer something that is out of date.
                outdated |= !same_cloud_version(now, &c);
                list.push(c); // As shown: the answer is for that.
            } else { list.push(now.clone()); }
        }
        let finished = self.on_screen > 0 && on_screen == 0;
        (self.list, self.on_screen, self.announced) = (list, on_screen, announced);
        for c in &news.new {
            match self.list.iter().position(|old| same(old, c)) {
                Some(i) if i < self.on_screen => outdated = true,
                Some(_) => {}
                None => {
                    self.list.push(c.clone());
                    // While going through them, it simply comes last.
                    if !(self.one_by_one && self.open.is_some()) { self.gather(); }
                }
            }
        }
        if outdated {
            self.withdraw();
            for c in &mut self.list {
                if let Some(now) = news.waiting.iter().find(|w| same(w, c)) { *c = now.clone(); }
            }
            self.gather();
        }
        if finished { self.withdraw(); self.show_at = Some(Instant::now()); }
        if self.list.is_empty() {
            (self.show_at, self.gathering, self.one_by_one) = (None, None, false);
        }

        if self.show_at.is_some_and(|t| t <= Instant::now()) {
            self.withdraw();
            (self.show_at, self.gathering) = (None, None);
            self.shown_at = Some(Instant::now());
            self.announced = self.list.len();
            self.seen.extend(self.list.iter().map(|c| c.id));
            self.on_screen = if self.one_by_one { 1 } else { self.list.len() };
            let q = question(&self.list[..self.on_screen], self.list.len(), d);
            self.open = Some((d.ask)(q));
        }
    }

    /// To call after `update` and `take`: reminders count from now.
    pub async fn note_time(&mut self, d: &Decisions) {
        let seen = std::mem::take(&mut self.seen);
        if seen.is_empty() { return; }
        if let Err(e) = d.db.conflicts_seen(&seen).await { warn!("conflicts: the next reminder may come early: {e:#}"); }
    }

    fn withdraw(&mut self) { self.open = None; self.on_screen = 0; }

    pub fn take(&mut self, d: &Arc<Decisions>, answer: Answer) {
        let asked: Vec<_> = self.list.drain(..self.on_screen).collect();
        let also_announced = self.announced - self.on_screen;
        (self.on_screen, self.announced) = (0, 0);
        if !matches!(answer, Answer::NotShown(_)) {
            self.no_desktop = None;
            self.seen.extend(asked.iter().map(|c| c.id));
        }
        let keep = match &answer {
            Answer::Button(b) => match b.as_str() {
                "mine"  => Keep::Mine,
                "cloud" => Keep::Cloud,
                "both"  => Keep::Both,
                _ => {
                    self.list.splice(0..0, asked);
                    self.one_by_one = true;
                    self.show_at = Some(Instant::now());
                    return;
                }
            },
            Answer::Closed => {
                // While going through them one by one: leave the rest as well,
                // but not files that came in since.
                self.seen.extend(self.list.drain(..also_announced).map(|c| c.id));
                self.one_by_one = false;
                if !self.list.is_empty() { self.gather(); }
                return;
            }
            Answer::NotShown(why) => {
                let pause = self.no_desktop.map_or(NO_DESKTOP, |p| (p * 2).min(Duration::from_secs(3600)));
                if self.no_desktop.is_none() { info!("can't ask about conflicts on the desktop, will try again: {why}"); }
                self.no_desktop = Some(pause);
                self.list.splice(0..0, asked);
                self.show_at = Some(Instant::now() + pause);
                return;
            }
        };
        if !self.list.is_empty() {
            if self.one_by_one { self.show_at = Some(Instant::now()); } else { self.gather(); }
        }
        // Copying can take long; others must not wait for it.
        d.busy.lock().unwrap_or_else(|e| e.into_inner()).extend(asked.iter().map(|c| c.id));
        let d = Arc::clone(d);
        tokio::spawn(async move { d.carry_out(asked, keep).await });
    }
}

impl Decisions {
    async fn carry_out(&self, asked: Vec<Conflict>, keep: Keep) {
        let mut failed = Vec::new();
        for c in &asked {
            match self.answer(c, keep).await {
                Ok(done) => info!(path = %c.path, ?keep, "conflict answered: {done}"),
                Err(e) => {
                    warn!(path = %c.path, ?keep, "conflict not settled: {e:#}");
                    failed.push(format!("{e:#}"));
                    if let Err(e) = self.db.conflict_ask_again(c.id).await { warn!(path = %c.path, "{e:#}"); }
                }
            }
            self.busy.lock().unwrap_or_else(|e| e.into_inner()).remove(&c.id);
        }
        let Some(first) = failed.first() else { return };
        let title = if asked.len() == 1 { "stratosync: conflict not settled".to_owned() }
                    else { format!("stratosync: {} of {} conflicts not settled", failed.len(), asked.len()) };
        self.tell(title, first.clone()).await;
    }

    /// Carry out a choice made for what the user was shown, maybe long ago.
    pub(super) async fn answer(&self, asked: &Conflict, keep: Keep) -> Result<String> {
        let name = clean(&asked.name);
        let find = async || anyhow::Ok(self.db.conflicts(self.mount_id).await?.into_iter().find(|c| same(c, asked)));
        // Never go on to the copy that may be left: that is another question.
        let Some(c) = find().await? else { return Ok("already settled".into()) };
        if !self.ops.settled(&c.path, Duration::from_secs(10)).await? {
            bail!("An earlier change to '{name}' is still on its way to the cloud. Nothing was changed.");
        }
        let Some(c) = find().await? else { return Ok("already settled".into()) };
        let Some(inode) = c.inode else {
            bail!("'{name}' was just deleted or renamed. Nothing was changed.");
        };
        if !same_cloud_version(&c, asked) {
            bail!("'{name}' has changed in the cloud since you were asked. Nothing was changed.");
        }
        if keep == Keep::Cloud && c.edits != asked.edits {
            bail!("You have edited '{name}' since you were asked. Nothing was changed.");
        }
        self.resolve_waiting(inode, c, keep).await
    }
}

/// For files that have been waiting for a while, as in a reminder.
fn since(asked: &[Conflict]) -> String {
    let Some(first) = asked.iter().map(|c| c.detected_at).min() else { return String::new() };
    let Some(t) = chrono::DateTime::from_timestamp(first, 0).filter(|t| chrono::Utc::now() - t > chrono::TimeDelta::hours(1))
        else { return String::new() };
    format!("\n{} since {}", if asked.len() > 1 { "The oldest is waiting" } else { "Waiting" },
        t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M"))
}

/// About the files in `asked`, of `total` that are to be asked about.
pub fn question(asked: &[Conflict], total: usize, d: &Decisions) -> Question {
    let gone = |c: &Conflict| if c.remote_gone { "changed here and deleted in the cloud" } else { "changed here and in the cloud" };
    let folder = |c: &Conflict| match c.path.trim_start_matches('/').rsplit_once('/') {
        Some((dir, _)) => format!("{} on {}", clean(dir), clean(&d.name)),
        None           => clean(&d.name),
    };
    if let [c] = asked {
        let time = |t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M");
        let changed = c.cache_path.as_ref().and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        let mut body = format!("Yours: {}", ByteSize(c.local_size));
        if let Some(t) = changed { body += &format!(", {}", time(t)); }
        if !c.remote_gone { body += &format!("\nCloud: {}, {}", ByteSize(c.remote_size), time(c.remote_mtime)); }
        body += &format!("\nIn {}{}", folder(c), since(asked));
        if c.local_size > d.sync_config.conflict_copy_max_size_bytes() {
            body += "\nYour version is only on this computer: it is too large for a safety copy.";
        }
        body += &format!("\n{LATER}{}. In a terminal: stratosync conflicts",
            if total > 1 { format!(", also the other {}", total - 1) } else { String::new() });
        let buttons = if c.remote_gone { vec![("mine", "Keep mine"), ("cloud", "Delete here too")] }
                      else { vec![("mine", "Keep mine"), ("cloud", "Keep cloud"), ("both", "Keep both")] };
        return Question { title: format!("{} was {}", clean(&c.name), gone(c)), body, buttons };
    }
    let mut names: Vec<_> = asked.iter().take(3).map(|c| clean(&c.name)).collect();
    if asked.len() > 3 { names.push(format!("and {} more", asked.len() - 3)); }
    Question {
        title: format!("{} files were changed here and in the cloud", asked.len()),
        body: format!("{}\nOn {}{}\n{LATER}. In a terminal: stratosync conflicts", names.join(", "), clean(&d.name), since(asked)),
        buttons: vec![("each", "One at a time"), ("both", "Keep both for all")],
    }
}

#[cfg(test)]
mod tests {
    use super::super::decisions::{tests::{env, env_with, Env}, Progress};
    use super::*;
    use stratosync_core::types::Inode;

    impl Env {
        async fn conflict(&self, i: Inode) -> Option<Conflict> { self.d.db.conflict_of(i).await.unwrap() }
        fn start(&self) -> tokio::task::JoinHandle<()> { tokio::spawn(Arc::clone(&self.d).run()) }
        /// The `n`th question since the start, once it is there.
        async fn question(&self, n: usize) -> Question {
            for _ in 0..300 {
                if let Some((q, _)) = self.screen.lock().unwrap().get(n) { return q.clone(); }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("no question {n}; so far: {:?}", self.screen.lock().unwrap());
        }
        /// Answers the last question.
        fn press(&self, answer: Answer) {
            let tx = std::mem::replace(&mut self.screen.lock().unwrap().last_mut().unwrap().1, tokio::sync::oneshot::channel().0);
            tx.send(answer).expect("the question was withdrawn");
        }
        fn button(&self, b: &str) { self.press(Answer::Button(b.into())) }
        fn withdrawn(&self, n: usize) -> bool { self.screen.lock().unwrap()[n].1.is_closed() }
        async fn eventually(&self, what: &str, ok: impl AsyncFn(&Env) -> bool) {
            for _ in 0..300 {
                if ok(self).await { return; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never happened: {what}");
        }
        async fn no_more_than(&self, n: usize) {
            tokio::time::sleep(GATHER * 3).await;
            assert_eq!(self.screen.lock().unwrap().len(), n);
        }
    }

    #[tokio::test]
    async fn a_late_click_changes_nothing_that_was_not_shown() {
        // Both were kept: "cloud" must not remove the only copy of "mine".
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        let asked = e.conflict(f).await.unwrap();
        e.d.resolve("a.txt", Keep::Both, None).await.unwrap();
        for keep in [Keep::Cloud, Keep::Mine] { assert_eq!(e.d.answer(&asked, keep).await.unwrap(), "already settled"); }
        assert_eq!((e.cloud(&asked.copy_path).await.unwrap(), e.cloud("a.txt").await.unwrap()), (b"mine".to_vec(), b"theirs!".to_vec()));

        // Deleted in the cloud since: "cloud" must not delete the file here.
        let f = e.waiting("b.txt").await;
        let asked = e.conflict(f).await.unwrap();
        e.d.db.set_conflict_remote(asked.id, None).await.unwrap();
        let err = e.d.answer(&asked, Keep::Cloud).await.unwrap_err().to_string();
        assert!(err.contains("changed in the cloud since"), "{err}");
        assert_eq!(std::fs::read(e.dir.path().join("b.txt")).unwrap(), b"mine");

        // Edited since: "cloud" would drop an edit that was not shown.
        let f = e.waiting("c.txt").await;
        let asked = e.conflict(f).await.unwrap();
        e.edit(f, b"mine, edited").await;
        let err = e.d.answer(&asked, Keep::Cloud).await.unwrap_err().to_string();
        assert!(err.contains("You have edited"), "{err}");
        // A later conflict can have the id of an earlier one.
        let earlier = Conflict { copy_path: "copies/earlier".into(), ..asked.clone() };
        assert_eq!(e.d.answer(&earlier, Keep::Mine).await.unwrap(), "already settled");
        assert!(e.conflict(f).await.is_some());
        e.d.answer(&asked, Keep::Mine).await.unwrap();
        e.until(async |e| e.cloud("c.txt").await.unwrap() == b"mine, edited").await;
    }

    #[tokio::test]
    async fn several_files_give_one_question_then_one_at_a_time() {
        let mut e = env().await;
        let mut files = Vec::new();
        for n in ["a", "b", "c", "d"] { files.push(e.waiting(n).await); }
        e.start();
        let q = e.question(0).await;
        assert!(q.title.starts_with("4 files") && q.body.contains("a, b, c, and 1 more") && q.buttons.len() == 2, "{q:?}");
        e.button("each");
        let q = e.question(1).await;
        assert!(q.title.starts_with("a was changed here and in the cloud") && q.body.contains("also the other 3"), "{q:?}");
        assert!(q.body.contains("Yours: 4 B") && q.body.contains("Cloud: 7 B") && q.body.contains("In drive"), "{q:?}");
        e.button("mine");
        assert!(e.question(2).await.title.starts_with("b "));
        e.eventually("a uploaded", async |e| e.cloud("a").await.unwrap() == b"mine").await;
        // Settled in a terminal while the question is open.
        e.d.resolve("b", Keep::Cloud, None).await.unwrap();
        assert!(e.question(3).await.title.starts_with("c "));
        assert!(e.withdrawn(2));
        // Later: that one, and the rest.
        e.press(Answer::Closed);
        e.no_more_than(4).await;
        for f in &files[2..] { assert!(e.conflict(*f).await.is_some()); }
        for n in ["c", "d"] { assert_eq!(e.cloud(n).await.unwrap(), b"theirs!"); }
    }

    #[tokio::test]
    async fn keep_both_for_all_takes_the_files_it_was_about() {
        let mut e = env().await;
        for n in ["a", "b"] { e.waiting(n).await; }
        e.start();
        e.question(0).await;
        e.button("both");
        e.eventually("settled", async |e| e.d.db.conflicts(e.d.mount_id).await.unwrap().is_empty()).await;
        for n in ["a", "b"] { assert_eq!(e.cloud(n).await.unwrap(), b"theirs!"); }
        assert_eq!(e.mock.paths().iter().filter(|p| p.starts_with(".stratosync-conflicts/")).count(), 2);
        e.no_more_than(1).await;
    }

    #[tokio::test]
    async fn an_outdated_or_refused_question_is_asked_anew() {
        let mut e = env().await;
        let f = e.waiting("a.txt").await;
        let run = e.start();
        // No desktop yet.
        assert_eq!(e.question(0).await.buttons.len(), 3);
        e.press(Answer::NotShown("no desktop".into()));
        e.question(1).await;
        // Another file joins.
        let g = e.waiting("b.txt").await;
        // `waiting` may have noticed it before the loop did.
        e.d.db.conflict_ask_again(e.conflict(g).await.unwrap().id).await.unwrap();
        assert!(e.question(2).await.title.starts_with("2 files"));
        assert!(e.withdrawn(1));
        e.d.resolve("b.txt", Keep::Cloud, None).await.unwrap();
        assert!(e.conflict(g).await.is_none());
        // The cloud version changes: the old question goes.
        let id = e.conflict(f).await.unwrap().id;
        e.d.db.set_conflict_remote(id, None).await.unwrap();
        let q = e.question(3).await;
        assert!(e.withdrawn(2));
        assert!(q.title.contains("deleted in the cloud") && q.buttons[1] == ("cloud", "Delete here too") && q.buttons.len() == 2, "{q:?}");
        // In fact it is still there, so this is refused.
        e.button("cloud");
        let q = e.question(4).await;
        assert!(q.title.contains("changed here and in the cloud"), "{q:?}");
        assert_eq!(std::fs::read(e.dir.path().join("a.txt")).unwrap(), b"mine");
        e.press(Answer::Closed);
        e.no_more_than(5).await;
        // After a restart.
        run.abort();
        e.start();
        e.question(5).await;
        e.button("cloud");
        e.eventually("settled", async |e| e.conflict(f).await.is_none()).await;
    }

    /// Programs save by deleting and creating, too.
    #[tokio::test]
    async fn a_save_does_not_cancel_the_question() {
        let mut e = env().await;
        e.waiting("a.txt").await;
        e.start();
        e.question(0).await;
        e.unlink("a.txt").await;
        tokio::time::sleep(GATHER).await;
        let f = e.create("a.txt", b"saved").await;
        tokio::time::sleep(GATHER).await;
        assert!(!e.withdrawn(0));
        e.button("mine");
        e.eventually("uploaded", async |e| e.cloud("a.txt").await.unwrap() == b"saved").await;
        assert!(e.conflict(f).await.is_none());
        // Really deleted: nothing to ask any more.
        let g = e.waiting("b.txt").await;
        e.d.db.conflict_ask_again(e.conflict(g).await.unwrap().id).await.unwrap();
        e.question(1).await;
        e.unlink("b.txt").await;
        e.age_detached().await;
        e.eventually("withdrawn", async |e| e.withdrawn(1)).await;
    }

    #[tokio::test]
    async fn closing_covers_only_what_was_announced() {
        let mut e = env().await;
        for n in ["a", "b"] { e.waiting(n).await; }
        e.start();
        e.question(0).await;
        e.button("each");
        assert!(e.question(1).await.body.contains("also the other 1"));
        let c = e.waiting("c").await;
        e.d.db.conflict_ask_again(e.conflict(c).await.unwrap().id).await.unwrap();
        tokio::time::sleep(GATHER * 2).await;
        assert!(!e.withdrawn(1), "going through them must not be interrupted");
        e.press(Answer::Closed);
        let q = e.question(2).await;
        assert!(q.title.starts_with("c ") && !q.body.contains("also"), "{q:?}");
        e.press(Answer::Closed);
        e.no_more_than(3).await;
    }

    /// Uploads find conflicts one after the other.
    #[tokio::test]
    async fn a_slow_burst_does_not_pop_up_again_and_again() {
        let mut e = env().await;
        let mut ids = Vec::new();
        for i in 0..12 { let f = e.waiting(&format!("f{i}")).await; ids.push(e.conflict(f).await.unwrap().id); }
        for id in &ids { e.d.db.conflict_asked(*id).await.unwrap(); }
        let (d, mut progress, mut q) = (Arc::clone(&e.d), Progress::default(), Questions::default());
        // One every two thirds of the time we wait for more.
        for id in &ids {
            d.db.conflict_ask_again(*id).await.unwrap();
            for _ in 0..4 {
                let news = d.round(&mut progress).await.unwrap();
                q.update(&d, &news);
                tokio::time::sleep(GATHER / 6).await;
            }
        }
        let shown = e.screen.lock().unwrap().len();
        assert!((1..=2).contains(&shown), "{shown} notifications");
        for _ in 0..40 {
            let news = d.round(&mut progress).await.unwrap();
            q.update(&d, &news);
            tokio::time::sleep(GATHER / 6).await;
        }
        assert!(e.screen.lock().unwrap().last().unwrap().0.title.starts_with("12 files"));
        // Seen and recorded by a refused command in a terminal.
        let n = e.screen.lock().unwrap().len();
        d.db.set_conflict_remote(ids[0], None).await.unwrap();
        d.db.conflict_asked(ids[0]).await.unwrap();
        let news = d.round(&mut progress).await.unwrap();
        q.update(&d, &news);
        assert!(e.withdrawn(n - 1));
    }

    #[tokio::test]
    async fn one_reminder_for_everything_that_waits() {
        let mut e = env().await;
        let (a, b) = (e.waiting("a").await, e.waiting("b").await);
        e.start();
        e.question(0).await;
        e.press(Answer::Closed);
        e.no_more_than(1).await;
        e.asked_hours_ago(a, 23).await;
        e.no_more_than(1).await;
        e.asked_hours_ago(a, 25).await;
        e.d.db.raw_conn().await.execute("UPDATE conflicts SET detected_at=1000000000", []).unwrap();
        let q = e.question(1).await;
        assert!(q.title.starts_with("2 files") && q.body.contains("aiting since 2001-09-0"), "{q:?}");
        // Nobody reacts for a day: shown again, in place of the old one.
        e.asked_hours_ago(b, 25).await;
        e.question(2).await;
        assert!(e.withdrawn(1) && !e.withdrawn(2));
        e.press(Answer::Closed);
        e.no_more_than(3).await;
        // A wrong clock must not silence it for years.
        e.asked_hours_ago(a, -1000).await;
        e.question(3).await;
        e.button("both");
        e.eventually("settled", async |e| e.conflict(a).await.is_none() && e.conflict(b).await.is_none()).await;
        e.no_more_than(4).await;
    }

    #[tokio::test]
    async fn the_time_counts_from_the_answer() {
        let mut e = env().await;
        let (a, b) = (e.waiting("a").await, e.waiting("b").await);
        let hours = async |e: &Env, i| e.conflict(i).await.unwrap().asked_at.map(|t| (chrono::Utc::now().timestamp() - t) / 3600);
        let run = e.start();
        e.question(0).await;
        e.button("each");
        e.question(1).await;
        // Left open for 23 hours, then closed. That covers the other one too.
        for i in [a, b] { e.asked_hours_ago(i, 23).await; }
        e.press(Answer::Closed);
        e.eventually("counted anew", async |e| hours(e, a).await == Some(0) && hours(e, b).await == Some(0)).await;
        run.abort();
        // Closed just when news came in: that must still be told.
        let (d, mut progress, mut q) = (Arc::clone(&e.d), Progress::default(), Questions::default());
        d.db.ask_again(d.mount_id).await.unwrap();
        q.update(&d, &d.round(&mut progress).await.unwrap());
        tokio::time::sleep(GATHER * 2).await;
        for i in [a, b] { e.asked_hours_ago(i, 23).await; }
        q.update(&d, &d.round(&mut progress).await.unwrap());
        q.note_time(&d).await;
        assert_eq!(hours(&e, a).await, Some(0), "it has only been shown now");
        e.d.db.set_conflict_remote(e.conflict(a).await.unwrap().id, None).await.unwrap();
        q.take(&d, Answer::Closed);
        q.note_time(&d).await;
        assert_eq!((hours(&e, a).await, hours(&e, b).await), (None, Some(0)));
    }

    #[tokio::test]
    async fn no_reminder_while_an_answer_is_carried_out_or_if_turned_off() {
        let mut e = env().await;
        let (a, b) = (e.waiting("a").await, e.waiting("b").await);
        let (d, mut p) = (Arc::clone(&e.d), Progress::default());
        e.asked_hours_ago(a, 25).await;
        let id = e.conflict(a).await.unwrap().id;
        d.busy.lock().unwrap().insert(id);
        assert!(d.round(&mut p).await.unwrap().new.is_empty());
        // About the other one only.
        e.asked_hours_ago(b, 25).await;
        let new = d.round(&mut p).await.unwrap().new;
        assert_eq!(new.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["b"]);
        // News are always told.
        d.db.conflict_ask_again(id).await.unwrap();
        assert_eq!(d.round(&mut p).await.unwrap().new.len(), 1);
        // The set is emptied again, also after a failure.
        d.busy.lock().unwrap().clear();
        let mut q = Questions::default();
        for i in [a, b] { d.db.conflict_ask_again(e.conflict(i).await.unwrap().id).await.unwrap(); }
        q.update(&d, &d.round(&mut p).await.unwrap());
        tokio::time::sleep(GATHER * 2).await;
        q.update(&d, &d.round(&mut p).await.unwrap());
        d.open.opened(a, true);
        q.take(&d, Answer::Button("both".into()));
        assert_eq!(d.busy.lock().unwrap().len(), 2);
        e.eventually("finished", async |e| e.d.busy.lock().unwrap().is_empty()).await;
        assert!(e.conflict(a).await.is_some() && e.conflict(b).await.is_none());

        let mut e = env_with(|c| c.conflict_reminder = "0".into()).await;
        let f = e.waiting("f").await;
        e.start();
        e.question(0).await;
        e.press(Answer::Closed);
        e.asked_hours_ago(f, 1000).await;
        e.no_more_than(1).await;
    }
}
