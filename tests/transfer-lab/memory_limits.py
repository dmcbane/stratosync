#!/usr/bin/env python3
"""Compare memory limits for the service: copy big files in and out while
measuring how much time the service spends stalled for lack of memory.

systemd-oomd kills a service whose session is stalled >50% for 20 s, so the
"stalled" column is what matters.

  memory_limits.py --daemon target/release/stratosyncd [--old OLD_DAEMON] [--seconds 20]

--old also deletes 400 files at once with both builds, which is what made
older versions start hundreds of rclone processes.

Stops early if the whole session gets close to that limit.
"""
import argparse, os, shutil, subprocess, sys, threading, time
from pathlib import Path
from lab import Lab

CG = Path(f"/sys/fs/cgroup/user.slice/user-{os.getuid()}.slice/user@{os.getuid()}.service")
GB = 1 << 30
OLD, NEW = ["MemoryHigh=512M", "MemoryMax=1G"], ["MemoryMax=2G"]


def stalled_us(cg): return int((cg / "memory.pressure").read_text().splitlines()[1].split("total=")[1])
def avg10(cg): return float((cg / "memory.pressure").read_text().splitlines()[1].split("avg10=")[1].split()[0])


def run(name, props, daemon, root, seconds, burst=False):
    unit = f"xferlab-mem-{time.time_ns()}.service"
    lab = Lab(unit.split(".")[0], daemon, root, quota="60 GiB"); stop = threading.Event(); moved = [0]
    env = [f"--setenv={k}={v}" for k, v in lab.env().items() if v != os.environ.get(k)]
    lab.set("nohash", 1)
    big = lab.remote / "big.bin"
    with open("/dev/urandom", "rb") as r, open(big, "wb") as w:
        for _ in range(1 if burst else 48): w.write(r.read(1 << 26))          # 3 GB
    if burst:
        for i in range(400): lab.seed(f"many/{i}", b"x")
        lab.set("hold.deletefile", 2)   # a delete over the network takes seconds
    subprocess.run(["systemd-run", "--user", "--quiet", f"--unit={unit}", *[f"-p{p}" for p in props], *env, daemon], check=True)
    try:
        lab.wait(lab.mounted, 15, "mount did not come up")
        cg = next(CG.glob(f"**/{unit}"))

        def pump(src, dst):
            try:
                with open(src, "rb") as r, open(dst, "wb") as w:
                    while not stop.is_set() and (b := r.read(1 << 20)): w.write(b); moved[0] += len(b)
            except OSError as e:
                if not stop.is_set(): print(f"  copy failed: {e}"); stop.set()

        def copy_in(k):
            i = 0
            while not stop.is_set():
                pump(big, lab.mnt / f"in{k}-{i}.bin"); i += 1
        def delete_all():
            for f in names: (lab.mnt / "many" / f).unlink(missing_ok=True)
        if burst: names = os.listdir(lab.mnt / "many")
        jobs = [threading.Thread(target=delete_all)] if burst else [threading.Thread(target=copy_in, args=(k,)) for k in range(3)]
        if not burst: jobs.append(threading.Thread(target=pump, args=(lab.mnt / "big.bin", "/dev/null")))
        t0, s0, peak, worst, procs = time.time(), stalled_us(cg), 0, 0.0, 0
        for j in jobs: j.start()
        while time.time() - t0 < seconds:
            time.sleep(0.5)
            if not cg.exists(): print(f"{name:<34} KILLED after {time.time() - t0:.0f}s: worst avg10 {worst:.1f}%, peak {peak / GB:.2f} GB"); return
            peak = max(peak, int((cg / "memory.current").read_text())); worst = max(worst, avg10(cg))
            procs = max(procs, int((cg / "pids.current").read_text()))
            if avg10(CG) > 30: print("  session pressure too high, stopping early"); break
        el = time.time() - t0; s = (stalled_us(cg) - s0) / 1e6
        events = dict(l.split() for l in (cg / "memory.events").read_text().splitlines())
        print(f"{name:<34} stalled {100 * s / el:5.1f}%  worst avg10 {worst:5.1f}%  peak {peak / GB:.2f} GB  "
              f"tasks {procs}  moved {moved[0] / GB:.1f} GB in {el:.0f}s  oom_kill={events['oom_kill']} high={events['high']} max={events['max']}", flush=True)
    finally:
        stop.set(); subprocess.run(["systemctl", "--user", "kill", "-sKILL", unit], capture_output=True)
        subprocess.run(["fusermount3", "-uz", str(lab.mnt)], capture_output=True)
        subprocess.run(["systemctl", "--user", "reset-failed", unit], capture_output=True)
        time.sleep(1); shutil.rmtree(lab.dir, ignore_errors=True)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(); ap.add_argument("--daemon", required=True); ap.add_argument("--old"); ap.add_argument("--seconds", type=int, default=20)
    a = ap.parse_args(); root = Path("target/transfer-lab/mem").resolve(); shutil.rmtree(root, ignore_errors=True)
    new = str(Path(a.daemon).resolve())
    if a.old:
        run("delete 400, old build, old limits", OLD, str(Path(a.old).resolve()), root, a.seconds, True)
        run("delete 400, new build, old limits", OLD, new, root, a.seconds, True)
        run("delete 400, new build, new limits", NEW, new, root, a.seconds, True)
    else:
        run("big files, old limits", OLD, new, root, a.seconds); run("big files, new limits", NEW, new, root, a.seconds)
