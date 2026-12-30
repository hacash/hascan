use std::{
    fs,
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use hascan::storage::{EventCursor, TransferDirection};
use hascan::{
    AggregateDelta, BlockBatch, BlockHash, BlockSource, Checkpoint, HistoryEvent, HistoryTable,
    IndexError, Indexer, Projection, RetentionPolicy, SourceError, StorageError, Store,
    TableRetention,
};
use serde_json::{Value, json};

fn block(height: u64, events: Vec<HistoryEvent>, delta: i64) -> BlockBatch {
    BlockBatch {
        height,
        hash: [height as u8; 32],
        parent_hash: [(height - 1) as u8; 32],
        events,
        aggregates: vec![AggregateDelta {
            scope: "account".to_owned(),
            key: "alice".to_owned(),
            amount: delta,
        }],
    }
}

fn event(table: HistoryTable, payload: Value) -> HistoryEvent {
    HistoryEvent { table, payload }
}

#[test]
fn block_failure_rolls_back_events_aggregates_and_checkpoint() {
    let mut store = Store::open_in_memory().unwrap();
    let retention = RetentionPolicy::default();
    let table = HistoryTable::CoinTransfer;
    let first = block(1, vec![event(table, json!("first"))], i64::MAX);
    let mut second = block(2, vec![event(table, json!("second"))], 1);
    second.aggregates.insert(
        0,
        AggregateDelta {
            scope: "account".to_owned(),
            key: "bob".to_owned(),
            amount: 7,
        },
    );

    store.apply_block(&first, 1, &retention).unwrap();
    assert!(matches!(
        store.apply_block(&second, 1, &retention),
        Err(StorageError::Sql(_))
    ));
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 1);
    assert_eq!(store.coverage(table).unwrap().unwrap().retained_rows, 1);
    assert_eq!(
        store.recent_events(table, 10).unwrap()[0].payload,
        json!("first")
    );
    assert_eq!(store.aggregate("account", "alice").unwrap(), Some(i64::MAX));
    assert_eq!(store.aggregate("account", "bob").unwrap(), None);

    second.aggregates[1].amount = -1;
    store.apply_block(&second, 1, &retention).unwrap();
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 2);
    assert_eq!(
        store.aggregate("account", "alice").unwrap(),
        Some(i64::MAX - 1)
    );
    assert_eq!(store.aggregate("account", "bob").unwrap(), Some(7));
    assert_eq!(store.coverage(table).unwrap().unwrap().retained_rows, 2);
}

#[test]
fn row_caps_are_independent_and_partial_blocks_lower_coverage() {
    let mut store = Store::open_in_memory().unwrap();
    let transfers = HistoryTable::CoinTransfer;
    let updates = HistoryTable::ContractUpdate;
    let retention = RetentionPolicy {
        tables: [
            (
                transfers,
                TableRetention {
                    max_rows: Some(2),
                    max_payload_bytes: None,
                },
            ),
            (
                updates,
                TableRetention {
                    max_rows: Some(4),
                    max_payload_bytes: None,
                },
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    let first = block(
        10,
        vec![
            event(transfers, json!(10)),
            event(updates, json!(20)),
            event(transfers, json!(11)),
            event(transfers, json!(12)),
            event(updates, json!(21)),
        ],
        3,
    );
    store.apply_block(&first, 10, &retention).unwrap();

    let coverage = store.coverage(transfers).unwrap().unwrap();
    assert_eq!(coverage.first_indexed_height, 10);
    assert_eq!(coverage.indexed_through_height, 10);
    assert_eq!(coverage.oldest_retained_height, Some(10));
    assert_eq!(coverage.complete_from_height, None);
    assert_eq!(coverage.retained_rows, 2);
    let retained_transfers = store.recent_events(transfers, 10).unwrap();
    assert_eq!(
        retained_transfers
            .iter()
            .map(|row| row.ordinal)
            .collect::<Vec<_>>(),
        vec![3, 2]
    );
    assert_eq!(
        store
            .coverage(updates)
            .unwrap()
            .unwrap()
            .complete_from_height,
        Some(10)
    );

    let second = block(11, vec![event(updates, json!(22))], 2);
    store.apply_block(&second, 10, &retention).unwrap();
    let coverage = store.coverage(transfers).unwrap().unwrap();
    assert_eq!(coverage.oldest_retained_height, Some(10));
    assert_eq!(coverage.complete_from_height, Some(11));
    assert_eq!(coverage.retained_rows, 2);
    assert_eq!(store.coverage(updates).unwrap().unwrap().retained_rows, 3);
    assert_eq!(store.aggregate("account", "alice").unwrap(), Some(5));
}

#[test]
fn rolling_height_prunes_sparse_tables_without_removing_aggregates() {
    let mut store = Store::open_in_memory().unwrap();
    let table = HistoryTable::VmLog;
    let untouched = HistoryTable::CoinTransfer;
    let retention = RetentionPolicy {
        rolling_blocks: Some(2),
        ..Default::default()
    };

    store
        .apply_block(
            &block(5, vec![event(table, json!({"old": true}))], 3),
            5,
            &retention,
        )
        .unwrap();
    store
        .apply_block(&block(6, vec![], 2), 5, &retention)
        .unwrap();
    store
        .apply_block(&block(7, vec![], 1), 5, &retention)
        .unwrap();

    for table in [table, untouched] {
        let coverage = store.coverage(table).unwrap().unwrap();
        assert_eq!(coverage.first_indexed_height, 5);
        assert_eq!(coverage.indexed_through_height, 7);
        assert_eq!(coverage.complete_from_height, Some(6));
        assert_eq!(coverage.oldest_retained_height, None);
        assert_eq!(coverage.retained_rows, 0);
        assert_eq!(coverage.retained_payload_bytes, 0);
    }
    store
        .prune(
            &store.checkpoint().unwrap().unwrap(),
            &RetentionPolicy::default(),
        )
        .unwrap();
    assert_eq!(
        store.coverage(table).unwrap().unwrap().complete_from_height,
        Some(6)
    );
    assert_eq!(store.aggregate("account", "alice").unwrap(), Some(6));
}

#[test]
fn payload_cap_counts_utf8_and_can_be_tightened_at_the_checkpoint() {
    let mut store = Store::open_in_memory().unwrap();
    let table = HistoryTable::VmLog;
    let first = block(
        1,
        vec![event(table, json!("你好")), event(table, json!("b"))],
        1,
    );
    assert_eq!(store.coverage(table).unwrap(), None);
    store
        .apply_block(&first, 1, &RetentionPolicy::default())
        .unwrap();
    let checkpoint = store.checkpoint().unwrap().unwrap();
    assert_eq!(
        store
            .coverage(table)
            .unwrap()
            .unwrap()
            .retained_payload_bytes,
        11
    );

    let mut retention = RetentionPolicy::default();
    retention.tables.insert(
        table,
        TableRetention {
            max_rows: Some(2),
            max_payload_bytes: Some(9),
        },
    );
    store.prune(&checkpoint, &retention).unwrap();
    let coverage = store.coverage(table).unwrap().unwrap();
    assert_eq!(coverage.retained_rows, 1);
    assert_eq!(coverage.retained_payload_bytes, 3);
    assert_eq!(coverage.complete_from_height, None);
    assert_eq!(
        store.recent_events(table, 10).unwrap()[0].payload,
        json!("b")
    );

    retention.tables.get_mut(&table).unwrap().max_rows = Some(0);
    store.prune(&checkpoint, &retention).unwrap();
    assert_eq!(store.coverage(table).unwrap().unwrap().retained_rows, 0);
    assert!(store.recent_events(table, 10).unwrap().is_empty());
    assert_eq!(store.checkpoint().unwrap(), Some(checkpoint));
    assert_eq!(store.aggregate("account", "alice").unwrap(), Some(1));
}

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn create() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let path = std::env::temp_dir().join(format!(
            "hascan-storage-{}-{}",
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

#[test]
fn reopens_at_persisted_checkpoint_and_checks_writes_from_two_connections() {
    let temp = TempDirectory::create();
    let path = temp.0.join("index.sqlite");
    let retention = RetentionPolicy::default();
    let table = HistoryTable::CoinTransfer;
    let first = block(10, vec![event(table, json!("ten"))], 4);
    let mut second = block(11, vec![event(table, json!("eleven"))], 1);
    Store::open(&path)
        .unwrap()
        .apply_block(&first, 10, &retention)
        .unwrap();

    let mut primary = Store::open(&path).unwrap();
    let mut other = Store::open(&path).unwrap();
    let original = Checkpoint {
        height: 10,
        hash: first.hash,
    };
    assert_eq!(primary.checkpoint().unwrap(), Some(original));
    assert_eq!(primary.first_height().unwrap(), Some(10));
    assert!(matches!(
        primary.apply_block(&second, 1, &retention),
        Err(StorageError::FirstHeightMismatch { .. })
    ));
    second.parent_hash = [100; 32];
    assert!(matches!(
        primary.apply_block(&second, 10, &retention),
        Err(StorageError::WrongParent(11))
    ));
    second.parent_hash = first.hash;
    other.apply_block(&second, 10, &retention).unwrap();

    assert!(matches!(
        primary.prune(&original, &retention),
        Err(StorageError::CheckpointChanged)
    ));
    primary.apply_block(&second, 10, &retention).unwrap();
    assert_eq!(primary.aggregate("account", "alice").unwrap(), Some(5));
    assert_eq!(primary.coverage(table).unwrap().unwrap().retained_rows, 2);

    second.hash = [100; 32];
    assert!(matches!(
        primary.apply_block(&second, 10, &retention),
        Err(StorageError::ConflictingCheckpoint(11))
    ));
    assert_eq!(
        primary.checkpoint().unwrap(),
        Some(Checkpoint {
            height: 11,
            hash: [11; 32]
        })
    );
}

struct ProjectedBlock {
    projection: Projection,
    batch: BlockBatch,
}

impl BlockSource for ProjectedBlock {
    fn projection(&self) -> Option<Projection> {
        Some(self.projection)
    }

    fn stable_tip(&self) -> Result<Checkpoint, SourceError> {
        Ok(Checkpoint {
            height: self.batch.height,
            hash: self.batch.hash,
        })
    }

    fn hash_at(&self, height: u64) -> Result<Option<BlockHash>, SourceError> {
        Ok((height + 1 == self.batch.height).then_some(self.batch.parent_hash))
    }

    fn block_at(&self, height: u64) -> Result<Option<BlockBatch>, SourceError> {
        Ok((height == self.batch.height).then(|| self.batch.clone()))
    }
}

#[test]
fn binds_projection_atomically_and_covers_only_declared_tables() {
    const TRANSFERS: &[HistoryTable] = &[HistoryTable::CoinTransfer];
    let temp = TempDirectory::create();
    let path = temp.0.join("projected.sqlite");
    let mut source = ProjectedBlock {
        projection: Projection {
            name: "first-attempt-v1",
            tables: TRANSFERS,
        },
        batch: block(1, vec![event(HistoryTable::VmLog, json!(42))], 1),
    };
    let mut store = Store::open(&path).unwrap();
    assert!(matches!(
        Indexer::new(&source, &mut store, Default::default()).run(),
        Err(IndexError::Storage(
            StorageError::UndeclaredHistoryTable { .. }
        ))
    ));
    assert_eq!(store.checkpoint().unwrap(), None);
    assert_eq!(store.aggregate("account", "alice").unwrap(), None);

    source.projection.name = "transfers-v1";
    source.batch.events[0].table = HistoryTable::CoinTransfer;
    Indexer::new(&source, &mut store, Default::default())
        .run()
        .unwrap();
    drop(store);

    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.coverage(HistoryTable::VmLog).unwrap(), None);
    assert_eq!(
        store
            .coverage(HistoryTable::CoinTransfer)
            .unwrap()
            .unwrap()
            .retained_rows,
        1
    );
    Indexer::new(&source, &mut store, Default::default())
        .run()
        .unwrap();

    source.projection.tables = &[HistoryTable::CoinTransfer, HistoryTable::VmLog];
    assert!(matches!(
        Indexer::new(&source, &mut store, Default::default()).plan(),
        Err(IndexError::Storage(StorageError::ProjectionMismatch { .. }))
    ));
    assert!(matches!(
        store.apply_block(&source.batch, 1, &RetentionPolicy::default()),
        Err(StorageError::ProjectionMismatch { .. })
    ));
}

#[test]
fn group_retention_matches_sequential_blocks_and_resumes_after_reopen() {
    let mut sequential = Store::open_in_memory().unwrap();
    let temp = TempDirectory::create();
    let path = temp.0.join("group.sqlite");
    let mut grouped = Store::open(&path).unwrap();
    let transfers = HistoryTable::CoinTransfer;
    let logs = HistoryTable::VmLog;
    let mut retention = RetentionPolicy {
        rolling_blocks: Some(3),
        ..Default::default()
    };
    retention.tables.insert(
        transfers,
        TableRetention {
            max_rows: Some(3),
            max_payload_bytes: Some(13),
        },
    );
    retention.tables.insert(
        logs,
        TableRetention {
            max_rows: None,
            max_payload_bytes: Some(10),
        },
    );
    let blocks: Vec<_> = (1..=12)
        .map(|height| {
            let mut rows = vec![event(transfers, json!("a")), event(logs, json!("x"))];
            if height % 3 == 0 {
                rows.push(event(transfers, json!("abc")));
                rows.push(event(logs, json!("an individually oversized log")));
                rows.push(event(logs, json!("y")));
            }
            block(height, rows, 1)
        })
        .collect();
    for batch in &blocks {
        sequential.apply_block(batch, 1, &retention).unwrap();
    }
    grouped.apply_blocks(&blocks[..5], 1, &retention).unwrap();
    drop(grouped);
    let mut grouped = Store::open(&path).unwrap();
    // A matching leading checkpoint is skipped and the rest of the group resumes.
    grouped.apply_blocks(&blocks[4..], 1, &retention).unwrap();
    assert_eq!(
        grouped.checkpoint().unwrap(),
        sequential.checkpoint().unwrap()
    );
    assert_eq!(grouped.aggregate("account", "alice").unwrap(), Some(12));
    for table in [transfers, logs] {
        assert_eq!(
            grouped.recent_events(table, 100).unwrap(),
            sequential.recent_events(table, 100).unwrap()
        );
        assert_eq!(
            grouped.coverage(table).unwrap(),
            sequential.coverage(table).unwrap()
        );
    }
    assert_eq!(
        grouped.recent_events(logs, 100).unwrap()[0].payload,
        json!("y")
    );
    assert_eq!(grouped.coverage(logs).unwrap().unwrap().retained_rows, 1);
    assert_eq!(
        grouped
            .coverage(logs)
            .unwrap()
            .unwrap()
            .complete_from_height,
        None
    );
}

#[test]
fn applying_a_group_rolls_back_each_block_on_late_failure() {
    let mut store = Store::open_in_memory().unwrap();
    let table = HistoryTable::CoinTransfer;
    let mut blocks = [
        block(1, vec![event(table, json!("first"))], i64::MAX),
        block(2, vec![event(table, json!("second"))], 1),
    ];
    let retention = RetentionPolicy::default();
    assert!(matches!(
        store.apply_blocks(&blocks, 1, &retention),
        Err(StorageError::Sql(_))
    ));
    assert_eq!(store.checkpoint().unwrap(), None);
    assert_eq!(store.coverage(table).unwrap(), None);
    assert!(store.recent_events(table, 5).unwrap().is_empty());
    blocks[1].aggregates[0].amount = -1;
    store.apply_blocks(&blocks, 1, &retention).unwrap();
    assert_eq!(
        store.aggregate("account", "alice").unwrap(),
        Some(i64::MAX - 1)
    );
    assert_eq!(store.coverage(table).unwrap().unwrap().retained_rows, 2);
}

#[test]
fn byte_boundary_honors_rows_already_removed_and_rebases_large_prefixes() {
    let temp = TempDirectory::create();
    let path = temp.0.join("bytes.sqlite");
    let mut store = Store::open(&path).unwrap();
    let table = HistoryTable::VmLog;
    let mut retention = RetentionPolicy::default();
    retention.tables.insert(
        table,
        TableRetention {
            max_rows: Some(2),
            max_payload_bytes: Some(6),
        },
    );
    store
        .apply_block(
            &block(
                1,
                vec![event(table, json!("a")), event(table, json!("b"))],
                1,
            ),
            1,
            &retention,
        )
        .unwrap();
    store
        .apply_block(&block(2, vec![event(table, json!("c"))], 1), 1, &retention)
        .unwrap();
    assert_eq!(store.coverage(table).unwrap().unwrap().retained_rows, 2);
    assert_eq!(
        store
            .coverage(table)
            .unwrap()
            .unwrap()
            .retained_payload_bytes,
        6
    );

    let mut raw = rusqlite::Connection::open(&path).unwrap();
    let tx = raw.transaction().unwrap();
    let offset = i64::MAX - 10;
    tx.execute(
        "UPDATE history_event SET end_byte = end_byte + ?1",
        [offset],
    )
    .unwrap();
    tx.execute("UPDATE history_retention SET prefix_bytes = prefix_bytes + ?1, total_bytes = total_bytes + ?1 WHERE last_seq > 0", [offset]).unwrap();
    tx.commit().unwrap();
    store
        .apply_block(
            &block(3, vec![event(table, json!("d"))], 1),
            1,
            &RetentionPolicy::default(),
        )
        .unwrap();
    let coverage = store.coverage(table).unwrap().unwrap();
    assert_eq!(coverage.retained_rows, 3);
    assert_eq!(coverage.retained_payload_bytes, 9);
    assert_eq!(coverage.complete_from_height, Some(2));
    assert_eq!(
        store
            .recent_events(table, 5)
            .unwrap()
            .iter()
            .map(|row| row.payload.clone())
            .collect::<Vec<_>>(),
        vec![json!("d"), json!("c"), json!("b")]
    );
}

#[test]
fn transfer_addresses_page_in_both_directions_and_follow_retention() {
    let mut store = Store::open_in_memory().unwrap();
    let transfers = HistoryTable::CoinTransfer;
    let transfer = |from, to| event(transfers, json!({"from": from, "to": to}));
    let first = block(
        1,
        vec![
            transfer("alice", "bob"),
            transfer("alice", "alice"),
            transfer("eve", "zoe"),
            event(HistoryTable::VmLog, json!({"from": "alice", "to": "alice"})),
        ],
        1,
    );
    let second = block(
        2,
        vec![transfer("bob", "alice"), transfer("alice", "alice")],
        1,
    );
    store
        .apply_blocks(&[first, second], 1, &RetentionPolicy::default())
        .unwrap();
    let keys = |rows: &[hascan::StoredEvent]| {
        rows.iter()
            .map(|row| (row.height, row.ordinal))
            .collect::<Vec<_>>()
    };
    let page = store
        .transfer_events("alice", TransferDirection::Both, None, 2)
        .unwrap();
    assert_eq!(keys(&page), vec![(2, 1), (2, 0)]);
    let cursor = EventCursor::from(page.last().unwrap());
    assert_eq!(
        keys(
            &store
                .transfer_events("alice", TransferDirection::Both, Some(cursor), 10)
                .unwrap()
        ),
        vec![(1, 1), (1, 0)]
    );
    assert_eq!(
        keys(
            &store
                .transfer_events("alice", TransferDirection::From, None, 10)
                .unwrap()
        ),
        vec![(2, 1), (1, 1), (1, 0)]
    );
    assert_eq!(
        keys(
            &store
                .transfer_events("alice", TransferDirection::To, None, 10)
                .unwrap()
        ),
        vec![(2, 1), (2, 0), (1, 1)]
    );
    assert!(
        store
            .transfer_events("alice", TransferDirection::Both, None, 0)
            .unwrap()
            .is_empty()
    );

    let retention = RetentionPolicy {
        rolling_blocks: Some(1),
        ..Default::default()
    };
    store
        .apply_block(&block(3, vec![], 1), 1, &retention)
        .unwrap();
    assert!(
        store
            .transfer_events("alice", TransferDirection::Both, None, 10)
            .unwrap()
            .is_empty()
    );
    store
        .apply_block(&block(4, vec![transfer("bob", "alice")], 1), 1, &retention)
        .unwrap();
    assert_eq!(
        keys(
            &store
                .transfer_events("alice", TransferDirection::Both, None, 10)
                .unwrap()
        ),
        vec![(4, 0)]
    );
    assert!(
        store
            .transfer_events("alice", TransferDirection::Both, Some(cursor), 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn rejects_existing_unversioned_database_without_changes() {
    let temp = TempDirectory::create();
    let path = temp.0.join("old.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE sqliteArchive (data TEXT); INSERT INTO sqliteArchive VALUES ('preserve');",
    )
    .unwrap();
    drop(old);
    let before = fs::read(&path).unwrap();
    assert!(matches!(
        Store::open(&path),
        Err(StorageError::UnsupportedSchema { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(!temp.0.join("old.sqlite-wal").exists());
}

#[test]
fn reclaims_unused_pages_after_cropping_without_losing_checkpoint() {
    let temp = TempDirectory::create();
    let path = temp.0.join("reclaim.sqlite");
    let table = HistoryTable::VmLog;
    let mut store = Store::open(&path).unwrap();
    let payload = json!("x".repeat(2000));
    let rows = (0..300).map(|_| event(table, payload.clone())).collect();
    store
        .apply_block(&block(1, rows, 1), 1, &RetentionPolicy::default())
        .unwrap();
    let checkpoint = store.checkpoint().unwrap().unwrap();
    let mut retention = RetentionPolicy::default();
    retention.tables.insert(
        table,
        TableRetention {
            max_rows: Some(0),
            max_payload_bytes: None,
        },
    );
    store.prune(&checkpoint, &retention).unwrap();
    assert_eq!(store.reclaim_space(4).unwrap(), 4);
    assert!(store.reclaim_space(10_000).unwrap() > 4);
    assert_eq!(store.reclaim_space(1).unwrap(), 0);
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.checkpoint().unwrap(), Some(checkpoint));
    assert_eq!(store.coverage(table).unwrap().unwrap().retained_rows, 0);
    assert_eq!(store.aggregate("account", "alice").unwrap(), Some(1));
}

#[test]
#[ignore = "generated disk-storage benchmark"]
fn synthetic_storage_benchmark() {
    const BLOCKS: u64 = 4_096;
    const WINDOW: u64 = 256;
    const TRANSFERS: u64 = 192;
    const LOGS: u64 = 16;
    const HOTSPOT_INTERVAL: u64 = 1_024;
    const HOTSPOT_TRANSFERS: u64 = 16_384;
    const TRANSFER_CAP: u64 = 15_000;

    let temp = TempDirectory::create();
    let path = temp.0.join("index.sqlite");
    let wal_path = temp.0.join("index.sqlite-wal");
    let file_bytes = |path| fs::metadata(path).map_or(0, |meta| meta.len());
    let mut store = Store::open(&path).unwrap();
    let transfers = HistoryTable::CoinTransfer;
    let logs = HistoryTable::VmLog;
    let blocks = HistoryTable::Block;
    let mut retention = RetentionPolicy {
        rolling_blocks: Some(WINDOW),
        ..Default::default()
    };
    retention.tables.insert(
        transfers,
        TableRetention {
            max_rows: Some(TRANSFER_CAP),
            ..Default::default()
        },
    );
    retention.tables.insert(
        logs,
        TableRetention {
            max_rows: Some(5_000),
            ..Default::default()
        },
    );
    let mut total_events = 0;
    let mut peak_db = 0;
    let mut peak_wal = 0;
    let mut peak_combined = 0;
    let started = Instant::now();

    for height in 1..=BLOCKS {
        let mut events = vec![event(blocks, json!({"height": height}))];
        let transfer_count = if height % HOTSPOT_INTERVAL == 0 {
            TRANSFERS + HOTSPOT_TRANSFERS
        } else {
            TRANSFERS
        };
        events.reserve((transfer_count + LOGS) as usize);
        for index in 0..transfer_count {
            events.push(event(
                transfers,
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
                logs,
                json!({
                    "contract": "generated-contract-000000000000001",
                    "topic": "Transfer",
                    "index": index,
                    "value": "0000000000000000000000000000000000000000000000000000000000000001"
                }),
            ));
        }
        total_events += events.len();
        store
            .apply_block(&block(height, events, 1), 1, &retention)
            .unwrap();
        let main_bytes = file_bytes(&path);
        let wal_bytes = file_bytes(&wal_path);
        peak_db = peak_db.max(main_bytes);
        peak_wal = peak_wal.max(wal_bytes);
        peak_combined = peak_combined.max(main_bytes + wal_bytes);
    }

    println!(
        "blocks={BLOCKS} generated_events={total_events} elapsed={:.3}s",
        started.elapsed().as_secs_f64()
    );
    println!(
        "peak_main_bytes={peak_db} peak_wal_bytes={peak_wal} peak_combined_bytes={peak_combined} final_main_bytes={} final_wal_bytes={}",
        file_bytes(&path),
        file_bytes(&wal_path)
    );
    for table in [transfers, logs, blocks] {
        let coverage = store.coverage(table).unwrap().unwrap();
        println!("{table}: {coverage:?}");
    }
    let transfer_coverage = store.coverage(transfers).unwrap().unwrap();
    assert_eq!(transfer_coverage.retained_rows, TRANSFER_CAP);
    assert_eq!(transfer_coverage.oldest_retained_height, Some(BLOCKS));
    assert_eq!(transfer_coverage.complete_from_height, None);
    let log_coverage = store.coverage(logs).unwrap().unwrap();
    assert_eq!(log_coverage.retained_rows, WINDOW * LOGS);
    assert_eq!(log_coverage.complete_from_height, Some(BLOCKS - WINDOW + 1));
    assert_eq!(
        store.coverage(blocks).unwrap().unwrap().retained_rows,
        WINDOW
    );
    assert_eq!(
        store.aggregate("account", "alice").unwrap(),
        Some(BLOCKS as i64)
    );
}

#[test]
fn grouped_signed_or_overflowing_deltas_preserve_order_and_rollback() {
    let policy = RetentionPolicy::default();
    let mut db = Store::open_in_memory().unwrap();
    db.apply_block(&block(1, vec![], i64::MAX), 1, &policy)
        .unwrap();
    // A net zero must not mask overflow at an intermediate height.
    assert!(matches!(
        db.apply_blocks(&[block(2, vec![], 1), block(3, vec![], -1)], 1, &policy),
        Err(StorageError::Sql(_))
    ));
    assert_eq!(db.checkpoint().unwrap().unwrap().height, 1);
    let mut many = block(2, vec![], -10);
    for i in 0..40 {
        many.aggregates.push(AggregateDelta {
            scope: "other".into(),
            key: i.to_string(),
            amount: i,
        });
    }
    db.apply_blocks(&[many, block(3, vec![], 1)], 1, &policy)
        .unwrap();
    assert_eq!(
        db.aggregate("account", "alice").unwrap(),
        Some(i64::MAX - 9)
    );
    assert_eq!(db.aggregate("other", "39").unwrap(), Some(39));
    let mut db = Store::open_in_memory().unwrap();
    assert!(
        db.apply_blocks(
            &[block(1, vec![], i64::MAX), block(2, vec![], 1)],
            1,
            &policy
        )
        .is_err()
    );
    assert!(db.checkpoint().unwrap().is_none());
}

#[test]
fn grouped_accounts_preserve_ids_first_section_timestamp_and_exact_fees() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grouped.db");
    let mut db = Store::open(&path).unwrap();
    let account = |a: &str, t: u64, fee: &str| {
        event(
            HistoryTable::Account,
            json!({"address":a,"timestamp":t,"block_reward":2,"minted_diamond":1,"used_fee":fee}),
        )
    };
    let first = block(
        2000,
        vec![account("z", 1, "0.2"), account("a", 2, "0.1")],
        0,
    );
    let mut accounts: Vec<_> = (0..136)
        .map(|i| account(&format!("new{i}"), 3, "0"))
        .collect();
    accounts.extend([
        account("new135", 4, "0.012"),
        account("z", 5, "1e-20"),
        account("z", 6, "0.3"),
    ]);
    let second = block(2001, accounts, 0);
    db.apply_blocks(&[first, second], 2000, &RetentionPolicy::default())
        .unwrap();
    let sql = rusqlite::Connection::open(&path).unwrap();
    let r:(i64,i64,i64,i64,String)=sql.query_row("SELECT id,timestamp,minted_diamond,block_reward,used_fee FROM query_account JOIN account_id USING(address) WHERE address='z'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
    assert_eq!(r, (1, 1, 3, 6, "0.50000000000000000001".into()));
    assert_eq!(
        sql.query_row(
            "SELECT used_fee FROM query_account WHERE address='new135'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "0.012"
    );
    for (section, count) in [(1, 2), (2, 136)] {
        assert_eq!(
            sql.query_row(
                "SELECT accounts FROM query_activity WHERE section=?1",
                [section],
                |r| r.get::<_, i32>(0)
            )
            .unwrap(),
            count
        );
    }
}
