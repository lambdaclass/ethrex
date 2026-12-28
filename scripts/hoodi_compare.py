"""Run against a local blood-eth 344030c checkout with its built binary.

python3 scripts/hoodi_compare.py /path/to/blood-eth /path/to/ethrex [--p2p]
Uses upstream's fixed ports. Run once per fresh dataset, on an isolated host.
"""

import argparse
import hashlib
import json
import signal
import sys
import time
from pathlib import Path
from statistics import median
from tempfile import TemporaryDirectory


def call(address, data):
    return [{"to": address, "data": data}, "latest"]


def kzg_params(vector):
    commitment = bytes.fromhex(vector["commitment"][2:])
    digest = "01" + hashlib.sha256(commitment).hexdigest()[2:]
    data = digest + "".join(vector[k][2:] for k in ("z", "y", "commitment", "proof"))
    return call("0x" + "0" * 39 + "a", "0x" + data)


def wait_head(h, proc, url, expected):
    start = time.perf_counter()
    while proc.poll() is None and time.perf_counter() - start < 30:
        try:
            block = h.rpc(url, "eth_getBlockByNumber", ["latest", False], timeout=2)
        except OSError:
            time.sleep(0.001)
            continue
        if block and block["hash"] == expected:
            return
        time.sleep(0.001)
    raise RuntimeError(f"{url} failed to reach {expected}, exit={proc.poll()}")


def run(h, args, work):
    payloads = json.loads(h.PAYLOADS.read_text())
    tip = payloads[-1]
    vectors = {
        v["name"]: v["input"]
        for v in json.loads((h.ROOT / "tests/kzg-point-evaluation.json").read_text())
        if v["output"]
    }
    probes = {
        "beacon": (
            call(
                "0x000f3df6d732807ef1319fb7b8bb8522d0beac02",
                f"0x{int(tip['payload']['timestamp'], 16):064x}",
            ),
            tip["beacon"],
        ),
    }
    for label, case in (("identity", "1_5"), ("pairing", "2_5")):
        probes[label] = (
            kzg_params(vectors["verify_kzg_proof_case_correct_proof_" + case]),
            "0x"
            + f"{4096:064x}"
            + "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001",
        )
    commands = {}
    clients = {}
    processes = {}
    try:
        order = [("blood", 19855, 19855), ("ethrex", 19906, 19907)]
        if args.ethrex_first:
            order.reverse()
        for name, port, auth in order:
            data = work / name
            data.mkdir()
            secret = data / "jwt.hex"
            secret.write_text(("11" if name == "blood" else "33") * 32)
            if name == "blood":
                cmd = [h.BLOOD, "node", str(data), str(port), str(secret)]
            else:
                cmd = [
                    str(args.ethrex.resolve()),
                    "--network",
                    "hoodi",
                    "--datadir",
                    str(data),
                    "--http.addr",
                    "127.0.0.1",
                    "--http.port",
                    str(port),
                    "--authrpc.addr",
                    "127.0.0.1",
                    "--authrpc.port",
                    str(auth),
                    "--authrpc.jwtsecret",
                    str(secret),
                    "--p2p.port",
                    "31706",
                    "--discovery.port",
                    "31706",
                    "--syncmode",
                    "full",
                ]
                if not args.p2p:
                    cmd.append("--p2p.disabled")
            commands[name] = cmd
            proc = processes[name] = h.start(cmd, work / (name + ".log"))
            clients[name] = {
                "http": f"http://127.0.0.1:{port}",
                "auth": f"http://127.0.0.1:{auth}",
                "secret": h.secret_of(secret),
                "pid": proc.pid,
            }
            wait_head(
                h, proc, clients[name]["http"], payloads[0]["payload"]["parentHash"]
            )

        rpc = h.rpc
        samples = {c["auth"]: [] for c in clients.values()}

        def timed(url, method, params, *pos, **kw):
            start = time.perf_counter_ns()
            value = rpc(url, method, params, *pos, **kw)
            if method.startswith("engine_"):
                samples[url].append((time.perf_counter_ns() - start) / 1e6)
            elif method == "eth_getBlockByNumber":
                height = (len(next(iter(samples.values()))) - 1) // 2
                if (
                    value["hash"].lower()
                    != payloads[height - 1]["payload"]["blockHash"].lower()
                ):
                    raise RuntimeError(f"{url} wrong canonical hash at {height}")
            return value

        h.rpc = timed
        result = h.import_chain(clients, payloads)["clients"]
        h.rpc = rpc
        latencies = h.bench_rpc(clients)
        for name, client in clients.items():
            row = result[name]
            times = samples[client["auth"]][1:]
            for label, check in [
                ("empty", lambda g: g == 0),
                ("heavy", lambda g: g > 30_000_000),
            ]:
                indices = [i for i, p in enumerate(payloads) if check(p["gas"])]
                row[label + "_np_fcu_ms"] = [
                    median(times[2 * i + j] for i in indices) for j in (0, 1)
                ]
            row["rpc_ms"] = latencies[name]
            url = client["http"]
            for label, (params, expected) in probes.items():
                durations = []
                for _ in range(120):
                    start = time.perf_counter_ns()
                    value = rpc(url, "eth_call", params)
                    durations.append((time.perf_counter_ns() - start) / 1e6)
                    if value != expected:
                        raise ValueError((name, label, value, expected))
                row["rpc_ms"][label] = median(durations[20:])
            address = "0x" + "0" * 39 + "1"
            for label, method, params in [
                ("balance", "eth_getBalance", [address, "latest"]),
                ("call", "eth_call", call(address, "0x")),
                ("beacon", "eth_call", probes["beacon"][0]),
            ]:
                for n in (1, 4):
                    stats = h.throughput(url, method, params, args.seconds, n)
                    if stats["errors"] or not stats["ok"]:
                        raise RuntimeError(stats)
                    row[f"{label}_{n}_rps"] = stats["per_sec"]

        # Keep both imported clients running for all RPC measurements.
        for name, proc in processes.items():
            h.stop(proc)
            result[name]["exit"] = proc.returncode
            if proc.returncode != 0 and not (
                name == "blood" and proc.returncode == -signal.SIGTERM
            ):
                raise RuntimeError(
                    f"{name} unexpected shutdown status {proc.returncode}"
                )
        for name, client in clients.items():
            row = result[name]
            url = client["http"]
            for conn in h._CONNECTIONS.values():
                conn.close()
            h._CONNECTIONS.clear()
            start = time.perf_counter_ns()
            proc = processes[name] = h.start(
                commands[name], work / (name + "-restart.log")
            )
            wait_head(h, proc, url, tip["payload"]["blockHash"])
            row["restart_ms"] = (time.perf_counter_ns() - start) / 1e6
            time.sleep(3)
            status = Path(f"/proc/{proc.pid}/status").read_text()
            row["idle_mib"] = int(status.split("VmRSS:")[1].split()[0]) / 1024
        print(
            json.dumps(
                dict(
                    binary=args.ethrex.name,
                    p2p=args.p2p,
                    ethrex_first=args.ethrex_first,
                    **result,
                )
            ),
            flush=True,
        )
    except Exception:
        for log in work.glob("*.log"):
            print(log, log.read_text(errors="replace")[-1500:], file=sys.stderr)
        raise
    finally:
        for proc in processes.values():
            h.stop(proc)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("blood", type=Path)
    parser.add_argument("ethrex", type=Path)
    parser.add_argument("--p2p", action="store_true")
    parser.add_argument("--ethrex-first", action="store_true")
    parser.add_argument("--seconds", type=float, default=2)
    args = parser.parse_args()
    sys.path.insert(0, str(args.blood.resolve() / "bench"))
    import head_to_head

    with TemporaryDirectory(dir=".") as directory:
        run(head_to_head, args, Path(directory).resolve())
