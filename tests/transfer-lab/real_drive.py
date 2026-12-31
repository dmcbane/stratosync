#!/usr/bin/env python3
"""Large-file test against a real cloud account, through a separate daemon.

  real_drive.py --daemon target/release/stratosyncd --remote gdrvtest [--gb 1.5]

Uploads about 4x --gb plus some small files to a new folder, which it deletes
at the end, and checks that nothing outside that folder changed. Has its own
mount, cache and database, so an installed daemon is left alone.
"""
import argparse, concurrent.futures as cf, hashlib, json, os, shutil, signal, sqlite3, subprocess, sys, time
from pathlib import Path

MB = 1 << 20
ap = argparse.ArgumentParser(); ap.add_argument("--daemon", required=True); ap.add_argument("--remote", required=True)
ap.add_argument("--gb", type=float, default=1.5); a = ap.parse_args()
TOP = f"xferlab-{time.strftime('%Y%m%d-%H%M%S')}"
DIR = Path("target/transfer-lab/real").resolve() / TOP
MNT, SRC = DIR / "mnt", DIR / "src"
for d in (MNT, SRC): d.mkdir(parents=True)
(DIR / "config.toml").write_text(f"""
[daemon]
socket = "{DIR}/s.sock"
[daemon.sync]
prefetch_threshold = "0 B"
header_prefetch_size = "0 B"
[[mount]]
name = "xferlab-real"
remote = "{a.remote}:/"
mount_path = "{MNT}"
cache_quota = "30 GiB"
poll_interval = "15s"
""")
t0, results, proc = time.time(), [], None
signal.signal(signal.SIGTERM, lambda *_: sys.exit("stopped")) # still cleans up


def say(*x): print(f"[{time.time() - t0:6.0f}s]", *x, flush=True)
def rclone(*x, ok=True): return subprocess.run(["rclone", *x], capture_output=True, text=True, check=ok).stdout


def start(tag):
    global proc
    env = dict(os.environ, STRATOSYNC_CONFIG=str(DIR / "config.toml"), XDG_DATA_HOME=str(DIR / f"data-{tag}"),
               XDG_CACHE_HOME=str(DIR / f"cache-{tag}"), NO_COLOR="1", RUST_LOG="stratosync=debug,stratosyncd=debug,stratosync_core=debug")
    # rclone's own settings must still be found.
    env["RCLONE_CONFIG"] = rclone("config", "file").strip().splitlines()[-1]
    log = open(DIR / "daemon.log", "a")
    proc = subprocess.Popen([str(Path(a.daemon).resolve())], env=env, stdout=log, stderr=log)
    wait(lambda: f" {MNT} fuse" in Path("/proc/mounts").read_text(), 30, "mount")


def stop():
    if proc and proc.poll() is None: proc.terminate(); proc.wait(30)
    subprocess.run(["fusermount3", "-uz", str(MNT)], capture_output=True)


def wait(cond, secs, what, every=0.5):
    end = time.time() + secs
    while not cond():
        if time.time() > end: raise TimeoutError(f"{what}: gave up after {secs}s")
        if proc and proc.poll() is not None: raise RuntimeError(f"daemon exited with {proc.returncode}")
        time.sleep(every)


def make(name, size):
    h, p = hashlib.md5(), SRC / name
    with open(p, "wb") as f:
        while size > 0: b = os.urandom(min(size, 8 * MB)); f.write(b); h.update(b); size -= len(b)
    return h.hexdigest()


def md5(p):
    h = hashlib.md5()
    with open(p, "rb") as f:
        while b := f.read(4 * MB): h.update(b)
    return h.hexdigest()


def pending(tag):
    c = sqlite3.connect(f"file:{DIR}/data-{tag}/stratosync/xferlab-real.db?mode=ro", uri=True, timeout=10)
    try: return c.execute("select (select count(*) from file_index where status in ('dirty','uploading')) + (select count(*) from sync_queue)").fetchone()[0]
    finally: c.close()


def cloud(path=TOP):
    out = subprocess.run(["rclone", "lsjson", "-R", "--files-only", "--hash", "--drive-skip-gdocs", f"{a.remote}:{path}"], capture_output=True, text=True)
    return sorted((f["Path"], f.get("Hashes", {}).get("md5")) for f in json.loads(out.stdout or "[]"))


def everything_else():
    out = json.loads(rclone("lsjson", "-R", "--hash", f"{a.remote}:"))
    return sorted((f["Path"], f["Size"], f["ModTime"], f["ID"]) for f in out if f["Path"].split("/")[0] != TOP)


def check(what, ok, detail=""):
    results.append(ok); say("PASS" if ok else "FAIL", what, "" if ok else detail)


def step(what, fn):
    try: fn()
    except Exception as e: check(what, False, f"{type(e).__name__}: {e}")


before = everything_else(); say(f"{len(before)} existing items recorded; working in {TOP}")
big = {f"big{i}.bin": make(f"big{i}.bin", int(a.gb * 1024) * MB) for i in range(4)}
small = {f"s{i}.bin": make(f"s{i}.bin", 200_000 + i) for i in range(40)}
v1, v2 = make("doc1", 60 * MB), make("doc2", 60 * MB)
say("test files created")
W = MNT / TOP


def copy_in():
    start("a"); W.mkdir(); (W / "in").mkdir(); (W / "small").mkdir()
    with cf.ThreadPoolExecutor(3) as ex:
        list(ex.map(lambda n: shutil.copyfile(SRC / n, W / "in" / n), big))
        list(ex.map(lambda n: shutil.copyfile(SRC / n, W / "small" / n), small))
    say("copied into the mount; renaming the folder while it uploads")
    time.sleep(5); os.rename(W / "in", W / "renamed")
    wait(lambda: pending("a") == 0, 1500, "uploads", 3); say("queue is empty")
    want = sorted([(f"renamed/{n}", h) for n, h in big.items()] + [(f"small/{n}", h) for n, h in small.items()])
    got = cloud(); check("big and small files arrived intact after a folder rename", got == want,
                         f"missing {sorted(set(want) - set(got))[:4]} extra {sorted(set(got) - set(want))[:4]}")


def save_over():
    shutil.copyfile(SRC / "doc1", W / "doc"); wait(lambda: pending("a") == 0, 300, "first version", 2)
    with open(W / ".doc.new", "wb") as f: f.write((SRC / "doc2").read_bytes()); f.flush(); os.fsync(f.fileno())
    os.rename(W / ".doc.new", W / "doc"); wait(lambda: pending("a") == 0, 300, "second version", 2); time.sleep(40)
    got = [x for x in cloud() if "doc" in x[0]]
    check("saving over a file by rename", got == [("doc", v2)] and md5(W / "doc") == v2, str(got))


def other_device():
    rclone("copyto", str(SRC / "s0.bin"), f"{a.remote}:{TOP}/small/s1.bin")
    rclone("moveto", f"{a.remote}:{TOP}/small/s2.bin", f"{a.remote}:{TOP}/small/moved.bin")
    wait(lambda: (W / "small/moved.bin").exists() and md5(W / "small/s1.bin") == small["s0.bin"], 120, "changes from elsewhere", 3)
    check("changes made elsewhere show up", not (W / "small/s2.bin").exists())


def rows(tag, sql):
    c = sqlite3.connect(f"file:{DIR}/data-{tag}/stratosync/xferlab-real.db?mode=ro", uri=True, timeout=10)
    try: return c.execute(sql).fetchall()
    finally: c.close()


def folders_elsewhere():
    """New nested folders, a folder rename, and our own uploads echoed back."""
    remote = f"{a.remote}:{TOP}"
    rclone("copyto", str(SRC / "s3.bin"), f"{remote}/new/deep/er/s3.bin")
    wait(lambda: (W / "new/deep/er/s3.bin").exists(), 120, "new nested folder", 3)
    check("nested folder made elsewhere", md5(W / "new/deep/er/s3.bin") == small["s3.bin"])
    rclone("moveto", f"{remote}/new/deep", f"{remote}/new/shallow")
    wait(lambda: (W / "new/shallow/er/s3.bin").exists(), 120, "renamed folder", 3)
    wait(lambda: not (W / "new/deep").exists(), 60, "old folder name to go", 3)
    check("folder renamed elsewhere", md5(W / "new/shallow/er/s3.bin") == small["s3.bin"])
    rclone("copyto", str(SRC / "s4.bin"), f"{remote}/new/dots... and so on.bin")
    wait(lambda: (W / "new/dots... and so on.bin").exists(), 120, "name with dots", 3)
    states = rows("a", f"select status, count(*) from file_index where kind='file' and remote_path like '{TOP}/renamed/%' group by 1")
    check("our own uploads stay in the cache", states == [("cached", len(big))], str(states))
    stray = rows("a", "select count(*) from file_index f join file_index p on p.inode=f.parent_inode where p.inode=1 and f.inode!=1 and instr(f.remote_path,'/')>0")
    check("nothing misplaced in the top folder", stray == [(0,)], str(stray))


def delete_folder():
    shutil.rmtree(W / "small"); wait(lambda: pending("a") == 0, 400, "deletes", 2); time.sleep(20)
    check("deleting a folder of 40 files", not [x for x in cloud() if x[0].startswith("small/")] and not (W / "small").exists())


def copy_out():
    stop(); start("b"); t = time.time(); out = DIR / "out"; out.mkdir()
    wait(lambda: (W / "renamed").exists(), 120, "folder")
    with cf.ThreadPoolExecutor(2) as ex: list(ex.map(lambda n: shutil.copyfile(W / "renamed" / n, out / n), list(big)[:2]))
    say(f"copied out at {2 * a.gb * 1024 / (time.time() - t):.0f} MB/s")
    check("big files copied out intact", all(md5(out / n) == big[n] for n in list(big)[:2]))


def deleted_elsewhere():
    rclone("purge", "--drive-use-trash=false", f"{a.remote}:{TOP}/renamed")
    wait(lambda: not (W / "renamed").exists(), 180, "deletion", 3)
    n = (DIR / "daemon.log").read_text().count("poll error")  # any failed poll; check("folder deleted elsewhere disappears, polling goes on", n == 0, f"{n} poll errors")


try:
    for f in (copy_in, save_over, other_device, folders_elsewhere, delete_folder, copy_out, deleted_elsewhere): step(f.__name__, f)
finally:
    try: stop()
    finally:
        subprocess.run(["rclone", "purge", "--drive-use-trash=false", f"{a.remote}:{TOP}"], capture_output=True)
        time.sleep(5); check("test folder removed", TOP not in rclone("lsf", f"{a.remote}:"), "still there")
        after = everything_else(); check("nothing else on the account changed", after == before, f"{set(before) ^ set(after)}"[:300])
        for d in ("src", "out", "cache-a", "cache-b"): shutil.rmtree(DIR / d, ignore_errors=True)
print(f"\n{sum(results)} passed, {len(results) - sum(results)} failed; log: {DIR}/daemon.log"); sys.exit(not all(results))
