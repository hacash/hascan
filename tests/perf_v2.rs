use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use hascan::{
    AggregateDelta, BatchLimits, BlockBatch, BlockHash, BlockSource, Checkpoint, HistoryEvent,
    HistoryTable, IndexPolicy, Indexer, RetentionPolicy, SourceError, Store, TableRetention,
};
use serde_json::{Value, json};

const BLOCKS: u64 = 4_096;
const WINDOW: u64 = 256;
const TRANSFERS: u64 = 192;
const LOGS: u64 = 16;
const HOTSPOT_INTERVAL: u64 = 1_024;
const HOTSPOT_TRANSFERS: u64 = 16_384;
const TRANSFER_CAP: u64 = 15_000;

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn create() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let path = std::env::temp_dir().join(format!(
            "hascan-perf-v2-{}-{}",
            std::process::id(),
            now.as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct DiskPeak {
    main: u64,
    wal: u64,
    combined: u64,
}

impl DiskPeak {
    fn record(&mut self, main: u64, wal: u64) {
        self.main = self.main.max(main);
        self.wal = self.wal.max(wal);
        self.combined = self.combined.max(main + wal);
    }
}

struct WriteWorkload<'a> {
    main: &'a Path,
    wal: &'a Path,
    generated_events: Cell<usize>,
    peak: Cell<DiskPeak>,
}

impl WriteWorkload<'_> {
    fn sample_disk(&self) -> (u64, u64) {
        let main = fs::metadata(self.main).map_or(0, |metadata| metadata.len());
        let wal = fs::metadata(self.wal).map_or(0, |metadata| metadata.len());
        let mut peak = self.peak.get();
        peak.record(main, wal);
        self.peak.set(peak);
        (main, wal)
    }
}

impl BlockSource for WriteWorkload<'_> {
    fn stable_tip(&self) -> Result<Checkpoint, SourceError> {
        Ok(Checkpoint {
            height: BLOCKS,
            hash: block_hash(BLOCKS),
        })
    }

    fn hash_at(&self, height: u64) -> Result<Option<BlockHash>, SourceError> {
        Ok((height <= BLOCKS).then(|| block_hash(height)))
    }

    fn block_at(&self, height: u64) -> Result<Option<BlockBatch>, SourceError> {
        // Sample any preceding commit before fetching the next block. Sample
        // the final commit after Indexer::run returns.
        self.sample_disk();
        let block = baseline_block(height);
        self.generated_events
            .set(self.generated_events.get() + block.events.len());
        Ok(Some(block))
    }
}

fn block_hash(height: u64) -> BlockHash {
    [height as u8; 32]
}

fn event(table: HistoryTable, payload: Value) -> HistoryEvent {
    HistoryEvent { table, payload }
}

fn batch(height: u64, events: Vec<HistoryEvent>) -> BlockBatch {
    BlockBatch {
        height,
        hash: block_hash(height),
        parent_hash: block_hash(height - 1),
        events,
        aggregates: vec![AggregateDelta {
            scope: "account".to_owned(),
            key: "alice".to_owned(),
            amount: 1,
        }],
    }
}

// Match the V1 `tests/storage.rs::synthetic_storage_benchmark` workload,
// including payload keys, generated values, event order, and burst positions.
fn baseline_block(height: u64) -> BlockBatch {
    let mut events = vec![event(HistoryTable::Block, json!({"height": height}))];
    let transfer_count = if height.is_multiple_of(HOTSPOT_INTERVAL) {
        TRANSFERS + HOTSPOT_TRANSFERS
    } else {
        TRANSFERS
    };
    events.reserve((transfer_count + LOGS) as usize);
    for index in 0..transfer_count {
        events.push(event(
            HistoryTable::CoinTransfer,
            json!({
                "asset": "HAC",
                "amount": 12_345 + index,
                "from": "generated-address-000000000000001",
                "to": "generated-address-000000000000002",
                "index": index
            }),
        ));
    }
    for index in 0..LOGS {
        events.push(event(
            HistoryTable::VmLog,
            json!({
                "contract": "generated-contract-000000000000001",
                "topic": "Transfer",
                "index": index,
                "value": "0000000000000000000000000000000000000000000000000000000000000001"
            }),
        ));
    }
    batch(height, events)
}

fn baseline_policy() -> IndexPolicy {
    let retention = RetentionPolicy {
        rolling_blocks: Some(WINDOW),
        tables: [
            (
                HistoryTable::CoinTransfer,
                TableRetention {
                    max_rows: Some(TRANSFER_CAP),
                    ..Default::default()
                },
            ),
            (
                HistoryTable::VmLog,
                TableRetention {
                    max_rows: Some(5_000),
                    ..Default::default()
                },
            ),
        ]
        .into(),
    };
    IndexPolicy {
        retention,
        ..Default::default()
    }
}

fn verify_write_workload(store: &Store) {
    let transfer = store.coverage(HistoryTable::CoinTransfer).unwrap().unwrap();
    assert_eq!(transfer.retained_rows, TRANSFER_CAP);
    assert_eq!(transfer.retained_payload_bytes, 1_911_576);
    assert_eq!(transfer.oldest_retained_height, Some(BLOCKS));
    assert_eq!(transfer.complete_from_height, None);

    let log = store.coverage(HistoryTable::VmLog).unwrap().unwrap();
    assert_eq!(log.retained_rows, WINDOW * LOGS);
    assert_eq!(log.retained_payload_bytes, 628_224);
    assert_eq!(log.complete_from_height, Some(BLOCKS - WINDOW + 1));

    let blocks = store.coverage(HistoryTable::Block).unwrap().unwrap();
    assert_eq!(blocks.retained_rows, WINDOW);
    assert_eq!(blocks.retained_payload_bytes, 3_840);
    assert_eq!(blocks.complete_from_height, Some(BLOCKS - WINDOW + 1));
    assert_eq!(
        store.aggregate("account", "alice").unwrap(),
        Some(BLOCKS as i64)
    );
    assert_eq!(store.checkpoint().unwrap().unwrap().height, BLOCKS);
}

fn benchmark_write_workload(label: &str, limits: BatchLimits) {
    let directory = TempDirectory::create();
    let path = directory.0.join("index.sqlite");
    let mut store = Store::open(&path).unwrap();
    let source = WriteWorkload {
        main: &path,
        wal: &directory.0.join("index.sqlite-wal"),
        generated_events: Cell::new(0),
        peak: Cell::new(DiskPeak::default()),
    };
    let started = Instant::now();
    let report = Indexer::new(&source, &mut store, baseline_policy())
        .with_batch_limits(limits)
        .run()
        .unwrap();
    let (main, wal) = source.sample_disk();
    let elapsed = started.elapsed().as_secs_f64();
    assert_eq!(report.blocks_scanned, BLOCKS);
    let generated_events = source.generated_events.get();
    assert_eq!(generated_events, 921_600);
    verify_write_workload(&store);

    let peak = source.peak.get();
    println!(
        "mode={label} blocks={BLOCKS} generated_events={generated_events} elapsed={elapsed:.3}s peak_main_bytes={} peak_wal_bytes={} peak_combined_bytes={} final_main_bytes={main} final_wal_bytes={wal}",
        peak.main, peak.wal, peak.combined,
    );
}

#[test]
#[ignore = "generated disk-storage benchmark"]
fn v2_write_workload() {
    benchmark_write_workload(
        "single",
        BatchLimits {
            max_blocks: 1,
            ..Default::default()
        },
    );
    benchmark_write_workload("batched", BatchLimits::default());
}

const WATCHED: &str = "generated-address-000000000000001";

fn address_batch(height: u64, transfers: u64) -> BlockBatch {
    let mut events = Vec::with_capacity(transfers as usize);
    for ordinal in 0..transfers {
        let index = (height - 1) * transfers + ordinal;
        let mut from = format!("generated-sender-{:03}", index % 257);
        let mut to = format!("generated-receiver-{:03}", index % 263);
        match index % 64 {
            0 => {
                from = WATCHED.to_owned();
                to = WATCHED.to_owned();
            }
            16 => from = WATCHED.to_owned(),
            32 => to = WATCHED.to_owned(),
            _ => {}
        }
        events.push(event(
            HistoryTable::CoinTransfer,
            json!({"asset": "HAC", "amount": 12_345 + index, "from": from, "to": to}),
        ));
    }
    batch(height, events)
}

#[test]
fn address_cursor_keeps_self_transfers_unique_and_respects_pruning() {
    use hascan::storage::{EventCursor, TransferDirection};

    let mut store = Store::open_in_memory().unwrap();
    let retention = RetentionPolicy {
        rolling_blocks: Some(2),
        tables: [(
            HistoryTable::CoinTransfer,
            TableRetention {
                max_rows: Some(96),
                ..Default::default()
            },
        )]
        .into(),
    };
    let blocks: Vec<_> = (1..=3).map(|height| address_batch(height, 64)).collect();
    store.apply_blocks(&blocks, 1, &retention).unwrap();

    let query = |direction, before, limit| {
        store
            .transfer_events(WATCHED, direction, before, limit)
            .unwrap()
    };
    let first = query(TransferDirection::Both, None, 2);
    let second = query(
        TransferDirection::Both,
        Some(EventCursor::from(&first[1])),
        2,
    );
    let position = |row: &hascan::StoredEvent| (row.height, row.ordinal);
    assert_eq!(
        first.iter().map(position).collect::<Vec<_>>(),
        [(3, 32), (3, 16)]
    );
    assert_eq!(
        second.iter().map(position).collect::<Vec<_>>(),
        [(3, 0), (2, 32)]
    );
    assert!(
        query(
            TransferDirection::Both,
            Some(EventCursor {
                height: 2,
                ordinal: 16
            }),
            2
        )
        .is_empty()
    );
    assert_eq!(
        query(TransferDirection::From, None, 8)
            .iter()
            .map(position)
            .collect::<Vec<_>>(),
        [(3, 16), (3, 0)]
    );
    assert_eq!(
        query(TransferDirection::To, None, 8)
            .iter()
            .map(position)
            .collect::<Vec<_>>(),
        [(3, 32), (3, 0), (2, 32)]
    );
}

#[test]
#[ignore = "indexed address pagination benchmark"]
fn address_page_workload() {
    use hascan::StoredEvent;
    use hascan::storage::{EventCursor, TransferDirection};
    use rusqlite::{Connection, params};

    const QUERY_BLOCKS: u64 = 1024;
    const QUERY_WINDOW: u64 = 512;
    const ROWS_PER_BLOCK: u64 = 32;
    const PAGE_SIZE: u64 = 32;
    const PAGES: usize = 8;
    const ROUNDS: usize = 64;

    let directory = TempDirectory::create();
    let mut old = Connection::open(directory.0.join("v1-shape.sqlite")).unwrap();
    old.pragma_update(None, "journal_mode", "WAL").unwrap();
    old.execute_batch(
        "CREATE TABLE history_event (
            table_name TEXT NOT NULL,
            height INTEGER NOT NULL CHECK (height >= 0),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            payload TEXT NOT NULL,
            payload_bytes INTEGER NOT NULL CHECK (payload_bytes >= 0),
            PRIMARY KEY (table_name, height, ordinal)
        ) STRICT, WITHOUT ROWID;",
    )
    .unwrap();
    let mut v2 = Store::open(directory.0.join("v2.sqlite")).unwrap();
    let retention = RetentionPolicy {
        rolling_blocks: Some(QUERY_WINDOW),
        ..Default::default()
    };
    let old_tx = old.transaction().unwrap();
    let mut insert = old_tx
        .prepare_cached("INSERT INTO history_event VALUES ('coin_transfer', ?1, ?2, ?3, ?4)")
        .unwrap();
    for heights_start in (1..=QUERY_BLOCKS).step_by(32) {
        let blocks: Vec<_> = (heights_start..heights_start + 32)
            .map(|height| address_batch(height, ROWS_PER_BLOCK))
            .collect();
        v2.apply_blocks(&blocks, 1, &retention).unwrap();
        for block in blocks
            .iter()
            .filter(|block| block.height > QUERY_BLOCKS - QUERY_WINDOW)
        {
            for (ordinal, event) in block.events.iter().enumerate() {
                let payload = event.payload.to_string();
                insert
                    .execute(params![block.height, ordinal, payload, payload.len()])
                    .unwrap();
            }
        }
    }
    drop(insert);
    old_tx.commit().unwrap();

    let mut legacy_query = old
        .prepare_cached(
            "SELECT height, ordinal, payload FROM history_event
         WHERE table_name = 'coin_transfer' AND (height, ordinal) < (?1, ?2)
           AND (json_extract(payload, '$.from') = ?3 OR json_extract(payload, '$.to') = ?3)
         ORDER BY height DESC, ordinal DESC LIMIT ?4",
        )
        .unwrap();
    let mut scan = |before: Option<EventCursor>| {
        let cursor = before.unwrap_or(EventCursor {
            height: i64::MAX as u64,
            ordinal: i64::MAX as u64,
        });
        let mut rows = legacy_query
            .query(params![cursor.height, cursor.ordinal, WATCHED, PAGE_SIZE])
            .unwrap();
        let mut page = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            page.push(StoredEvent {
                height: row.get(0).unwrap(),
                ordinal: row.get(1).unwrap(),
                payload: serde_json::from_str(&row.get::<_, String>(2).unwrap()).unwrap(),
            });
        }
        page
    };
    let mut indexed = |before| {
        v2.transfer_events(WATCHED, TransferDirection::Both, before, PAGE_SIZE)
            .unwrap()
    };
    let mut before = None;
    for _ in 0..PAGES {
        let expected = scan(before);
        assert_eq!(expected.len() as u64, PAGE_SIZE);
        assert_eq!(indexed(before), expected);
        before = expected.last().map(EventCursor::from);
    }

    let run = |query: &mut dyn FnMut(Option<EventCursor>) -> Vec<StoredEvent>| {
        let started = Instant::now();
        for _ in 0..ROUNDS {
            let mut before = None;
            for _ in 0..PAGES {
                before = std::hint::black_box(query(before))
                    .last()
                    .map(EventCursor::from);
            }
        }
        started.elapsed().as_secs_f64()
    };
    let scan_time = run(&mut scan);
    let indexed_time = run(&mut indexed);
    println!(
        "address_pages={} page_size={PAGE_SIZE} retained_transfers={} scan_elapsed={scan_time:.3}s indexed_elapsed={indexed_time:.3}s",
        PAGES * ROUNDS,
        QUERY_WINDOW * ROWS_PER_BLOCK,
    );
}

#[test]
fn batched_caps_match_a_direct_suffix_model() {
    use hascan::StoredEvent;

    let mut store = Store::open_in_memory().unwrap();
    let rolling = 5;
    let tables = [HistoryTable::CoinTransfer, HistoryTable::VmLog];
    let retention = RetentionPolicy {
        rolling_blocks: Some(rolling),
        tables: [
            (
                tables[0],
                TableRetention {
                    max_rows: Some(7),
                    max_payload_bytes: Some(120),
                },
            ),
            (
                tables[1],
                TableRetention {
                    max_rows: Some(0),
                    max_payload_bytes: None,
                },
            ),
        ]
        .into(),
    };
    let blocks: Vec<_> = (1u64..=26)
        .map(|height| {
            let mut events = vec![];
            if !height.is_multiple_of(3) {
                events.extend((0..height % 7).map(|index| {
                    let size = if height.is_multiple_of(5) {
                        80
                    } else {
                        (height + index) % 14
                    };
                    event(tables[0], json!("值".repeat(size as usize)))
                }));
            }
            if height.is_multiple_of(7) {
                events.push(event(tables[1], json!(height)));
            }
            batch(height, events)
        })
        .collect();

    for group in blocks.chunks(8) {
        store.apply_blocks(group, 1, &retention).unwrap();
        let through = group.last().unwrap().height;
        for table in tables {
            let rules = retention.tables[&table];
            let mut expected = Vec::new();
            let mut bytes = 0;
            let cutoff = through.saturating_sub(rolling);
            let mut incomplete = cutoff;
            'newest: for block in blocks[..through as usize].iter().rev() {
                for (ordinal, event) in block.events.iter().enumerate().rev() {
                    if event.table != table {
                        continue;
                    }
                    let extra = event.payload.to_string().len() as u64;
                    if block.height <= cutoff
                        || rules
                            .max_rows
                            .is_some_and(|cap| expected.len() as u64 == cap)
                        || rules
                            .max_payload_bytes
                            .is_some_and(|cap| bytes + extra > cap)
                    {
                        incomplete = incomplete.max(block.height);
                        break 'newest;
                    }
                    expected.push(StoredEvent {
                        height: block.height,
                        ordinal: ordinal as u64,
                        payload: event.payload.clone(),
                    });
                    bytes += extra;
                }
            }
            assert_eq!(store.recent_events(table, 200).unwrap(), expected);
            let coverage = store.coverage(table).unwrap().unwrap();
            assert_eq!(coverage.retained_payload_bytes, bytes);
            assert_eq!(
                coverage.complete_from_height,
                (incomplete < through).then_some(incomplete + 1)
            );
        }
        assert_eq!(
            store.aggregate("account", "alice").unwrap(),
            Some(through as i64)
        );
    }
}
