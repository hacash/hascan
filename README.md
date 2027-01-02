# hascan

A stable-chain index library for the Hacash block explorer. During a scan it commits adjacent blocks in batches and writes history, aggregates, pruning, and checkpoints within a single SQLite transaction. Use a new SQLite path to build the database from chain data; full-chain mode starts at height 1. `Store::open` returns an error when it encounters another database format. The main library can be built on its own, and the explorer host supplies the data source through `BlockSource`.

For the integrated full node, see [catch-up scheduling, backups and limits](docs/catchup/README.md).

## Scanning and retention

| Configuration | Scan range | Retention range |
| --- | --- | --- |
| `ScanMode::All`, default retention policy | Starts at height 1 and continues to the stable height | Full history |
| `ScanMode::All`, `rolling_blocks: Some(N)` | Starts at height 1 and accumulates aggregates block by block | After each commit, keeps the history of the most recent N indexed blocks |
| `ScanMode::Recent(N)` | A new index scans only the most recent N stable blocks and reads the hash of the preceding block as an anchor | Keeps at most the most recent N blocks; a shorter rolling window can be configured |

Each history table can set its own `max_rows` and `max_payload_bytes`; when both are set, both limits are enforced. The row count is an exact limit, and the byte count is the total JSON payload size of the retained rows. The SQLite file size also depends on indexes, pages, and the WAL.

On resume, the stable block hash at the saved height is checked. Recent mode can continue from a checkpoint inside the window or at the block immediately before it. If the checkpoint is older, specify a new SQLite path with the same policy to rebuild the current window. An index that started after height 1 also needs a new path for a full-chain scan. After the retention policy is expanded, an existing database continues from its original checkpoint, and the history coverage can be queried through `Store::coverage`. Aggregates cover the range from the height where the index actually started scanning to the checkpoint, and keep accumulating while history is pruned.

By default, each commit contains at most 32 blocks and 4,096 event and aggregate delta items; use `Indexer::with_batch_limits` to adjust this. A single block that exceeds the item limit is committed on its own. If reading from the source or validation fails, the scan resumes from the last committed batch.

## Object histories

The integrated host serves [HACD history and issued asset analysis](docs/objects/README.md) from compressed pages under `data_dir/objects-v3`. A validated checkpoint preserves pending events and holder reconciliation work across restarts. The default disk budget is 16 MiB, including temporary checkpoint space. See the [example configuration](hascan.config.ini.example) for the page cache, independent history windows and logical limits. Loopback pruning is temporary. Use `prune_through` for a persistent cutoff. The volatile mode remains available with `[hascan.object_cache] disable=true`.

## Scanning mainnet and starting the query service

The production entry point is [hascan](adapters/fullnode/src/main.rs). Enable the node API in `[server]` and index queries in `[hascan.server]`. Existing INIs default to `mode = standalone`, with a separate loopback listener on port 18082. For a single local listener, use the following configuration and point both Explorer upstream URLs at `http://127.0.0.1:8082`.

```ini
[server]
enable = true
listen_ip = 127.0.0.1
listen_port = 8082

[hascan.server]
enable = true
mode = shared
```

Shared mode mounts the Hascan `/v1/` namespace on the node's route table. Node routes such as `/status` and `/v2/status` are unchanged. The index status, queries, snapshot and prune operations use the same paths and HTTP responses in both modes. Keep these endpoints local. Shared mode requires an enabled loopback node listener. The dedicated listen settings only apply in standalone mode. Check the effective mode with `--print-config` and validate it with `--check-config`.

Hascan and fullnode collect no [stable block receipts](docs/receipts/README.md) by default. Select each category explicitly. The deployment file enables all 15 categories, both history indexes and `[chain]` options `recent_blocks`, `average_fee_purity` and `diamond_form`. Set `diamond_form=true` for previously indexed stores. Its initial value is fixed for the lifetime of the state database. An enabled history requires its receipt categories at startup. Historical gaps require separate replay. The integrated server reads receipts from the node on demand and shares a bounded memory cache across block and transaction queries. Only the declaration index uses SQLite. Standalone `hascan-query` has no live receipt source.

For a new installation, copy [the deployment file](config/hascan.config.ini) to `hascan.config.ini`. The deployment connects to the local upstream at `127.0.0.1:3337` with peer discovery and cached peer reconnection disabled. It listens on loopback for P2P on port 3338, the full node API on 8082 and the Hascan API on 18082. All relative paths in INI files, command arguments and environment overrides resolve beside the executable. Use absolute paths to retain data stored elsewhere. Use a separate node database from the upstream.

For a memory-constrained host, set `small_machine = true` in `[database]` and run `hascan --print-config` to verify the effective values. The integrated CLI caps block downloads and replies even with older, larger INI values. Existing data directories and receipt selections can stay in place. See [memory budgets](docs/catchup/README.md) and [Linux monitoring](tools/hostwatch/README.md).

For upgrades, rebuild your configuration from these templates. Omit the old Hascan and receipt master switches. Set `disable_catchup=true` to disable catch-up scheduling or `catchup_exact_snapshots=true` for exact intervals. Use `disable=true` in either cache section to disable that cache.

The Hascan host retains node synchronization, proof of work, and block validation, and uses LevelDB by default. To switch to redb, add `--no-default-features --features redb`. The host does not provide a mining service, and the node API directory does not list mining endpoints. If you previously provided a mining service through this port, point those clients to a separate fullnode with `mining` enabled, and remove the mining service settings from the Hascan configuration.

```sh
cargo run --release --locked --manifest-path adapters/fullnode/Cargo.toml --bin hascan -- --config "$PWD/hascan.config.ini"
```

The standalone query command is provided by the [Tokio host](adapters/tokio/src/main.rs). It only reads an existing index and can run during a scan.

```sh
cargo run --release --locked --bin hascan-query -- serve --db /path/to/index.sqlite --bind 127.0.0.1:18082 --readers 8
```

To embed the query service, enable the `http-api` feature of `hascan` and use the `runtime::Runtime` chosen by the host. Call `server::router(path, readers, runtime.clone())` to open the query pool, bind a loopback port with `runtime.bind(address).await`, and then run `server::serve_loopback(listener, router, shutdown)`. Run the Tokio-independent query tests with `cargo test --locked -p hascan --all-features`.

## Using the Rust library

The mainnet adapter reads the on-chain formats and Action types for contracts and P2SH from `hvm/wire`. The mainnet address policy allows versions 0, 1, and 5.

If you only need to project Next `/block/data` pages, depend directly on [hascan-projection](adapters/projection/Cargo.toml). It does not enable chain execution. The original adapter continues to export the same interface. Call `project_range(raw, start, end)` to obtain an index batch of consecutive blocks. `end` is the inclusive upper limit of the stable height, and fewer complete blocks than a full page may be returned. An empty response, truncation, a wrong height, or exceeding the limit causes the entire page to fail.

```rust
use hascan::{
    BatchLimits, BlockSource, HistoryTable, IndexPolicy, Indexer, RetentionPolicy, ScanMode, Store,
    TableRetention,
};

fn sync(source: &impl BlockSource) -> Result<(), Box<dyn std::error::Error>> {
    let mut store = Store::open("explorer.sqlite")?;
    let mut retention = RetentionPolicy {
        rolling_blocks: Some(10_000),
        ..RetentionPolicy::default()
    };
    retention.tables.insert(
        HistoryTable::CoinTransfer,
        TableRetention {
            max_rows: Some(250_000),
            ..TableRetention::default()
        },
    );
    let policy = IndexPolicy { scan: ScanMode::All, retention };
    let report = Indexer::new(source, &mut store, policy)
        .with_batch_limits(BatchLimits { max_blocks: 32, max_items: 4096 })
        .run()?;
    println!("Scanned {} blocks", report.blocks_scanned);
    println!("{:?}", store.coverage(HistoryTable::CoinTransfer)?);
    Ok(())
}
```

```sh
cargo test --locked --all-features
```

In mainnet `coin/transfer` queries, `data.scope` and `coverage.scope` are both `top_level_declarations`, and they are still reported for empty results, pagination, and after pruning. Complete coverage only guarantees that the top-level declarations matching the filter have been scanned within the corresponding height range. HAC is still filtered by the closed interval from 10,000 to 100,000,000,000,000 zhu. AST child actions and contract runtime transfers are not included in this list. The absence of a matching record does not prove that funds were not received. To query transfers actually executed for an address, the application should read the node's formal transfer receipts and maintain its own index and coverage range.

Address transfer history is queried through `Store::transfer_events` as outgoing, incoming, or both, with at most 200 rows per page. Pass `None` as the cursor for the first page, and pass the last record of the previous page converted by `EventCursor::from` for subsequent pages. Pruning history also removes the corresponding address index entries.

```sh
cargo test --locked --manifest-path adapters/projection/Cargo.toml
cargo check --locked --manifest-path adapters/fullnode/Cargo.toml
cargo test --locked --manifest-path adapters/fullnode/Cargo.toml --no-default-features --lib

# Pass the actual binary path. Both runs use temporary file databases and loopback addresses.
for backend in leveldb redb; do
    cargo build --locked --manifest-path adapters/fullnode/Cargo.toml --no-default-features --features "$backend" --bin hascan
    python3 adapters/fullnode/tests/host.py "${CARGO_TARGET_DIR:-adapters/fullnode/target}/debug/hascan"
done
```
