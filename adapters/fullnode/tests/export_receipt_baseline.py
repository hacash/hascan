"""Export an old, complete receipt sidecar for the optional offline Rust test."""
import argparse
from contextlib import closing
import json
from pathlib import Path
import sqlite3


def export(db, output):
    def frame(raw):
        output.write(len(raw).to_bytes(4, "big"))
        output.write(raw)

    db.execute("BEGIN")
    blocks = db.execute("SELECT height,hash,payload FROM receipt_block ORDER BY height")
    txs = db.execute("SELECT height,position,tx_id,summary,execution FROM receipt_tx ORDER BY height,position")
    count = height = 0
    for expected, (height, digest, payload) in enumerate(blocks, 1):
        if height != expected or len(digest) != 32:
            raise ValueError(f"missing or malformed block at {expected}")
        output.write(digest)
        frame(payload)
        for position in range(json.loads(payload)["tx_count"] + 1):
            tx = next(txs, None)
            if tx is None or tx[:2] != (height, position) or len(tx[2]) != 64:
                raise ValueError(f"missing or malformed transaction at {height}/{position}")
            output.write(tx[2].encode("ascii"))
            frame(tx[3])
            frame(tx[4])
            count += 1
    if next(txs, None) is not None or not height:
        raise ValueError("empty blocks or unexpected trailing transactions")
    print(f"{height} blocks and {count} transaction positions")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sidecar", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    uri = args.sidecar.resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db, args.output.open("xb") as output:
        export(db, output)
