"""Fork RPC fixture based on tooling/fork/tests/branching_and_diff.rs."""

import importlib.util
import json
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import closing
from http.server import BaseHTTPRequestHandler, HTTPServer

import fork_diff
import indexer
from test_indexer import _addr, _h32, make_block


class TestForkDiff(unittest.TestCase):
    def setUp(self):
        head = {
            "name": "main",
            "blockNumber": "0xa",
            "blockHash": _h32(10),
            "stateRoot": _h32(0x100A),
        }
        self.diff = {
            "beforeBranch": head,
            "afterBranch": dict(head, name="experiment"),
            "accountCount": 1,
            "storageSlotCount": 1,
            "truncated": False,
            "accounts": [
                {
                    "address": _addr(1),
                    "status": "modified",
                    "balance": {"before": "0x0", "after": _h32(2**256 - 1)},
                    "nonce": {"before": 0, "after": 2**64 - 1},
                    "codeChanged": False,
                    "codeHash": {"before": _h32(1), "after": _h32(1)},
                    "storage": {_h32(7): {"before": "0x1", "after": "0x2"}},
                }
            ],
        }
        requests = []
        diff = self.diff

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                msg = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                requests.append((msg["method"], msg["params"]))
                result = "0x1" if msg["method"] == "eth_chainId" else diff
                self.send_response(200)
                self.end_headers()
                self.wfile.write(
                    json.dumps({"jsonrpc": "2.0", "id": 1, "result": result}).encode()
                )

            def log_message(self, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.url = f"http://127.0.0.1:{server.server_port}"
        self.requests = requests

    def capture(self, store):
        return fork_diff.capture(store, self.url, "main", "experiment")

    def exercise(self, backend):
        with closing(indexer.AnalyticsStore(":memory:", backend)) as store:
            store.ensure_chain_id(1)
            block = make_block(
                10,
                _h32(10),
                _h32(9),
                state_diffs=[
                    {
                        "address": _addr(1),
                        "removed": False,
                        "removedStorage": False,
                        "storage": {_h32(7): "0x1"},
                        "balance": "0x0",
                        "nonce": 0,
                        "codeHash": _h32(1),
                    }
                ],
            )
            store.apply_chain_committed(1, [block])
            first = self.capture(store)
            self.assertEqual(
                self.requests,
                [("eth_chainId", []), ("ethrex_branchDiff", ["main", "experiment"])],
            )
            self.assertEqual(first, self.capture(store))
            self.assertEqual(
                store.execute_query("""
                SELECT s.value_hex, f.after_value, a.after_nonce, a.after_balance
                FROM fork_storage f JOIN fork_accounts a USING (run_id,address)
                JOIN fork_runs r USING (run_id)
                JOIN storage_diffs s ON s.block_hash=r.before_hash
                    AND s.address=f.address AND s.slot=f.slot
            """),
                [("0x1", "0x2", str(2**64 - 1), _h32(2**256 - 1))],
            )
            self.diff["accounts"][0]["balance"]["after"] = "0x3"
            self.assertNotEqual(first, self.capture(store))
            self.assertEqual(store.execute_query("SELECT COUNT(*) FROM blocks"), [(1,)])
            self.assertEqual(
                store.execute_query("SELECT COUNT(*) FROM storage_diffs"), [(1,)]
            )

    def test_cli_persists_after_exit(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = f"{tmp}/experiment.sqlite"
            result = subprocess.run(
                [
                    sys.executable,
                    fork_diff.__file__,
                    "main",
                    "experiment",
                    "--rpc",
                    self.url,
                    "--db",
                    path,
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            with closing(sqlite3.connect(path)) as db:
                self.assertEqual(
                    db.execute(
                        "SELECT run_id, before_value, after_value FROM fork_storage"
                    ).fetchall(),
                    [(result.stdout.strip(), "0x1", "0x2")],
                )

    def test_sqlite(self):
        self.exercise("sqlite")

    @unittest.skipUnless(importlib.util.find_spec("duckdb"), "optional duckdb")
    def test_duckdb(self):
        self.exercise("duckdb")

    def test_refuse_partial_wrong_chain_and_rollback_duplicates(self):
        with closing(indexer.AnalyticsStore(":memory:", "sqlite")) as store:
            self.capture(store)
            self.assertIsNone(store.get_chain_id())
            for key, value in [
                ("truncated", True),
                ("storageSlotCount", 0),
                ("accountCount", 2),
            ]:
                old = self.diff[key]
                self.diff[key] = value
                with self.assertRaises(ValueError):
                    self.capture(store)
                self.diff[key] = old
            self.diff.update(accountCount=2, storageSlotCount=2)
            self.diff["accounts"] *= 2
            with self.assertRaises(sqlite3.IntegrityError):
                self.capture(store)
            self.assertEqual(
                store.execute_query("SELECT COUNT(*) FROM fork_runs"), [(1,)]
            )
            self.assertEqual(
                store.execute_query("SELECT COUNT(*) FROM fork_accounts"), [(1,)]
            )
            store.ensure_chain_id(2)
            with self.assertRaisesRegex(ValueError, "differs"):
                self.capture(store)

    @unittest.skipUnless(importlib.util.find_spec("websockets"), "optional websockets")
    def test_live_transitions(self):
        from websockets.sync.server import serve

        methods = []

        def handle(ws):
            for raw in ws:
                req = json.loads(raw)
                method = req["method"]
                methods.append(method)
                if method == "eth_chainId":
                    value = "0x1"
                elif method == "eth_subscribe":
                    self.assertEqual(req["params"], ["newHeads"])
                    value = "0x1"
                else:
                    self.assertEqual(req["params"], ["main", "experiment"])
                    count = methods.count("ethrex_branchDiff")
                    if count <= 2:
                        # Notifications while a request is in flight must force a refresh.
                        ws.send(
                            json.dumps(
                                {
                                    "jsonrpc": "2.0",
                                    "method": "eth_subscription",
                                    "params": {
                                        "subscription": "0x1",
                                        "result": {"hash": _h32(count)},
                                    },
                                }
                            )
                        )
                    if count == 3:
                        self.diff["accounts"][0]["nonce"]["after"] = 7
                    if count == 4:
                        # Idle refresh detects a return to the original unmined state.
                        self.diff["accounts"][0]["nonce"]["after"] = 2**64 - 1
                    if count > 4:
                        self.diff["truncated"] = True
                    value = self.diff
                ws.send(
                    json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": value})
                )

                if method == "eth_chainId" and self.diff["truncated"]:
                    return

        with serve(handle, "127.0.0.1", 0) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            url = f"http://127.0.0.1:{server.socket.getsockname()[1]}"
            with closing(indexer.AnalyticsStore(":memory:", "sqlite")) as store:
                with closing(
                    fork_diff.watch(store, url, "main", "experiment", 0.05)
                ) as events:
                    a, b, c = (next(events) for _ in range(3))
                    self.assertEqual([a["seq"], b["seq"], c["seq"]], [0, 1, 2])
                    self.assertEqual(a["run_id"], c["run_id"])
                    self.assertNotEqual(a["run_id"], b["run_id"])
                    with self.assertRaisesRegex(ValueError, "incomplete"):
                        next(events)
                self.assertEqual(
                    store.execute_query(
                        "SELECT seq, run_id FROM fork_events ORDER BY seq"
                    ),
                    [(e["seq"], e["run_id"]) for e in (a, b, c)],
                )
                self.assertEqual(
                    store.execute_query("SELECT count(*) FROM fork_runs"), [(2,)]
                )
                self.assertEqual(
                    store.execute_query("SELECT count(*) FROM blocks"), [(0,)]
                )

    @unittest.skipUnless(importlib.util.find_spec("websockets"), "optional websockets")
    def test_reconnect_then_chain_change(self):
        from websockets.sync.server import serve

        connections = []

        def handle(ws):
            connections.append(ws)
            comparisons = 0
            for raw in ws:
                req = json.loads(raw)
                method = req["method"]
                if method == "eth_chainId":
                    value = "0x2" if comparisons == 2 else "0x1"
                elif method == "eth_subscribe":
                    value = "0x1"
                else:
                    comparisons += 1
                    value = self.diff
                ws.send(
                    json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": value})
                )
                if (
                    method == "eth_chainId"
                    and comparisons
                    and (len(connections) == 1 or comparisons == 2)
                ):
                    return

        with serve(handle, "127.0.0.1", 0) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            url = f"http://127.0.0.1:{server.socket.getsockname()[1]}"
            with closing(indexer.AnalyticsStore(":memory:", "sqlite")) as store:
                with closing(
                    fork_diff.watch(store, url, "main", "experiment", 0.05)
                ) as events:
                    first = next(events)
                    with self.assertRaisesRegex(ValueError, "chain changed"):
                        next(events)
                self.assertEqual(len(connections), 2)
                self.assertEqual(
                    store.execute_query("SELECT run_id FROM fork_events"),
                    [(first["run_id"],)],
                )
