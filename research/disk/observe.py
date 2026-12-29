"""Optional Linux sampler for a future isolated sync. Never open database files."""
import argparse
import os
import stat
import time
from pathlib import Path


def usage(root):
    seen = set()
    logical = allocated = skipped = 0
    stack = [root]
    while stack:
        try:
            with os.scandir(stack.pop()) as entries:
                for e in entries:
                    try:
                        s = e.stat(follow_symlinks=False)
                    except FileNotFoundError:
                        skipped += 1
                        continue
                    if stat.S_ISDIR(s.st_mode):
                        stack.append(e.path)
                    elif stat.S_ISREG(s.st_mode):
                        identity = (s.st_dev, s.st_ino)
                        if identity not in seen:
                            seen.add(identity)
                            logical += s.st_size
                            allocated += s.st_blocks * 512
        except FileNotFoundError:
            skipped += 1
    return logical, allocated, skipped


def sample(root, pid, interval):
    io = Path(f"/proc/{pid}/io")
    print("unix_s\tlogical\tallocated\tfs_available\twchar\twrite_bytes\tcancelled_write_bytes\traces", flush=True)
    while True:
        try:
            counters = {k.rstrip(":"): int(v) for k, v in
                        (line.split() for line in io.read_text().splitlines())}
        except (FileNotFoundError, ProcessLookupError):
            return
        start = time.monotonic()
        logical, allocated, skipped = usage(root)
        fs = os.statvfs(root)
        print(time.time(), logical, allocated, fs.f_bavail * fs.f_frsize,
              counters["wchar"], counters["write_bytes"], counters["cancelled_write_bytes"],
              skipped, sep="\t", flush=True)
        time.sleep(max(0.1, interval - (time.monotonic() - start)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="existing execution datadir")
    parser.add_argument("pid", type=int, help="ethrex PID")
    parser.add_argument("--interval", type=float, default=5)
    args = parser.parse_args()
    sample(args.root, args.pid, args.interval)
