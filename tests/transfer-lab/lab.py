#!/usr/bin/env python3
"""Transfer lab: end-to-end reliability tests for stratosync file transfers.

Runs a real stratosyncd on a real FUSE mount against a local folder that
stands in for the cloud. Every scenario gets its own daemon, config, state
DB, cache, mount and "cloud", so nothing here touches a live daemon or a
real account. Needs /dev/fuse, fusermount3 and rclone.

  lab.py --daemon target/release/stratosyncd [-j 6] [scenario ...]
"""
import argparse, concurrent.futures as cf, hashlib, json, os, random, shutil, signal
import sqlite3, subprocess, sys, threading, time, traceback
from pathlib import Path

HERE = Path(__file__).resolve().parent
MB = 1 << 20
SCENARIOS = {}


def scenario(fn):
    SCENARIOS[fn.__name__] = fn
    return fn


def sha(data): return hashlib.sha256(data).hexdigest()


def blob(seed, size):
    """Deterministic, incompressible content."""
    return hashlib.shake_128(str(seed).encode()).digest(size)


class Failed(AssertionError): pass


def check(ok, msg):
    if not ok: raise Failed(msg)


class Lab:
    def __init__(self, name, daemon, root, poll="2s", quota="2 GiB", sync=""):
        self.name, self.daemon_bin = name, daemon
        self.dir = root / name
        self.mnt, self.remote, self.ctl = (self.dir / d for d in ("mnt", "remote", "ctl"))
        for d in (self.mnt, self.remote, self.ctl): d.mkdir(parents=True)
        # Unique mount name: the DB and cache are named after it.
        self.mount = f"xferlab-{name}"
        (self.dir / "rclone.conf").write_text(f"[lab]\ntype = alias\nremote = {self.remote}\n")
        (self.dir / "config.toml").write_text(f"""
[daemon]
log_level = "debug"
socket = "{self.dir}/s.sock"
[daemon.sync]
{sync}
[[mount]]
name = "{self.mount}"
remote = "lab:/"
mount_path = "{self.mnt}"
cache_quota = "{quota}"
poll_interval = "{poll}"
""")
        self.proc, self.stop_sampler, self.facts = None, threading.Event(), {}
        self.peak_procs, self.overlaps = 0, set()

    # ── daemon ──
    def env(self):
        return dict(os.environ, LAB=str(self.dir), REAL_RCLONE=shutil.which("rclone"),
                    STRATOSYNC_RCLONE=str(HERE / "fake-cloud-rclone"),
                    STRATOSYNC_CONFIG=str(self.dir / "config.toml"),
                    RCLONE_CONFIG=str(self.dir / "rclone.conf"),
                    XDG_DATA_HOME=str(self.dir / "data"), XDG_CACHE_HOME=str(self.dir / "cache"),
                    RUST_LOG="stratosync=debug,stratosyncd=debug,stratosync_core=debug",
                    NO_COLOR="1", DBUS_SESSION_BUS_ADDRESS="disabled:")

    def start(self):
        log = open(self.dir / "daemon.log", "a")
        self.proc = subprocess.Popen([self.daemon_bin], env=self.env(), stdout=log, stderr=log,
                                     start_new_session=True)
        if not self.sampler_running():
            self.sampler = threading.Thread(target=self.sample, daemon=True); self.sampler.start()
        self.wait(self.mounted, 15, "mount did not come up")
        return self

    def sampler_running(self): return getattr(self, "sampler", None) and self.sampler.is_alive()

    def mounted(self):
        """True only if the mount is present AND answers."""
        if f" {self.mnt} fuse" not in Path("/proc/mounts").read_text(): return False
        return subprocess.run(["stat", "-f", str(self.mnt)], capture_output=True, timeout=10).returncode == 0

    def sample(self):
        """Track live rclone children, and two uploads to one path at once."""
        while not self.stop_sampler.wait(0.05):
            uploads, n = [], 0
            for t in Path(f"/proc/{self.proc.pid}/task").glob("*/children"):
                try: kids = t.read_text().split()
                except OSError: continue
                for k in kids:
                    try: argv = Path(f"/proc/{k}/cmdline").read_bytes().decode().split("\0")
                    except OSError: continue
                    if not any("rclone" in a for a in argv[:2]): continue
                    n += 1
                    if "copyto" in argv:
                        dest = argv[argv.index("copyto") + 2]
                        if dest.startswith("lab:"): uploads.append(dest)
            self.peak_procs = max(self.peak_procs, n)
            self.overlaps |= {d for d in uploads if uploads.count(d) > 1}

    def cleanup(self):
        self.stop_sampler.set()
        if self.proc and self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGKILL); self.proc.wait()
        subprocess.run(["fusermount3", "-uz", str(self.mnt)], capture_output=True)

    # ── cloud controls ──
    def set(self, key, value): (self.ctl / key).write_text(f"{value}\n")
    def unset(self, key): (self.ctl / key).unlink()
    def fail(self, op, count, code, match, msg): self.set(f"fail.{op}", f"{count}|{code}|{match}|{msg}")

    def seed(self, path, data):
        p = self.remote / path; p.parent.mkdir(parents=True, exist_ok=True); p.write_bytes(data)

    def calls(self, op, match=""):
        f = self.dir / "rclone.log"
        rows = [l.split("\t", 2)[2].rstrip() for l in f.read_text().splitlines()] if f.exists() else []
        return [r for r in rows if r.startswith(op + " ") and match in r]

    def uploads(self, path): return [c for c in self.calls("copyto") if f" lab:/{path} --checksum" in c]

    # ── waiting and checking ──
    def wait(self, cond, timeout, msg):
        end = time.time() + timeout
        while time.time() < end:
            if cond(): return
            time.sleep(0.1)
        raise Failed(f"{msg} (after {timeout}s)")

    def rows(self):
        db = self.dir / "data/stratosync" / f"{self.mount}.db"
        c = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=5)
        try: return {p: s for p, s in c.execute("select remote_path,status from file_index where kind='file'")}
        finally: c.close()

    def remote_is(self, path, data):
        try: return (self.remote / path).read_bytes() == data
        except OSError: return False

    def expect_remote(self, path, data, timeout=40):
        try: self.wait(lambda: self.remote_is(path, data), timeout, "")
        except Failed:
            p = self.remote / path
            what = "missing" if not p.exists() else f"wrong content ({p.stat().st_size} of {len(data)} bytes)"
            raise Failed(f"cloud copy of {path} is {what} after {timeout}s; daemon says {self.rows().get(path)!r}")

    def settle(self, timeout=40):
        """Wait until nothing is waiting to upload and no transfer runs."""
        def idle():
            busy = [s for s in self.rows().values() if s in ("dirty", "uploading", "hydrating")]
            return not busy
        self.wait(idle, timeout, "uploads never finished"); time.sleep(1)

    def cp(self, src, dst, timeout=60):
        r = subprocess.run(["cp", str(src), str(dst)], capture_output=True, text=True, timeout=timeout)
        check(r.returncode == 0, f"cp failed: {r.stderr.strip()}")


# ── Copying to the cloud ─────────────────────────────────────────────────────

@scenario
def copy_in_many(lab):
    """12 files copied in at once all arrive intact."""
    lab.set("bwlimit", "30M"); lab.start()
    src = lab.dir / "src"; src.mkdir()
    files = {f"f{i}.bin": blob(i, 8 * MB) for i in range(12)}
    for n, d in files.items(): (src / n).write_bytes(d)
    with cf.ThreadPoolExecutor(4) as ex: list(ex.map(lambda n: lab.cp(src / n, lab.mnt / n), files))
    for n, d in files.items(): lab.expect_remote(n, d, 60)


def _upload_survives(lab, op, code, msg, match="a.bin", count=1):
    lab.start(); d = blob("a", 2 * MB)
    lab.fail(op, count, code, match, msg)
    (lab.mnt / "a.bin").write_bytes(d)
    lab.expect_remote("a.bin", d, 40); lab.settle(20)


@scenario
def upload_retries_rate_limit(lab):
    """Google's 403 rate limit is temporary: the upload is retried."""
    _upload_survives(lab, "copyto", 1, "googleapi: Error 403: User Rate Limit Exceeded, userRateLimitExceeded")


@scenario
def upload_retries_connection_reset(lab):
    """A dropped connection is temporary."""
    _upload_survives(lab, "copyto", 1, "read tcp 10.0.0.1:443: read: connection reset by peer")


@scenario
def upload_retries_server_error(lab):
    """A 5xx is temporary."""
    _upload_survives(lab, "copyto", 1, "googleapi: Error 503: Backend Error, backendError")


@scenario
def upload_retries_unexpected_eof(lab):
    _upload_survives(lab, "copyto", 1, "unexpected EOF")


@scenario
def upload_retries_parent_not_found(lab):
    """The folder was only just created and the cloud can't see it yet."""
    _upload_survives(lab, "copyto", 3, "Attempt 3/3 failed with 1 errors and: directory not found")


@scenario
def upload_survives_stat_failure(lab):
    """The upload worked but the check after it said 'not found'."""
    _upload_survives(lab, "lsjson", 3, "error listing: directory not found", match="a.bin")


@scenario
def slow_writer(lab):
    """A program that writes with pauses: upload the finished file once."""
    lab.start(); parts = [blob(i, 2 * MB) for i in range(4)]
    with open(lab.mnt / "slow.bin", "wb", buffering=0) as f:
        for p in parts: f.write(p); time.sleep(3)
    lab.expect_remote("slow.bin", b"".join(parts)); lab.settle()
    n = len(lab.uploads("slow.bin")); lab.facts["uploads"] = n
    check(n == 1, f"uploaded {n} times while still being written")


# ── Changing a file while it uploads ─────────────────────────────────────────

def _start_slow_upload(lab, name, size=24 * MB, bw="4M"):
    lab.set("bwlimit", bw); lab.start(); d = blob(name, size)
    (lab.mnt / name).write_bytes(d)
    lab.wait(lambda: lab.uploads(name), 20, "upload never started"); time.sleep(1.5)
    return d


@scenario
def write_during_upload(lab):
    """Appending mid-upload: the final version wins, with no overlap."""
    d = _start_slow_upload(lab, "a.bin"); extra = blob("x", MB)
    with open(lab.mnt / "a.bin", "ab") as f: f.write(extra)
    lab.expect_remote("a.bin", d + extra, 60); lab.settle()
    check(not lab.overlaps, f"two uploads of the same file ran at once: {lab.overlaps}")


@scenario
def rename_during_upload(lab):
    """Renaming mid-upload: only the new name exists, with full content."""
    d = _start_slow_upload(lab, "old.bin")
    os.rename(lab.mnt / "old.bin", lab.mnt / "new.bin")
    lab.expect_remote("new.bin", d, 40); lab.settle()
    check(not (lab.remote / "old.bin").exists(), "the old name is still in the cloud")


@scenario
def delete_during_upload(lab):
    """Deleting mid-upload: the file does not come back."""
    _start_slow_upload(lab, "gone.bin")
    os.unlink(lab.mnt / "gone.bin"); time.sleep(12)
    check(not (lab.remote / "gone.bin").exists(), "deleted file is still in the cloud")
    check(not (lab.mnt / "gone.bin").exists(), "deleted file reappeared in the mount")


@scenario
def move_folder_after_copy(lab):
    """Renaming a folder whose files haven't uploaded yet."""
    lab.set("bwlimit", "10M"); lab.start(); files = {f"{i}.bin": blob(i, 3 * MB) for i in range(4)}
    (lab.mnt / "d1").mkdir()
    for n, d in files.items(): (lab.mnt / "d1" / n).write_bytes(d)
    os.rename(lab.mnt / "d1", lab.mnt / "d2")
    for n, d in files.items(): lab.expect_remote(f"d2/{n}", d, 30)
    lab.settle()
    check(not list((lab.remote / "d1").glob("*")) if (lab.remote / "d1").exists() else True,
          "files were left in the old folder")
    for n, d in files.items(): check((lab.mnt / "d2" / n).read_bytes() == d, f"d2/{n} reads back wrong")


# ── Replacing and moving ─────────────────────────────────────────────────────

@scenario
def replace_by_rename(lab):
    """Save-as-temp-then-rename (GNOME, editors, browsers) over a file."""
    lab.seed("doc.pdf", blob("v1", MB)); lab.set("delay.deletefile", 4); lab.start()
    check((lab.mnt / "doc.pdf").read_bytes() == blob("v1", MB), "seed file unreadable")
    d = blob("v2", 2 * MB)
    (lab.mnt / ".goutputstream-X").write_bytes(d)
    os.rename(lab.mnt / ".goutputstream-X", lab.mnt / "doc.pdf")
    lab.expect_remote("doc.pdf", d); lab.settle(); time.sleep(6)
    check(lab.remote_is("doc.pdf", d), "the new version was deleted from the cloud afterwards")
    check((lab.mnt / "doc.pdf").read_bytes() == d, "mount shows the wrong version")


@scenario
def overwrite_not_downloaded(lab):
    """Copying over a cloud file that was never downloaded: new data wins."""
    old, new = blob("old", 12 * MB), blob("new", 5 * MB)
    lab.seed("a.bin", old); lab.set("bwlimit", "4M"); lab.start(); os.listdir(lab.mnt)
    (lab.dir / "new").write_bytes(new); lab.cp(lab.dir / "new", lab.mnt / "a.bin")
    lab.expect_remote("a.bin", new); time.sleep(4); lab.settle()
    check(lab.remote_is("a.bin", new), "the old version came back in the cloud")
    check((lab.mnt / "a.bin").read_bytes() == new, "the mount shows the old version")


@scenario
def edit_not_downloaded(lab):
    """Changing a few bytes of a file that was never downloaded."""
    old = blob("old", 12 * MB); lab.seed("a.bin", old); lab.set("bwlimit", "6M"); lab.start(); os.listdir(lab.mnt)
    with open(lab.mnt / "a.bin", "r+b", buffering=0) as f: f.seek(MB); f.write(b"EDIT")
    lab.expect_remote("a.bin", old[:MB] + b"EDIT" + old[MB + 4:])


@scenario
def cloud_change_during_local_edit(lab):
    """Someone else changes the file while ours waits to upload: the poller
    must not hide that, or their version is silently overwritten."""
    base = blob("base", 2 * MB); lab.seed("c.bin", base); lab.start()
    check((lab.mnt / "c.bin").read_bytes() == base, "seed unreadable"); lab.settle()
    mine, theirs = blob("mine", 2 * MB), blob("theirs", 2 * MB)
    with open(lab.mnt / "c.bin", "r+b", buffering=0) as f:
        f.write(mine[:MB]); lab.seed("c.bin", theirs)
        for i in range(8): f.seek(MB + i); f.write(mine[MB + i:MB + i + 1]); time.sleep(0.8)
        f.seek(MB); f.write(mine[MB:])
    time.sleep(4); lab.settle()
    kept = {sha(p.read_bytes()) for p in lab.remote.rglob("*") if p.is_file()}
    check(sha(theirs) in kept, "their version was silently overwritten")
    check(sha(mine) in kept, "our version was lost")


@scenario
def safe_save_many(lab):
    """Write a temp file, fsync, rename it over the real one, many times."""
    lab.start(); last = {}
    def saver(k):
        r = random.Random(k)
        for i in range(60):
            name = f"doc{k}-{i % 6}"; d = blob((k, i), 20000 + i); tmp = lab.mnt / f".{name}.{i}.new"
            with open(tmp, "wb") as f: f.write(d); f.flush(); os.fsync(f.fileno())
            time.sleep(r.random() * 0.06); os.rename(tmp, lab.mnt / name); last[name] = d
    with cf.ThreadPoolExecutor(4) as ex: list(ex.map(saver, range(4)))
    for n, d in last.items(): lab.expect_remote(n, d, 90)
    lab.settle(); time.sleep(3)
    for n, d in last.items():
        check(lab.remote_is(n, d), f"{n} changed back in the cloud")
        check((lab.mnt / n).read_bytes() == d, f"{n} reads back wrong")
    extra = {p.name for p in lab.remote.iterdir()} - set(last)
    check(not extra, f"leftovers in the cloud: {sorted(extra)[:5]}")


@scenario
def unlink_after_fsync(lab):
    """Temp files written, fsynced and deleted must not come back."""
    lab.start(); rnd = random.Random(2)
    for i in range(80):
        p = lab.mnt / f"t{i}"
        with open(p, "wb") as f: f.write(blob(i, 5000)); f.flush(); os.fsync(f.fileno())
        time.sleep(rnd.random() * 0.06); p.unlink()
    time.sleep(6)
    check(not os.listdir(lab.remote), f"came back in the cloud: {os.listdir(lab.remote)[:5]}")
    check(not os.listdir(lab.mnt), f"came back in the mount: {os.listdir(lab.mnt)[:5]}")


@scenario
def rename_over_existing_with_lagging_cloud(lab):
    """The cloud can't find the new file yet when it is renamed over the old
    one: the old content must not be mistaken for the result."""
    lab.seed("doc", b"old"); d = blob("new", MB); lab.start(); os.listdir(lab.mnt)
    (lab.mnt / "doc.tmp").write_bytes(d); lab.expect_remote("doc.tmp", d); lab.settle()
    lab.fail("moveto", 1, 3, "", "object not found")
    os.rename(lab.mnt / "doc.tmp", lab.mnt / "doc")
    lab.expect_remote("doc", d, 40); lab.settle()
    check((lab.mnt / "doc").read_bytes() == d, "mount shows the old content")


@scenario
def move_between_folders(lab):
    """Moving a file must not entangle it with a same-named one."""
    lab.start(); a, b = blob("a", MB), blob("b", MB)
    (lab.mnt / "one").mkdir(); (lab.mnt / "two").mkdir()
    (lab.mnt / "one/x.bin").write_bytes(a); lab.expect_remote("one/x.bin", a); lab.settle()
    os.rename(lab.mnt / "one/x.bin", lab.mnt / "two/y.bin")
    (lab.mnt / "one/y.bin").write_bytes(b)
    check((lab.mnt / "two/y.bin").read_bytes() == a, "the moved file now has the other file's content")
    lab.expect_remote("two/y.bin", a); lab.expect_remote("one/y.bin", b)


# ── Copying from the cloud ───────────────────────────────────────────────────

@scenario
def copy_out_large(lab):
    """One large file: content intact, without a process per read."""
    d = blob("big", 120 * MB); lab.seed("big.bin", d); lab.set("bwlimit", "12M"); lab.start()
    os.listdir(lab.mnt); t = time.time()
    lab.cp(lab.mnt / "big.bin", lab.dir / "out.bin", 110)
    lab.facts.update(seconds=round(time.time() - t), rclone_cat_calls=len(lab.calls("cat")), peak=lab.peak_procs)
    check((lab.dir / "out.bin").read_bytes() == d, "copied file is corrupt")
    check(len(lab.calls("cat")) <= 10, f"started {len(lab.calls('cat'))} rclone processes to read one file")


@scenario
def copy_out_parallel(lab):
    """8 large files at once: bounded number of processes."""
    files = {f"p{i}.bin": blob(i, 30 * MB) for i in range(8)}
    for n, d in files.items(): lab.seed(n, d)
    lab.set("bwlimit", "4M"); lab.start(); os.listdir(lab.mnt)
    with cf.ThreadPoolExecutor(8) as ex:
        list(ex.map(lambda n: lab.cp(lab.mnt / n, lab.dir / n, 110), files))
    lab.facts.update(peak=lab.peak_procs, rclone_cat_calls=len(lab.calls("cat")))
    for n, d in files.items(): check((lab.dir / n).read_bytes() == d, f"{n} is corrupt")
    check(lab.peak_procs <= 12, f"{lab.peak_procs} rclone processes at once")


@scenario
def download_retries_rate_limit(lab):
    """A rate limit during download must not fail the copy."""
    d = blob("big", 40 * MB); lab.seed("big.bin", d); lab.set("bwlimit", "20M"); lab.start()
    os.listdir(lab.mnt); msg = "googleapi: Error 403: User Rate Limit Exceeded, userRateLimitExceeded"
    lab.fail("copyto", 1, 1, "big.bin", msg); lab.fail("cat", 5, 1, "big.bin", msg)
    lab.cp(lab.mnt / "big.bin", lab.dir / "out.bin")
    check((lab.dir / "out.bin").read_bytes() == d, "copied file is corrupt")


@scenario
def open_folder_during_poll(lab):
    """Opening a folder while the first poll runs must not lose its files."""
    n = 400
    for i in range(n): lab.seed(f"many/f{i}", b"x")
    for k in range(10):
        lab.start(); names = os.listdir(lab.mnt / "many"); end = time.time() + 0.8
        check(len(names) == n, f"round {k}: folder shows {len(names)} of {n} files")
        while time.time() < end:
            gone = [f for f in names if not (lab.mnt / "many" / f).exists()]
            check(not gone, f"round {k}: {len(gone)} of {n} files vanished")
        lab.cleanup(); shutil.rmtree(lab.dir / "data"); shutil.rmtree(lab.dir / "cache")
        lab.sampler.join(1); lab.stop_sampler.clear()


@scenario
def evict_during_read(lab):
    """A full cache must not remove a file that is being read."""
    files = {f"e{i}.bin": blob(i, 25 * MB) for i in range(4)}
    for n, d in files.items(): lab.seed(n, d)
    lab.start(); os.listdir(lab.mnt); got = b""
    lab.cp(lab.mnt / "e0.bin", lab.dir / "warm")
    with open(lab.mnt / "e0.bin", "rb", buffering=0) as f:
        got += f.read(MB); os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_RANDOM)
        for n in list(files)[1:]: lab.cp(lab.mnt / n, lab.dir / n)
        lab.wait(lambda: "eviction complete" in (lab.dir / "daemon.log").read_text(), 75, "eviction never ran")
        while chunk := f.read(MB): got += chunk
    check(got == files["e0.bin"], "read returned wrong content")


evict_during_read.opts = dict(quota="60 MiB")


# ── Crashes and shutdown ─────────────────────────────────────────────────────

@scenario
def crash_and_restart(lab):
    """Killed outright (out of memory): the mount comes back by itself and
    the interrupted upload completes."""
    d = _start_slow_upload(lab, "a.bin")
    # systemd-oomd kills the unmount helper along with the daemon, which
    # leaves a dead mount behind. Kill the helper first to reproduce that.
    subprocess.run(["pkill", "-KILL", "-f", f"fusermount3.*{lab.mnt}"])
    os.killpg(lab.proc.pid, signal.SIGKILL); lab.proc.wait()
    check(str(lab.mnt) in Path("/proc/mounts").read_text(), "test setup: expected a dead mount")
    lab.start(); check((lab.mnt / "a.bin").read_bytes() == d, "file unreadable after restart")
    lab.expect_remote("a.bin", d, 60)


@scenario
def stop_cleanly(lab):
    """`systemctl stop` sends SIGTERM: exit promptly and unmount."""
    lab.start(); lab.proc.send_signal(signal.SIGTERM)
    try: code = lab.proc.wait(15)
    except subprocess.TimeoutExpired: raise Failed("still running 15s after SIGTERM")
    check(code == 0, f"exit status {code} instead of 0: died without its shutdown steps")
    check(str(lab.mnt) not in Path("/proc/mounts").read_text(), "still mounted")


# ── Conflicts ────────────────────────────────────────────────────────────────

@scenario
def conflict_keeps_both_and_others_flow(lab):
    """A conflict on a big file keeps both versions, and neither freezes
    the mount nor holds up other files."""
    base = blob("base", 20 * MB); lab.seed("c.bin", base); lab.start()
    check((lab.mnt / "c.bin").read_bytes() == base, "seed unreadable"); lab.settle()
    mine, theirs = blob("mine", 20 * MB), blob("theirs", 20 * MB)
    lab.set("bwlimit", "2M"); lab.seed("c.bin", theirs)
    with open(lab.mnt / "c.bin", "r+b") as f: f.write(mine)
    lab.wait(lambda: "upload conflict" in (lab.dir / "daemon.log").read_text(), 30, "no conflict detected")
    slowest, other = 0, blob("o", 3 * MB)
    with open(lab.mnt / "other.bin", "wb", buffering=0) as f:
        for i in range(0, len(other), 4096):
            t = time.time(); f.write(other[i:i + 4096]); slowest = max(slowest, time.time() - t)
    lab.facts["slowest_write_s"] = round(slowest, 2)
    lab.expect_remote("other.bin", other, 15)
    check(slowest < 1, f"a write to another file froze for {slowest:.0f}s")
    lab.settle(60)
    kept = {sha(p.read_bytes()) for p in lab.remote.rglob("*") if p.is_file()}
    check(sha(theirs) in kept and sha(mine) in kept, "one side of the conflict was lost")


# ── Conflicts that wait for a decision (on_conflict = "ask") ──────────────────

ASK = dict(poll="5s", sync='on_conflict = "ask"')


def cli(lab, *args, ok=True):
    """The real command, next to the daemon's binary."""
    r = subprocess.run([str(Path(lab.daemon_bin).with_name("stratosync")), *map(str, args)],
                       env=lab.env(), capture_output=True, text=True, timeout=60)
    check((r.returncode == 0) == ok, f"stratosync {' '.join(map(str, args))}: exit {r.returncode}: {r.stdout}{r.stderr}")
    return r.stdout + r.stderr


def copies(lab):
    return {p.name: p.read_bytes() for p in (lab.remote / ".stratosync-conflicts").rglob("*") if p.is_file()}


def crash_and_start(lab):
    os.killpg(lab.proc.pid, signal.SIGKILL); lab.proc.wait()
    subprocess.run(["fusermount3", "-uz", str(lab.mnt)], capture_output=True)
    for p, n in notes(lab, "open"): p.unlink()  # killed along with the daemon
    lab.start()


def make_conflicts(lab, files, copied=True):
    """files: name -> (mine, theirs)"""
    for n in files: lab.seed(n, b"base " + n.encode())
    if not lab.proc: lab.start()
    lab.wait(lambda: all((lab.mnt / n).exists() for n in files), 20, "files not listed")
    for n in files: (lab.mnt / n).read_bytes()
    lab.settle()
    for n, (mine, theirs) in files.items():
        (lab.mnt / n).write_bytes(mine); lab.seed(n, theirs)
    lab.wait(lambda: all(lab.rows().get(n) == "conflict" for n in files), 60, "no conflict noticed")
    if copied:
        lab.wait(lambda: {sha(m) for m, _ in files.values()} <= {sha(c) for c in copies(lab).values()}, 60, "no safety copy")


@scenario
def ask_decide_later(lab):
    """Nothing is overwritten while undecided, edits and a crash included;
    then each choice does what it says."""
    names = ["mine.txt", "cloud.txt", "both.txt"]
    files = {n: (b"my version of " + n.encode(), b"their longer version of " + n.encode()) for n in names}
    make_conflicts(lab, files)
    files = {n: (m + b", edited", t) for n, (m, t) in files.items()}
    for n, (m, _) in files.items():
        with open(lab.mnt / n, "ab") as f: f.write(b", edited")
    lab.wait(lambda: sorted(copies(lab).values()) == sorted(m for m, _ in files.values()), 30, "safety copies not updated")
    crash_and_start(lab)
    other = blob("o", MB); (lab.mnt / "other.bin").write_bytes(other); lab.expect_remote("other.bin", other)
    time.sleep(7)  # a poll or two
    for n, (m, t) in files.items():
        check((lab.mnt / n).read_bytes() == m, f"{n}: local version changed"); check(lab.remote_is(n, t), f"{n}: cloud version changed")
    out = cli(lab, "conflicts")
    check(all(str(lab.mnt / n) in out for n in names) and out.count("up to date") == 3, f"list: {out}")
    check("my version" in cli(lab, "conflicts", "diff", lab.mnt / "mine.txt"), "diff does not show my version")
    for n in names: cli(lab, "conflicts", "resolve", lab.mnt / n, "--keep", n[:-4])
    lab.expect_remote("mine.txt", files["mine.txt"][0])
    for n in ("cloud.txt", "both.txt"):
        check((lab.mnt / n).read_bytes() == files[n][1], f"{n} is not the cloud version"); check(lab.remote_is(n, files[n][1]), f"{n} changed")
    lab.wait(lambda: list(copies(lab).values()) == [files["both.txt"][0]], 20, "wrong copies left")
    shown = [p for p in lab.mnt.iterdir() if ".conflict." in p.name]
    check(len(shown) == 1 and shown[0].read_bytes() == files["both.txt"][0], f"copy not readable: {shown}")
    # Second thoughts.
    cli(lab, "conflicts", "keep-local", lab.mnt / "both.txt")
    lab.expect_remote("both.txt", files["both.txt"][0])
    lab.wait(lambda: not copies(lab), 20, "copy not removed"); lab.settle()
    check("No conflicts" in cli(lab, "conflicts"), "still listed")
ask_decide_later.opts = ASK


@scenario
def ask_programs_save_over_it(lab):
    """The ways programs save a file must all count as edits."""
    def in_place(p, d): p.write_bytes(d)
    def delete_create(p, d): p.unlink(); time.sleep(1); p.write_bytes(d)
    def backup_create(p, d): p.rename(f"{p}~"); p.write_bytes(d)
    def rename_over(p, d): q = p.with_suffix(".tmp"); q.write_bytes(d); q.rename(p)
    def fsync_rename_over(p, d):
        q = p.with_suffix(".new")
        with open(q, "wb") as f: f.write(d); f.flush(); os.fsync(f.fileno())
        time.sleep(2); q.rename(p)  # uploaded by now
    ways = [in_place, delete_create, backup_create, rename_over, fsync_rename_over]
    files = {f"{w.__name__}.txt": (b"mine", b"theirs, " + w.__name__.encode()) for w in ways}
    make_conflicts(lab, files); final = {}
    for i in range(3):
        for w in ways:
            n = f"{w.__name__}.txt"; final[n] = f"saved {i} by {n}".encode(); w(lab.mnt / n, final[n])
    lab.wait(lambda: set(final.values()) <= set(copies(lab).values()), 30, "safety copies not updated")
    crash_and_start(lab); time.sleep(8)
    for n, d in final.items():
        check(lab.remote_is(n, files[n][1]), f"{n}: undecided cloud version overwritten or deleted")
        check((lab.mnt / n).read_bytes() == d, f"{n}: local version lost"); check(lab.rows()[n] == "conflict", f"{n}: not waiting")
    lab.expect_remote("backup_create.txt~", b"saved 1 by backup_create.txt")
    left = {p.name for p in lab.remote.iterdir()} - set(files) - {".stratosync-conflicts", "backup_create.txt~"}
    check(not left, f"leftovers in the cloud: {left}")
    for n in final: cli(lab, "conflicts", "resolve", lab.mnt / n, "--keep", "mine")
    for n, d in final.items(): lab.expect_remote(n, d)
    lab.wait(lambda: not copies(lab), 20, "copies not removed")
ask_programs_save_over_it.opts = ASK


@scenario
def ask_delete_brings_cloud_version_back(lab):
    """Deleting a waiting file never deletes the other person's version, not
    even with a crash right after; deleting it again does."""
    files = {"d/a.txt": (b"mine", b"their version"), "b.txt": (b"mine too", b"their other version")}
    make_conflicts(lab, files)
    for n in files: (lab.mnt / n).unlink()
    try: (lab.mnt / "d").rmdir(); raise Failed("a folder with an undecided file was removed")
    except OSError as e: check(e.errno == 39, f"rmdir: {e}")
    crash_and_start(lab)
    for n, (_, t) in files.items():
        lab.wait((lab.mnt / n).exists, 25, f"{n} did not come back")
        check((lab.mnt / n).read_bytes() == t, f"{n} has the wrong content"); check(lab.remote_is(n, t), f"{n} changed in the cloud")
    check(len(copies(lab)) == 2, "safety copies must stay for a while")
    check("No conflicts" in cli(lab, "conflicts"), "still listed")
    (lab.mnt / "b.txt").unlink()
    lab.wait(lambda: not (lab.remote / "b.txt").exists(), 20, "the second delete was not carried out")
ask_delete_brings_cloud_version_back.opts = ASK


@scenario
def ask_cloud_moves_on(lab):
    """A choice applies to the version the user was shown."""
    files = {n: (b"mine " + n.encode(), b"their version " + n.encode()) for n in ("changed", "deleted", "deleted2", "same")}
    make_conflicts(lab, files)
    lab.seed("changed", b"their second, even longer version")
    for keep in ("mine", "cloud"):
        if keep == "mine": check("changed in the cloud again" in cli(lab, "conflicts", "resolve", lab.mnt / "changed", "--keep", keep, ok=False), "no warning")
        check(lab.remote_is("changed", b"their second, even longer version"), "overwritten unseen")
    cli(lab, "conflicts", "resolve", lab.mnt / "changed", "--keep", "cloud")
    check((lab.mnt / "changed").read_bytes() == b"their second, even longer version", "not the newest cloud version")
    (lab.remote / "deleted").unlink(); (lab.remote / "deleted2").unlink(); lab.seed("same", files["same"][0])
    lab.wait(lambda: cli(lab, "conflicts").count("cloud: deleted") == 2, 30, "deletion in the cloud not noticed")
    check((lab.mnt / "deleted").read_bytes() == files["deleted"][0], "local version gone")
    lab.wait(lambda: lab.rows()["same"] == "cached", 30, "same content, but still a conflict")
    cli(lab, "conflicts", "resolve", lab.mnt / "deleted", "--keep", "mine"); lab.expect_remote("deleted", files["deleted"][0])
    cli(lab, "conflicts", "resolve", lab.mnt / "deleted2", "--keep", "cloud")
    check(not (lab.mnt / "deleted2").exists() and not (lab.remote / "deleted2").exists(), "not deleted here")
ask_cloud_moves_on.opts = ASK


@scenario
def ask_size_limit_and_many(lab):
    """No safety copy above the limit, yet "keep both" loses nothing; 50
    conflicts are settled with one command."""
    big, grown = blob("big", 3 * MB), blob("grown", 2 * MB)
    make_conflicts(lab, {"big": (big, b"their big")}, copied=False)
    make_conflicts(lab, {"grows": (b"small", b"their grows")})
    (lab.mnt / "grows").write_bytes(grown); time.sleep(5)
    check(list(copies(lab).values()) == [b"small"], f"copies: {[len(c) for c in copies(lab).values()]}")
    out = cli(lab, "conflicts"); check("none yet" in out and "out of date" in out, f"list: {out}")
    many = {f"m{i}": (b"mine %d" % i, b"theirs, number %d" % i) for i in range(50)}
    make_conflicts(lab, many)
    check("--all only works" in cli(lab, "conflicts", "resolve", "--all", "--keep", "mine", ok=False), "gave up versions wholesale")
    check("52 resolved" in cli(lab, "conflicts", "resolve", "--all", "--keep", "both"), "not all resolved")
    kept = sorted(sha(c) for c in copies(lab).values()); time.sleep(4)
    check(kept == sorted(sha(c) for c in copies(lab).values()), "a kept copy was removed again")
    check(kept == sorted(map(sha, [big, grown, *(m for m, _ in many.values())])), "a version was lost")
    for n, (_, t) in many.items(): check(lab.remote_is(n, t) and (lab.mnt / n).read_bytes() == t, f"{n} is wrong")
ask_size_limit_and_many.opts = dict(poll="5s", sync='on_conflict = "ask"\nconflict_copy_max_size = "1 MB"')


@scenario
def merge_takes_both_versions(lab):
    """`conflicts merge` once destroyed the user's version: after both had
    been kept it merged the cloud version with itself."""
    base = "".join(f"line {i}\n" for i in range(20)); lab.seed("t.txt", base.encode()); lab.start()
    check((lab.mnt / "t.txt").read_text() == base, "seed unreadable"); lab.settle(); time.sleep(1)
    with open(lab.mnt / "t.txt", "r+") as f: f.write(base.replace("line 0\n", "MINE 0\n"))
    lab.seed("t.txt", base.replace("line 19\n", "their line 19\n").encode())
    lab.wait(lambda: copies(lab), 30, "no conflict"); lab.settle()
    lab.wait(lambda: sorted(lab.rows().values()) == ["cached", "conflict"], 20, f"rows: {lab.rows()}")
    cli(lab, "conflicts", "merge", lab.mnt / "t.txt")
    lab.expect_remote("t.txt", base.replace("line 0\n", "MINE 0\n").replace("line 19\n", "their line 19\n").encode())
    lab.wait(lambda: not copies(lab), 20, "copy not removed")
merge_takes_both_versions.opts = dict(poll="5s")


@scenario
def merge_overlap_gives_a_draft(lab):
    """Edits that overlap leave the file alone. The printed commands work as
    they are, also with a name that would mean something to the shell."""
    n = "it's $(touch oops); x.txt"
    make_conflicts(lab, {n: (b"my line\n", b"their line\n")})
    out = cli(lab, "conflicts", "merge", lab.mnt / n)
    check((lab.mnt / n).read_bytes() == b"my line\n" and lab.remote_is(n, b"their line\n"), "file changed")
    cp, resolve = [l.strip() for l in out.splitlines() if l.strip().startswith(("cp ", "stratosync "))]
    draft = next((lab.dir / "data/stratosync/merges").rglob("*.txt")); text = draft.read_text()
    check("my line" in text and "their line" in text, f"draft: {text}")
    draft.write_text("both lines\n"); env = lab.env()
    env["PATH"] = f"{Path(lab.daemon_bin).parent}:{env['PATH']}"
    for c in (cp, resolve):
        r = subprocess.run(["bash", "-c", c], env=env, cwd=lab.dir, capture_output=True, text=True, timeout=60)
        check(r.returncode == 0, f"{c}: {r.stderr}")
    lab.expect_remote(n, b"both lines\n"); check(not (lab.dir / "oops").exists(), "the file name was run as a command")
merge_overlap_gives_a_draft.opts = ASK


# ── Answering conflicts in a notification ────────────────────────────────────

def desktop(lab):
    """Put the fake notify-send in front of the real one, for this daemon."""
    (lab.dir / "desktop").mkdir(); (lab.dir / "bin").mkdir()
    (lab.dir / "bin/notify-send").symlink_to(HERE / "fake-desktop"); env = lab.env
    lab.env = lambda: dict(env(), PATH=f"{lab.dir / 'bin'}:{os.environ['PATH']}")


def notes(lab, *states):
    found = [(p, json.loads(p.read_text())) for p in sorted((lab.dir / "desktop").glob("*.json"))]
    return [(p, n) for p, n in found if n["state"] in states]


def asked(lab, title, timeout=20):
    """Wait until the one open question has this in its title."""
    lab.wait(lambda: any(title in n["title"] for _, n in notes(lab, "open")), timeout,
             f"not asked about {title!r}: {[(n['title'], n['state']) for _, n in notes(lab, 'open', 'withdrawn', 'answered', 'plain')]}")
    now = notes(lab, "open"); check(len(now) == 1, f"{len(now)} questions at once"); return now[0]


def press(lab, title, button):
    p, n = asked(lab, title); p.with_suffix(".answer").write_text(button); return n


@scenario
def notification_buttons(lab):
    """Each button does what it says, also after a crash; closing it doesn't
    decide anything. A file name can't change the text."""
    desktop(lab); odd = "<b>both\\n.txt"
    choice = {"cloud.txt": "cloud", "later.txt": "", "mine.txt": "mine", odd: "both"}
    files = {n: (b"my version of " + n.encode(), b"their longer version of " + n.encode()) for n in choice}

    def go_through():
        """Answer until a question is closed without an answer, or none is left."""
        while True:
            p, n = asked(lab, " changed here"); first = n["title"].split(" ")[0]
            button = "each" if n["title"].startswith(tuple("234")) and "files were" in n["title"] else choice[first]
            check(button in n["buttons"] or not button, f"no button {button}: {n}")
            p.with_suffix(".answer").write_text(button)
            lab.wait(lambda: json.loads(p.read_text())["state"] == "answered", 10, "answer not read")
            if not button: return time.sleep(5)
            if button != "each":
                lab.wait(lambda: lab.rows().get(first) != "conflict", 20, f"{first} not settled")
                if not any(lab.rows().get(f) == "conflict" for f in files): return

    make_conflicts(lab, files)
    # Later files are added after 30 seconds.
    asked(lab, "4 files were changed here and in the cloud", 45); crash_and_start(lab)
    go_through()
    check(not notes(lab, "open"), "asked again after it was closed")
    check(lab.rows()["later.txt"] == "conflict" and lab.remote_is("later.txt", files["later.txt"][1]), "decided without an answer")
    # Whatever is left is asked about after a restart.
    choice["later.txt"] = "mine"; crash_and_start(lab); go_through()
    for n in ("mine.txt", "later.txt"): lab.expect_remote(n, files[n][0])
    for n in ("cloud.txt", odd):
        lab.wait(lambda: (lab.mnt / n).read_bytes() == files[n][1], 20, f"{n}: not the cloud version"); check(lab.remote_is(n, files[n][1]), f"{n} changed")
    lab.wait(lambda: list(copies(lab).values()) == [files[odd][0]], 20, "wrong copies left")
    bodies = [n["body"] for _, n in notes(lab, "answered")]
    check(not any("<" in b for b in bodies), f"not escaped: {bodies}")
notification_buttons.opts = ASK


@scenario
def notification_many_and_stale(lab):
    """20 conflicts give one question at a time, and one button keeps both of
    all. An answer to something that is no longer so is refused."""
    desktop(lab); (lab.dir / "desktop/mode").write_text("none")
    files = {f"m{i}": (b"mine %d" % i, b"theirs, number %d" % i) for i in range(20)}
    make_conflicts(lab, files); time.sleep(4); check(not notes(lab, "open", "plain"), "test setup: there is no desktop")
    (lab.dir / "desktop/mode").unlink(); _, n = asked(lab, "20 files", 60)
    check("m0, m1, m2, and 17 more" in n["body"].replace("m10", "m2") or " more" in n["body"], n["body"]); press(lab, "20 files", "both")
    lab.wait(lambda: sorted(copies(lab).values()) == sorted(m for m, _ in files.values()) and "conflict" not in
             [s for p, s in lab.rows().items() if not p.startswith(".stratosync")], 60, "not all settled")
    for n, (m, t) in files.items(): check(lab.remote_is(n, t) and (lab.mnt / n).read_bytes() == t, f"{n} is wrong")
    make_conflicts(lab, {"s.txt": (b"mine", b"theirs 1")}); asked(lab, "s.txt")
    # Changed in the cloud and answered before the daemon notices.
    lab.seed("s.txt", b"theirs, 2nd version"); press(lab, "s.txt", "mine")
    lab.wait(lambda: any("not settled" in n["title"] and "s.txt" in n["body"] for _, n in notes(lab, "plain")), 20, "not told about the refusal")
    check(lab.remote_is("s.txt", b"theirs, 2nd version"), "overwritten unseen"); _, n = asked(lab, "s.txt"); check("19 B" in n["body"], n["body"])
    # Settled in a terminal: the question goes away.
    cli(lab, "conflicts", "resolve", lab.mnt / "s.txt", "--keep", "cloud")
    lab.wait(lambda: not notes(lab, "open"), 10, "the question is still there")
    # A notify-send without buttons shows the text.
    (lab.dir / "desktop/mode").write_text("old"); make_conflicts(lab, {"o.txt": (b"mine", b"theirs")})
    lab.wait(lambda: any("o.txt was" in n["title"] and "stratosync conflicts" in n["body"] for _, n in notes(lab, "plain")), 20, "no plain notification")
notification_many_and_stale.opts = ASK



@scenario
def notification_reminder(lab):
    """Files left for later are asked about again after a day, all in one
    notification, also when nobody reacted to the last one."""
    desktop(lab); files = {n: (b"mine " + n.encode(), b"their version of " + n.encode()) for n in ("r1", "r2")}
    def days_pass(where="1"):
        c = sqlite3.connect(lab.dir / "data/stratosync" / f"{lab.mount}.db", timeout=10)
        with c: c.execute(f"update conflicts set asked_at=asked_at-90000, detected_at=detected_at-90000 where {where}")
        c.close()
    make_conflicts(lab, files); asked(lab, "2 files", 45); press(lab, "2 files", ""); lab.wait(lambda: not notes(lab, "open"), 10, "not closed")
    time.sleep(5); before = len(notes(lab, "answered", "withdrawn")); check(not notes(lab, "open"), "asked again at once")
    days_pass("id=(select min(id) from conflicts)"); first, n = asked(lab, "2 files"); check("The oldest is waiting since" in n["body"], n["body"])
    days_pass(); lab.wait(lambda: json.loads(first.read_text())["state"] == "withdrawn", 10, "old reminder still there")
    press(lab, "2 files", "both")
    lab.wait(lambda: sorted(copies(lab).values()) == sorted(m for m, _ in files.values()) and "conflict" not in [lab.rows().get(n) for n in files], 30, "not settled")
    for n, (_, t) in files.items(): check(lab.remote_is(n, t) and (lab.mnt / n).read_bytes() == t, f"{n} is wrong")
    time.sleep(5); check(len(notes(lab, "open", "answered", "withdrawn")) == before + 2, "reminded of nothing")
notification_reminder.opts = ASK


# ── Runner ───────────────────────────────────────────────────────────────────

def run_one(name, daemon, root):
    fn = SCENARIOS[name]; lab = Lab(name, daemon, root, **getattr(fn, "opts", {})); t = time.time()
    try: fn(lab); err = None
    except Failed as e: err = str(e)
    except Exception as e: err = f"{type(e).__name__}: {e}"; (lab.dir / "trace.txt").write_text(traceback.format_exc())
    finally: lab.cleanup()
    return dict(name=name, ok=err is None, error=err, secs=round(time.time() - t), facts=lab.facts,
                peak=lab.peak_procs, overlaps=len(lab.overlaps))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--daemon", required=True); ap.add_argument("-j", type=int, default=6)
    ap.add_argument("--dir", default="target/transfer-lab/run"); ap.add_argument("--one", help=argparse.SUPPRESS)
    ap.add_argument("scenarios", nargs="*"); a = ap.parse_args()
    root, daemon = Path(a.dir).resolve(), str(Path(a.daemon).resolve())
    if a.one: print(json.dumps(run_one(a.one, daemon, root))); return 0
    unknown = set(a.scenarios) - set(SCENARIOS)
    if unknown: ap.error(f"unknown scenario(s): {', '.join(sorted(unknown))}")
    names = a.scenarios or list(SCENARIOS)
    for n in names:
        subprocess.run(["fusermount3", "-uz", str(root / n / "mnt")], capture_output=True)
        shutil.rmtree(root / n, ignore_errors=True)

    def spawn(n):
        # One process per scenario: a wedged mount can only hang its own.
        p = subprocess.Popen([sys.executable, __file__, "--daemon", daemon, "--dir", str(root), "--one", n],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try: out, err = p.communicate(timeout=170); return json.loads(out)
        except (subprocess.TimeoutExpired, ValueError) as e:
            p.kill(); subprocess.run(["fusermount3", "-uz", str(root / n / "mnt")], capture_output=True)
            subprocess.run(["pkill", "-KILL", "-f", f"{root}/{n}/"])
            return dict(name=n, ok=False, error=f"scenario hung or crashed: {type(e).__name__}", secs=170, facts={}, peak=0, overlaps=0)
    bad = 0
    with cf.ThreadPoolExecutor(a.j) as ex:
        for r in ex.map(spawn, names):
            bad += not r["ok"]
            print(f"{'PASS' if r['ok'] else 'FAIL'}  {r['name']:<38}{r['secs']:>4}s  {r['error'] or ''} {r['facts'] or ''}", flush=True)
    print(f"\n{len(names) - bad} passed, {bad} failed"); return bad > 0


if __name__ == "__main__": sys.exit(main())
