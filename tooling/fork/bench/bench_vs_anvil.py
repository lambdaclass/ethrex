#!/usr/bin/env python3
"""Head-to-head benchmark suite: `ethrex fork` vs `anvil` (Foundry 1.5.1 maxperf)."""

import concurrent.futures
import json
import os
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

ETHREX = os.environ.get("ETHREX_BIN", str(Path(__file__).resolve().parents[3] / "target/release/ethrex"))
ANVIL = os.path.expanduser("~/.foundry/bin/anvil")
FORGE = os.path.expanduser("~/.foundry/bin/forge")
CAST = os.path.expanduser("~/.foundry/bin/cast")

ACCT0 = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"
PK0 = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def rpc(url: str, method: str, params=None):
    if params is None:
        params = []
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read())
    if "error" in data:
        raise RuntimeError(f"RPC {method} error: {data['error']}")
    return data["result"]


def wait_ready(url: str, proc: subprocess.Popen, timeout: float = 10.0) -> float:
    t0 = time.perf_counter()
    deadline = t0 + timeout
    while time.perf_counter() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"process exited early with code {proc.returncode}")
        try:
            rpc(url, "eth_chainId")
            return (time.perf_counter() - t0) * 1000.0
        except Exception:
            time.sleep(0.002)
    raise TimeoutError(f"server at {url} did not become ready in {timeout}s")


def compile_bench_contract(workdir: Path) -> tuple[str, str, str, str]:
    (workdir / "src").mkdir(parents=True, exist_ok=True)
    (workdir / "foundry.toml").write_text('[profile.default]\nsrc = "src"\nout = "out"\nlibs = []\n')
    (workdir / "src/Bench.sol").write_text(
        """// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract Bench {
    mapping(uint256 => uint256) public slots;
    uint256 public counter;

    function heavyCompute(uint256 iters) external pure returns (uint256 acc) {
        acc = 0x123456789abcdef;
        unchecked {
            for (uint256 i = 0; i < iters; i++) {
                acc = uint256(keccak256(abi.encodePacked(acc, i))) ^ (acc >> 3) + (i * 17);
            }
        }
    }

    function dirtyWrite(uint256 start, uint256 count) external {
        unchecked {
            for (uint256 i = 0; i < count; i++) {
                slots[start + i] = start + i + 1;
            }
            counter += count;
        }
    }

    function bump() external returns (uint256) {
        unchecked {
            counter += 1;
            return counter;
        }
    }
}
"""
    )
    subprocess.run([FORGE, "build"], cwd=workdir, check=True, stdout=subprocess.DEVNULL)
    artifact = json.loads((workdir / "out/Bench.sol/Bench.json").read_text())
    bytecode = artifact["bytecode"]["object"]
    call_heavy = subprocess.check_output([CAST, "calldata", "heavyCompute(uint256)", "2000"], text=True).strip()
    call_dirty = subprocess.check_output([CAST, "calldata", "dirtyWrite(uint256,uint256)", "0", "200"], text=True).strip()
    call_bump = subprocess.check_output([CAST, "calldata", "bump()"], text=True).strip()
    return bytecode, call_heavy, call_dirty, call_bump


def bench_cold_boot(cmd_builder, runs: int = 7) -> float:
    times = []
    for _ in range(runs):
        port = free_port()
        url = f"http://127.0.0.1:{port}"
        proc = subprocess.Popen(cmd_builder(port), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            ms = wait_ready(url, proc)
            times.append(ms)
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
    return statistics.median(times)


def run_suite(name: str, cmd_builder, bytecode: str, call_heavy: str, call_dirty: str, call_bump: str, is_ethrex: bool):
    print(f"\n--- Benchmarking {name} ---")
    boot_ms = bench_cold_boot(cmd_builder)
    print(f"  1. Cold boot -> first RPC:        {boot_ms:.2f} ms (median of 7)")

    port = free_port()
    url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(cmd_builder(port), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_ready(url, proc)

        # Deploy Bench contract
        txh = rpc(url, "eth_sendTransaction", [{"from": ACCT0, "data": bytecode, "gas": "0x500000"}])
        rec = None
        for _ in range(100):
            rec = rpc(url, "eth_getTransactionReceipt", [txh])
            if rec is not None:
                break
            time.sleep(0.005)
        contract = rec["contractAddress"]

        # Measure gas of heavyCompute(2000)
        gas_hex = rpc(url, "eth_estimateGas", [{"from": ACCT0, "to": contract, "data": call_heavy}])
        heavy_gas = int(gas_hex, 16)

        # 2. Single-thread heavy eth_call throughput (warm)
        for _ in range(5):
            rpc(url, "eth_call", [{"from": ACCT0, "to": contract, "data": call_heavy}, "latest"])
        iters = 40
        t0 = time.perf_counter()
        for _ in range(iters):
            rpc(url, "eth_call", [{"from": ACCT0, "to": contract, "data": call_heavy}, "latest"])
        dt = time.perf_counter() - t0
        single_ms = (dt / iters) * 1000.0
        single_mgas_s = (heavy_gas * iters) / (dt * 1e6)
        print(f"  2. Heavy eth_call (1T, {heavy_gas:,} gas): {single_ms:.2f} ms/call  ({single_mgas_s:.1f} MGas/s)")

        # 3. 16-way concurrent heavy eth_call throughput (all cores)
        par_calls = 64
        t0 = time.perf_counter()
        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            futs = [
                pool.submit(rpc, url, "eth_call", [{"from": ACCT0, "to": contract, "data": call_heavy}, "latest"])
                for _ in range(par_calls)
            ]
            for f in futs:
                f.result()
        dt_par = time.perf_counter() - t0
        par_mgas_s = (heavy_gas * par_calls) / (dt_par * 1e6)
        print(f"  3. Heavy eth_call (16T concurrent):    {par_mgas_s:.1f} MGas/s ({dt_par*1000:.1f} ms for {par_calls} calls)")

        # 4. Automine state-mutating tx throughput (200 txs -> 200 blocks)
        tx_count = 200
        t0 = time.perf_counter()
        for _ in range(tx_count):
            rpc(url, "eth_sendTransaction", [{"from": ACCT0, "to": contract, "data": call_bump, "gas": "0x30000"}])
        dt_tx = time.perf_counter() - t0
        tps = tx_count / dt_tx
        print(f"  4. Automine sendTx (200 blocks):       {tps:.1f} tx/s ({(dt_tx/tx_count)*1000:.2f} ms/block)")

        # 5. Snapshot + Dirty 200 SSTOREs + Revert (50 cycles)
        # First dirty 200 slots once so base state has active storage
        rpc(url, "eth_sendTransaction", [{"from": ACCT0, "to": contract, "data": call_dirty, "gas": "0x500000"}])
        snap_cycles = 100
        t0 = time.perf_counter()
        for _ in range(snap_cycles):
            sid = rpc(url, "evm_snapshot")
            rpc(url, "eth_sendTransaction", [{"from": ACCT0, "to": contract, "data": call_bump, "gas": "0x30000"}])
            rpc(url, "evm_revert", [sid])
        dt_snap = time.perf_counter() - t0
        print(f"  5. snapshot+tx+revert (100 cycles):    {(dt_snap/snap_cycles)*1000:.2f} ms/cycle")

        # 6. Pure snapshot + revert latency (200 cycles over dirty state)
        pure_cycles = 200
        t0 = time.perf_counter()
        for _ in range(pure_cycles):
            sid = rpc(url, "evm_snapshot")
            rpc(url, "evm_revert", [sid])
        dt_pure = time.perf_counter() - t0
        print(f"  6. Pure evm_snapshot+revert (200x):    {(dt_pure/pure_cycles)*1000:.3f} ms/pair")

        # 7. Fast-forward anvil_mine(5000)
        t0 = time.perf_counter()
        rpc(url, "anvil_mine", [5000])
        dt_mine = (time.perf_counter() - t0) * 1000.0
        print(f"  7. anvil_mine(5000) fast-forward:      {dt_mine:.2f} ms")

        # 8. Ethrex-exclusive: Parallel Rayon ethrex_simulateBranches (16 branches in 1 RPC!)
        par_branch_mgas = None
        if is_ethrex:
            branches = [
                {"label": f"b{i}", "transactions": [{"from": ACCT0, "to": contract, "data": call_heavy}]}
                for i in range(16)
            ]
            # warm
            rpc(url, "ethrex_simulateBranches", [branches, "latest"])
            t0 = time.perf_counter()
            for _ in range(4):
                rpc(url, "ethrex_simulateBranches", [branches, "latest"])
            dt_br = time.perf_counter() - t0
            par_branch_mgas = (heavy_gas * 16 * 4) / (dt_br * 1e6)
            print(f"  8. [Ethrex] simulateBranches (16x):    {par_branch_mgas:.1f} MGas/s ({(dt_br/4)*1000:.2f} ms per 16-branch wave)")

        return {
            "name": name,
            "boot_ms": boot_ms,
            "heavy_gas": heavy_gas,
            "single_ms": single_ms,
            "single_mgas_s": single_mgas_s,
            "par_mgas_s": par_mgas_s,
            "tps": tps,
            "snap_tx_rev_ms": (dt_snap / snap_cycles) * 1000.0,
            "pure_snap_rev_ms": (dt_pure / pure_cycles) * 1000.0,
            "mine_5000_ms": dt_mine,
            "par_branch_mgas": par_branch_mgas,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()




def run_ipc_bench(name, cmd_fn, ipc_path):
    if os.path.exists(ipc_path):
        os.unlink(ipc_path)
    port = free_port()
    proc = subprocess.Popen(cmd_fn(port, ipc_path), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        t0 = time.perf_counter()
        sock = None
        while time.perf_counter() - t0 < 5.0:
            if os.path.exists(ipc_path):
                try:
                    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    s.connect(ipc_path)
                    sock = s
                    break
                except OSError:
                    pass
            time.sleep(0.005)
        if sock is None:
            raise RuntimeError(f"{name}: IPC socket never became ready")
        rfile = sock.makefile("rb")

        def ipc_rpc(method, params=None, rid=1):
            sock.sendall((json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or []}) + "\n").encode())
            resp = json.loads(rfile.readline().decode())
            if "error" in resp:
                raise RuntimeError(f"IPC {method}: {resp}")
            return resp["result"]

        accts = ipc_rpc("eth_accounts")
        a0, a1 = accts[0], accts[1]
        for _ in range(20):
            s = ipc_rpc("evm_snapshot")
            ipc_rpc("evm_revert", [s])

        n = 1000
        t0 = time.perf_counter()
        for i in range(n):
            s = ipc_rpc("evm_snapshot", [], i * 2 + 1)
            ipc_rpc("evm_revert", [s], i * 2 + 2)
        dt_sr = time.perf_counter() - t0

        m = 300
        t0 = time.perf_counter()
        for i in range(m):
            ipc_rpc("eth_sendTransaction", [{"from": a0, "to": a1, "value": "0x1"}], i + 1)
        dt_tx = time.perf_counter() - t0

        rfile.close()
        sock.close()
        sr_ms = (dt_sr / n) * 1000.0
        tx_s = m / dt_tx
        print(f"  [IPC {name}] Pure snapshot+revert: {sr_ms:.4f} ms/pair | Automine sendTx: {tx_s:.1f} tx/s")
        return sr_ms, tx_s
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
        if os.path.exists(ipc_path):
            os.unlink(ipc_path)


def main():
    with tempfile.TemporaryDirectory(prefix="ethrex-bench-") as tmp:
        bytecode, call_heavy, call_dirty, call_bump = compile_bench_contract(Path(tmp))
        anvil_res = run_suite(
            "anvil 1.5.1 (maxperf)",
            lambda p: [ANVIL, "--port", str(p), "--silent"],
            bytecode,
            call_heavy,
            call_dirty,
            call_bump,
            False,
        )
        ethrex_res = run_suite(
            "ethrex fork (release)",
            lambda p: [ETHREX, "fork", "--port", str(p), "--silent"],
            bytecode,
            call_heavy,
            call_dirty,
            call_bump,
            True,
        )

        print("\n--- Benchmarking Unix Domain Socket IPC ---")
        a_ipc_sr, a_ipc_tx = run_ipc_bench(
            "anvil 1.5.1",
            lambda p, ipc: [ANVIL, "--port", str(p), "--ipc", ipc, "--silent"],
            os.path.join(tmp, "anvil.ipc"),
        )
        e_ipc_sr, e_ipc_tx = run_ipc_bench(
            "ethrex fork",
            lambda p, ipc: [ETHREX, "fork", "--port", str(p), "--ipc", ipc, "--silent"],
            os.path.join(tmp, "ethrex.ipc"),
        )

        print("\n================ HEAD-TO-HEAD SUMMARY ================")
        rows = [
            ("Cold boot -> RPC (ms, lower=better)", anvil_res["boot_ms"], ethrex_res["boot_ms"], False),
            ("Heavy eth_call 1T (MGas/s, higher=better)", anvil_res["single_mgas_s"], ethrex_res["single_mgas_s"], True),
            ("Heavy eth_call 16T (MGas/s, higher=better)", anvil_res["par_mgas_s"], ethrex_res["par_mgas_s"], True),
            ("Automine sendTx HTTP (tx/s, higher=better)", anvil_res["tps"], ethrex_res["tps"], True),
            ("Automine sendTx IPC (tx/s, higher=better)", a_ipc_tx, e_ipc_tx, True),
            ("snapshot+tx+revert (ms, lower=better)", anvil_res["snap_tx_rev_ms"], ethrex_res["snap_tx_rev_ms"], False),
            ("Pure snapshot+revert HTTP (ms, lower=better)", anvil_res["pure_snap_rev_ms"], ethrex_res["pure_snap_rev_ms"], False),
            ("Pure snapshot+revert IPC (ms, lower=better)", a_ipc_sr, e_ipc_sr, False),
            ("anvil_mine(5000) (ms, lower=better)", anvil_res["mine_5000_ms"], ethrex_res["mine_5000_ms"], False),
        ]
        for label, a, e, higher_better in rows:
            ratio = (e / a) if higher_better else (a / e)
            print(f"{label:44s} | anvil: {a:8.2f} | ethrex: {e:8.2f} | {ratio:5.2f}x")
        if ethrex_res["par_branch_mgas"]:
            print(f"{'[Ethrex-only] simulateBranches 16x (MGas/s)':44s} | anvil:      N/A | ethrex: {ethrex_res['par_branch_mgas']:8.2f} |")


if __name__ == "__main__":
    main()
