"""Loopback latency for the live receipt routes using an isolated 28-block node."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import http.client
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
from time import perf_counter_ns

from host import query, wait_until


def run(binary, archive, enabled):
    with tempfile.TemporaryDirectory() as tmp:
        with socket.socket() as node, socket.socket() as api:
            node.bind(("127.0.0.1", 0))
            api.bind(("127.0.0.1", 0))
            node_port, port = node.getsockname()[1], api.getsockname()[1]
        config = Path(tmp) / "node.ini"
        config.write_text(f"""[database]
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
pause=true
[receipt.collect]
transfer=true
gas=true
reward=true
[hascan.receipt_cache]
disable={str(not enabled).lower()}
[hascan.server]
enable=true
listen_port={port}
""")
        process = subprocess.Popen([binary, "--config", config], cwd=tmp)
        try:
            wait_until(process, node_port, "/status", lambda r: r["ret"] == 0)
            with archive.open("rb") as f:
                for height in range(1, 29):
                    f.read(32)
                    block = f.read(int.from_bytes(f.read(4), "big"))
                    result = query(node_port, "/submit/block", block)
                    assert result["status"] == "connected", (height, result)
            paths = [
                "/v1/query/receipt/block?height=24",
                "/v1/query/receipt/transaction?height=24&tx_index=1",
            ]
            wait_until(process, port, paths[0], lambda r: r["ok"], expected=(200, 409))
            expected = [query(port, p) for p in paths]
            assert expected[0]["data"]["hac_moved"] == "0.0001"
            assert expected[1]["data"]["tx_id"] == expected[0]["data"]["list"][0]["tx_id"]
            assert not query(port, "/v1/status")["data"]["checkpoint"]
            assert not list(Path(tmp).rglob("*.receipts.sqlite3*"))

            def worker(mode):
                samples = []
                persistent = mode == "keepalive_block"
                headers = {} if persistent else {"Connection": "close"}
                with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as c:
                    for i in range(70 if persistent else 520):
                        idx = i % 2 if mode == "mixed" else int(mode == "tx")
                        start = perf_counter_ns()
                        c.request("GET", paths[idx], headers=headers)
                        response = c.getresponse()
                        raw = response.read()
                        elapsed = perf_counter_ns() - start
                        if not persistent:
                            c.close()
                        assert response.status == 200 and json.loads(raw) == expected[idx]
                        if i >= 20:
                            samples.append(elapsed)
                return samples

            for mode, workers in [("block", 1), ("tx", 1), ("mixed", 4), ("keepalive_block", 1)]:
                with ThreadPoolExecutor(max_workers=workers) as pool:
                    samples = sorted(x for batch in pool.map(worker, [mode] * workers) for x in batch)
                n = len(samples)
                print(f"cache={enabled} route={mode} clients={workers} n={n} "
                      f"p50_us={samples[n//2]/1000:.1f} p95_us={samples[95*n//100]/1000:.1f}")
            return expected
        finally:
            if process.poll() is None:
                process.terminate()
            process.wait(timeout=10)


if __name__ == "__main__":
    binary, archive = (Path(arg).resolve() for arg in sys.argv[1:])
    off = run(binary, archive, False)
    on = run(binary, archive, True)
    assert off == on, "cache changed API responses"
