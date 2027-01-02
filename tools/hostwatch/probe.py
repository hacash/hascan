#!/usr/bin/env python3
"""Time TCP connect and SSH identification independently. No authentication."""
import argparse
import json
import socket
import time

def probe(host, timeout):
    start = time.monotonic()
    result = {"utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "stage": "tcp"}
    try:
        with socket.create_connection((host, 22), timeout) as conn:
            result.update(tcp_ms=round((time.monotonic()-start)*1000), stage="banner")
            # Some servers wait for the client identification line first.
            conn.sendall(b"SSH-2.0-HostWatch_1.0\r\n")
            data = b""
            while len(data) < 4096:
                left = timeout - (time.monotonic() - start)
                if left <= 0:
                    raise socket.timeout()
                conn.settimeout(left)
                chunk = conn.recv(512)
                if not chunk:
                    result["error"] = "EOF"
                    break
                data += chunk
                if any(line.startswith(b"SSH-") for line in data.split(b"\n")[:-1]):
                    result["stage"] = "ok"
                    break
            else:
                result["error"] = "invalid banner"
    except OSError as e:
        result["error"] = type(e).__name__ if str(e) else "timeout"
    result["elapsed_ms"] = round((time.monotonic()-start)*1000)
    return result

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("host")
    parser.add_argument("--interval", type=int, default=60)
    parser.add_argument("--hours", type=float, default=24)
    args = parser.parse_args()
    end = time.monotonic() + args.hours * 3600
    while time.monotonic() < end:
        start = time.monotonic()
        print(json.dumps(probe(args.host, 12)), flush=True)
        time.sleep(max(0, start+max(30,args.interval)-time.monotonic()))
