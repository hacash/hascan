"""Start a file-backed Hascan binary with no peers and replay historical blocks."""
import configparser
import contextlib
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

BLOCKS = Path(__file__).resolve().parents[4] / "fullnodetest/fullnode-tests/fixtures/blocks-1-10.hex"


def query(port, target, body=None, expected=200, headers=None):
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=10)) as conn:
        conn.request("GET" if body is None else "POST", target, body=body, headers=headers or {})
        response = conn.getresponse()
        raw = response.read()
        assert (response.status in expected if isinstance(expected, tuple) else response.status == expected), (target, response.status, raw[:200])
        return json.loads(raw)


def wait_until(process, port, path, ready, expected=200):
    for _ in range(200):
        assert process.poll() is None, "Hascan exited unexpectedly"
        try:
            if ready(query(port, path, expected=expected)):
                return
        except ConnectionRefusedError:
            pass
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {path}")


FEATURES = {
    "gas", "fee", "gas_fee", "reward", "burn", "ast", "transfer", "tex", "channel",
    "asset_create", "log", "contract_log", "maincall_return", "diamond_mint", "inscription",
}


def check_receipt_defaults(binary, tmp, printed):
    def receipts(text):
        ini = configparser.ConfigParser(interpolation=None)
        ini.read_string(text)
        return {name: dict(ini[name]) for name in ini
                if name.startswith("receipt") or name == "hascan.receipt_cache"}

    defaults = receipts(printed)
    assert defaults["hascan.receipt_cache"] == {
        "disable": "false", "max_memory_mb": "32", "max_blocks": "200",
        "ttl_seconds": "1800", "max_block_kb": "4096",
    }
    assert defaults["receipt"] == {"open_height": "0", "keep_blocks": "0"}
    for name, entries in defaults.items():
        if name.startswith("receipt.collect"):
            assert set(entries.values()) == {"false"}, (name, entries)

    example = Path(__file__).resolve().parents[3] / "hascan.config.ini.example"
    assert receipts(example.read_text()) == defaults
    subprocess.run([binary, "--config", example, "--check-config"], cwd=tmp, check=True)
    custom = Path(tmp) / "custom.ini"
    custom.write_text("""
[database]
data_dir=./chain
[receipt]
open_height=7
keep_blocks=9
[receipt.collect]
fee=true
log=false
[receipt.collect.hacd]
mint=false
[hascan.receipt_cache]
max_memory_mb=48
max_blocks=350
""")
    effective = receipts(subprocess.check_output(
        [binary, "--config", custom, "--print-config"], cwd=tmp, text=True,
    ))
    assert effective["hascan.receipt_cache"] == {
        **defaults["hascan.receipt_cache"], "max_memory_mb": "48", "max_blocks": "350",
    }
    assert effective["receipt"] == {"open_height": "7", "keep_blocks": "9"}
    flags = effective["receipt.collect"]
    assert {key for key, value in flags.items() if value == "true"} == {"fee"}
    assert set(effective["receipt.collect.hvm"].values()) == {"false"}
    assert set(effective["receipt.collect.hacd"].values()) == {"false"}
    for kind in ("asset", "diamond"):
        custom.write_text(f"[hascan.{kind}_history]\nenable=true\n")
        result = subprocess.run([binary, "--memory", "--config", custom, "--check-config"],
                                capture_output=True, text=True)
        assert result.returncode and "requires [receipt.collect]" in result.stderr


def check_memory_profiles(binary, tmp):
    path = Path(tmp) / "profiles.ini"
    large = """[database]
data_dir=./chain
small_machine=false
[p2p]
sync_window=3
sync_max_blocks=10000
sync_max_bytes=20971520
serve_max_blocks=10000
serve_max_bytes=20971520
[hascan]
scan_batch_blocks=200
[hascan.receipt_cache]
max_memory_mb=0
"""

    def effective(text, small):
        path.write_text(text)
        env = dict(os.environ, HACASH_DB_SMALL_MACHINE=str(small).lower())
        output = subprocess.check_output([binary, "--config", path, "--print-config"],
                                         env=env, cwd=tmp, text=True)
        ini = configparser.ConfigParser(interpolation=None)
        ini.read_string(output)
        return ini

    for small, blocks, size, batch in [(False, 512, 3 << 20, 200), (True, 192, (1 << 20) + 100, 128)]:
        ini = effective(large, small)
        assert ini.getboolean("database", "small_machine") == small
        assert ini.getint("p2p", "sync_window") == 1
        for prefix in ("sync", "serve"):
            assert ini.getint("p2p", prefix + "_max_blocks") == blocks
            assert ini.getint("p2p", prefix + "_max_bytes") == size
        assert ini.getint("hascan", "scan_batch_blocks") == batch
        if small:
            assert ini.getint("hascan.receipt_cache", "max_memory_mb") == 8
            assert ini.getint("hascan.object_cache", "max_cache_bytes") == 1 << 20

    strict = large.replace("=10000", "=17").replace("=200\n", "=25\n").replace("mb=0", "mb=2")
    ini = effective(strict, True)
    assert ini.getint("hascan", "scan_batch_blocks") == 25
    assert ini.getint("p2p", "sync_max_blocks") == 17
    assert ini.getint("hascan.receipt_cache", "max_memory_mb") == 2
    for bad in (large.replace("window=3", "window=9"), large.replace("20971520", "65536")):
        path.write_text(bad)
        assert subprocess.run([binary, "--config", path, "--check-config"],
                              cwd=tmp, capture_output=True).returncode != 0


def check(binary, shared=False):
    with tempfile.TemporaryDirectory() as tmp:
        with socket.socket() as node, socket.socket() as api:
            node.bind(("127.0.0.1", 0))
            api.bind(("127.0.0.1", 0))
            node_port = node.getsockname()[1]
            api_port = api.getsockname()[1]
        config = Path(tmp) / "hascan.ini"
        config.write_text(f"""
[database]
data_dir={tmp}/chain
[p2p]
offline=true
[display]
quiet=true
[server]
enable=true
listen_ip=127.0.0.1
listen_port={node_port}
[hascan]
data_dir={tmp}/scan
[hascan.server]
enable=true
listen_port={api_port}
""")
        # Keep a dormant standalone port in shared mode so switching modes
        # only requires editing one setting. Legacy INIs omit mode entirely.
        standalone = config.read_text()
        if shared:
            config.write_text(standalone.replace("[hascan.server]", "[hascan.server]\nmode=shared"))
            dedicated_port, api_port = api_port, node_port
        command = [binary, "--config", config]
        printed = subprocess.check_output([*command, "--print-config"], cwd=tmp, text=True)
        effective = configparser.ConfigParser(interpolation=None)
        effective.read_string(printed)
        assert effective["hascan.server"]["mode"] == ("shared" if shared else "standalone")
        if shared:
            assert "listen_port" not in effective["hascan.server"]
            rejected_config = Path(tmp) / "rejected.ini"
            for bad in (
                config.read_text().replace("mode=shared", "mode=unknown"),
                config.read_text().replace("[server]\nenable=true", "[server]\nenable=false"),
                config.read_text().replace("listen_ip=127.0.0.1", "listen_ip=0.0.0.0"),
                standalone.replace(f"listen_port={dedicated_port}", f"listen_port={node_port}"),
            ):
                rejected_config.write_text(bad)
                result = subprocess.run([binary, "--config", rejected_config, "--check-config"],
                                        capture_output=True, text=True, timeout=10)
                assert result.returncode and "hascan.server" in result.stderr, result
        check_receipt_defaults(binary, tmp, printed)
        check_memory_profiles(binary, tmp)
        deployment = Path(__file__).resolve().parents[3] / "config/hascan.config.ini"
        selected = deployment.read_text().split("[receipt.collect]", 1)[1].split("[hascan]", 1)[0]
        defaults = config.read_text() + "\n[receipt.collect]" + selected
        defaults += "\n[hascan.diamond_history]\nenable=true\n[hascan.asset_history]\nenable=true\n"
        if shared:
            defaults = defaults.replace("[database]\n", "[database]\nsmall_machine=true\n")
        config.write_text(defaults)
        assert "[hascan.object_cache]" in printed
        assert "receipt_rescan_from" not in printed
        assert "[server]" in printed and "[hascan.server]" in printed
        assert "[miner]" not in printed and "[diamond_miner]" not in printed
        bad_config = Path(tmp) / "mining.ini"
        bad_config.write_text(config.read_text() + "\n[miner]\nenable=true\n")
        rejected = subprocess.run(
            [binary, "--config", bad_config, "--print-config"],
            cwd=tmp, capture_output=True, text=True, timeout=10,
        )
        assert rejected.returncode != 0 and "mining feature" in rejected.stderr, rejected
        process = subprocess.Popen(command, cwd=tmp)
        try:
            wait_until(process, node_port, "/status", lambda r: r["ret"] == 0)
            assert query(node_port, "/v2/status")["ret"] == 0
            if shared:
                with socket.socket() as unused:
                    unused.bind(("127.0.0.1", dedicated_port))
                assert query(node_port, "/v10/status")["code"] == "route_not_found"
            else:
                assert query(node_port, "/v1/status")["code"] == "route_not_found"
            with contextlib.closing(http.client.HTTPConnection("127.0.0.1", api_port, timeout=10)) as conn:
                conn.request("HEAD", "/v1/status")
                response = conn.getresponse()
                assert response.status == 200 and not response.read()
                conn.request("POST", "/v1/status", body=b"")
                response = conn.getresponse()
                assert response.status == 405 and "GET" in response.getheader("Allow")
                response.read()
            caps = query(node_port, "/capabilities")
            assert not caps["block_miner"] and not caps["diamond_miner"]
            routes = {item["path"] for item in caps["routes"]}
            assert {"/status", "/submit/block", "/contract/storage_fee"} <= routes
            assert not any("miner" in route for route in routes)
            assert not any("miner" in route for route in query(node_port, "/openapi.json")["paths"])
            for route in ["/miner/pending", "/diamondminer/init"]:
                assert query(node_port, route)["code"] == "route_not_found"
                assert query(node_port, "/v2" + route, expected=404)["code"] == "route_not_found"
            blocks = [bytes.fromhex(line) for line in BLOCKS.read_text().splitlines()]
            for height, block in enumerate(blocks, 1):
                result = query(node_port, "/submit/block", block)
                assert result.get("status") == "connected", (height, result)
            assert query(node_port, "/latest")["height"] == len(blocks)
            stable = len(blocks) - 4
            wait_until(process, api_port, "/v1/status",
                       lambda r: (r["data"]["checkpoint"] or {}).get("height") == stable)
            page = query(api_port, "/v1/query/coin/transfer")
            assert page["coverage"]["indexed_through_height"] == stable
            assert page["data"]["scope"] == page["coverage"]["scope"] == "top_level_declarations"
            summary = query(api_port, "/v1/query/block/summary?height=1")
            assert summary["ok"] and summary["data"]["height"] == 1, summary
            assert summary["data"]["block_hash"] == query(node_port, "/block?height=1")["hash"]
            assert not list(Path(tmp).rglob("*.receipts.sqlite3*"))
            unstable = query(api_port, f"/v1/query/receipt/block?height={stable+1}", expected=409)
            assert unstable["coverage"]["reason"] == "not_scanned"
            wait_until(process, api_port, f"/v1/query/receipt/block?height={stable}",
                       lambda r: r["ok"], expected=(200, 409))
            for h in range(1, stable + 1):
                node = query(node_port, f"/receipt?height={h}&unit=mei")
                data = query(api_port, f"/v1/query/receipt/block?height={h}")["data"]
                for key in ("height", "block_hash", "features", "block_events", "available"):
                    assert data[key] == node[key], (key, data, node)
                assert set(data["features"]) == FEATURES, data["features"]
                assert data["counts"]["reward"] == 1
                assert data["tx_count"] == len(node["transactions"]) - 1
                for tx in node["transactions"]:
                    indexed_tx = query(api_port, f"/v1/query/receipt/transaction?height={h}&tx_index={tx['tx_index']}")["data"]
                    assert all(indexed_tx[k] == v for k, v in tx.items()), (indexed_tx, tx)
            diamond = "/v1/query/diamond/history?name=XXITVK"
            asset = "/v1/query/asset/analysis?serial=1025"
            wait_until(process, api_port, diamond, lambda r: (r.get("coverage") or {}).get("indexed_through_height") == stable, expected=(200,409,503))
            assert query(api_port, asset)["coverage"]["state"] == "complete"
            assert query(api_port, diamond)["data"]["list"] == []
            prune = "/v1/hascan/prune?scope=asset&through=4"
            query(api_port, prune, body=b"", expected=400)
            query(api_port, "/v1/query/prune?scope=asset&through=4", expected=404)
            assert query(api_port, prune, body=b"", headers={"X-Hascan-Confirm":"prune"})["data"]["pruned_through"] == 4
            assert query(api_port, asset)["coverage"]["complete_from_height"] == 5
            assert query(api_port, diamond)["coverage"]["state"] == "complete"
            assert query(api_port, "/v1/query/receipt/block?height=1")["ok"]
            snapshot = query(api_port, "/v1/hascan/snapshot", b"")
            assert snapshot == {"height": stable, "file": f"{stable}.zip"}, snapshot
            repeated = query(api_port, "/v1/hascan/snapshot", b"", expected=429)
            assert repeated["error"] == "snapshot_rate_limit"
            assert 0 < repeated["retry_after_seconds"] <= 8 * 3600
        finally:
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)

        # A second host process must recover the same checkpoint without
        # rewriting it. The temporary prune must not survive the restart.
        if shared:
            # A change in the HTTP transport must also preserve the same index.
            config.write_text(defaults.replace("mode=shared", "mode=standalone"))
            api_port = dedicated_port
        cache_dir = Path(tmp) / "scan" / "objects-v3"
        manifest = cache_dir / "current"
        saved = manifest.stat().st_mtime_ns
        process = subprocess.Popen(command, cwd=tmp, stderr=subprocess.PIPE)
        try:
            wait_until(process, api_port, asset,
                       lambda x: (x.get("coverage") or {}).get("indexed_through_height") == stable,
                       expected=(200, 409, 503))
            assert query(api_port, asset)["data"]["pruned_through"] == 0
            assert manifest.stat().st_mtime_ns == saved
        finally:
            if process.poll() is None:
                process.terminate()
            _, logs = process.communicate(timeout=10)
        assert f"restored object checkpoint height={stable}".encode() in logs, logs
        if shared:
            api_port = node_port
        # Restart at an existing SQLite checkpoint. The in-memory prune
        # request expires, while INI cuts and independent windows are applied.
        config.write_text(defaults.replace("[hascan.asset_history]", "[hascan.asset_history]\nprune_through=2")
                          .replace("[hascan.diamond_history]", "[hascan.diamond_history]\nkeep_blocks=1"))
        process = subprocess.Popen(command, cwd=tmp)
        try:
            wait_until(process, api_port, asset,
                       lambda x: (x.get("coverage") or {}).get("indexed_through_height") == stable,
                       expected=(200, 409, 503))
            assert query(api_port, asset)["coverage"]["complete_from_height"] == 3
            assert query(api_port, diamond)["coverage"]["complete_from_height"] == stable
        finally:
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)

        # Existing sidecars must be ignored. The receipt API works even with
        # a paused declaration scanner and the memory cache turned off.
        old = Path(tmp) / "scan" / "hascan.sqlite3.receipts.sqlite3"
        assert not old.exists()
        old.write_bytes(b"obsolete")
        config.write_text(config.read_text().replace("[hascan]\n", "[hascan]\npause=true\n")
                          + "\n[hascan.receipt_cache]\ndisable=true\n")
        process = subprocess.Popen(command, cwd=tmp)
        try:
            wait_until(process, api_port, f"/v1/query/receipt/block?height={stable}",
                       lambda r: r["ok"], expected=(200, 409))
            assert query(api_port, f"/v1/query/receipt/block?height={stable}")["data"] == data
            assert old.read_bytes() == b"obsolete"
        finally:
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)

        # Eviction must follow the node's read floor, even when the old block
        # is still in the LRU and its canonical hash did not change.
        config.write_text(defaults.replace(f"{tmp}/chain", f"{tmp}/window-chain").replace(f"{tmp}/scan", f"{tmp}/window-scan")
                          + "\n[receipt]\nkeep_blocks=1\n")
        process = subprocess.Popen(command, cwd=tmp)
        try:
            wait_until(process, node_port, "/status", lambda r: r["ret"] == 0)
            route = "/v1/query/receipt/block?height="
            for block in blocks[:5]:
                assert query(node_port, "/submit/block", block)["status"] == "connected"
            wait_until(process, api_port, route + "1", lambda r: r["ok"], expected=(200, 409))
            assert query(api_port, route + "1")["ok"]
            assert query(node_port, "/submit/block", blocks[5])["status"] == "connected"
            wait_until(process, api_port, route + "2", lambda r: r["ok"], expected=(200, 409))
            wait_until(process, api_port, diamond, lambda x: (x.get("coverage") or {}).get("complete_from_height")==2, expected=(200,409,503))
            assert query(api_port, asset)["data"]["pruned_through"] == 1
            expired = query(api_port, route + "1", expected=409)
            assert expired["coverage"]["reason"] == "receipt_unavailable", expired
        finally:
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("usage: host.py HASCAN_BINARY [BINARY ...]")
    for path in sys.argv[1:]:
        for shared in (False, True):
            check(Path(path).resolve(), shared)
        print(f"{path} passed node and index checks")
