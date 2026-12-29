"""Start a file-backed Hascan binary with no peers and replay historical blocks."""
import contextlib
import http.client
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

BLOCKS = Path(__file__).resolve().parents[4] / "fullnodetest/fullnode-tests/fixtures/blocks-1-10.hex"


def query(port, target, body=None, expected=200):
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=10)) as conn:
        conn.request("GET" if body is None else "POST", target, body=body)
        response = conn.getresponse()
        raw = response.read()
        assert response.status == expected, (target, response.status, raw[:200])
        return json.loads(raw)


def wait_until(process, port, path, ready):
    for _ in range(200):
        assert process.poll() is None, "Hascan exited unexpectedly"
        try:
            if ready(query(port, path)):
                return
        except ConnectionRefusedError:
            pass
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {path}")


def check(binary):
    with tempfile.TemporaryDirectory() as tmp:
        with socket.socket() as node, socket.socket() as api:
            node.bind(("127.0.0.1", 0))
            api.bind(("127.0.0.1", 0))
            node_port = node.getsockname()[1]
            api_port = api.getsockname()[1]
        config = Path(tmp) / "hascan.ini"
        config.write_text(f"""
[database]
data_dir=./chain
[p2p]
enable=false
[display]
enable=false
[server]
enable=true
listen_ip=127.0.0.1
listen_port={node_port}
[hascan]
enable=true
data_dir=./scan
[hascan_server]
enable=true
listen_port={api_port}
""")
        command = [binary, "--config", config]
        printed = subprocess.check_output([*command, "--print-config"], cwd=tmp, text=True)
        assert "[server]" in printed and "[hascan_server]" in printed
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
            snapshot = query(api_port, "/v1/hascan/snapshot", b"")
            assert snapshot == {"height": stable, "file": f"{stable}.zip"}, snapshot
            repeated = query(api_port, "/v1/hascan/snapshot", b"", expected=429)
            assert repeated["error"] == "snapshot_rate_limit"
            assert 0 < repeated["retry_after_seconds"] <= 8 * 3600
        finally:
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("usage: host.py HASCAN_BINARY [BINARY ...]")
    for path in sys.argv[1:]:
        check(Path(path).resolve())
        print(f"{path} passed node and index checks")
