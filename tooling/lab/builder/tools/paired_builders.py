"""Compare order selection with pinned rbuilder. Never use this IPC setup to compare speed."""

import argparse
import json
import subprocess
import tempfile
from pathlib import Path


def upstream(args, path, name):
    with tempfile.TemporaryDirectory() as directory:
        socket = Path(directory) / "state.sock"
        cmd = [args.replay, "orders", "provide", path, socket, args.headers]
        with subprocess.Popen(cmd, stdout=subprocess.PIPE) as server:
            try:
                data = server.stdout.readline()
                if not data:
                    raise RuntimeError("no witness input")
                cmd = [args.driver, args.config, name, socket]
                raw = subprocess.check_output(cmd, input=data, timeout=60)
                if server.wait(timeout=10):
                    raise RuntimeError("witness provider failed")
            finally:
                if server.poll() is None:
                    server.terminate()
    result = raw.splitlines()[-1]
    scored = subprocess.check_output(
        [args.replay, "orders", "score", path], input=result
    )
    return {**json.loads(scored), "errors": json.loads(result)["simulation_errors"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("replay")
    parser.add_argument("driver")
    parser.add_argument("config")
    parser.add_argument("headers", type=Path)
    parser.add_argument("traces", type=Path, nargs="+")
    args = parser.parse_args()
    for path in args.traces:
        offline = subprocess.check_output([args.replay, "orders", "compare", path, "0"])
        row = json.loads(offline)
        if not row["active"]:
            continue
        record = {"case": path.stem, "active": row["active"], "ethrex": row["results"]}
        for name in ("mp-ordering", "mgp-ordering", "parallel"):
            record[name] = upstream(args, path, name)
        print(json.dumps(record, separators=(",", ":")), flush=True)


if __name__ == "__main__":
    main()
