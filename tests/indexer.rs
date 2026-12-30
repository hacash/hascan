use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

use hascan::{
    AggregateDelta, BatchLimits, BlockBatch, BlockHash, BlockSource, Checkpoint, HistoryEvent,
    HistoryTable, IndexError, IndexPolicy, Indexer, PolicyError, RetentionPolicy, ScanMode,
    SourceError, Store, TableRetention,
};
use serde_json::json;

#[derive(Default)]
struct Chain {
    tip: Cell<u64>,
    broken_parent_at: Cell<Option<u64>>,
    wrong_tip: Cell<bool>,
    hashes_read: RefCell<Vec<u64>>,
    blocks_read: RefCell<Vec<u64>>,
}

impl Chain {
    fn new(tip: u64) -> Self {
        Self {
            tip: Cell::new(tip),
            ..Self::default()
        }
    }
}

fn hash(height: u64) -> BlockHash {
    let mut hash = [0; 32];
    hash[..8].copy_from_slice(&height.to_be_bytes());
    hash
}

impl BlockSource for Chain {
    fn stable_tip(&self) -> Result<Checkpoint, SourceError> {
        let height = self.tip.get();
        let hash = if self.wrong_tip.get() {
            [255; 32]
        } else {
            hash(height)
        };
        Ok(Checkpoint { height, hash })
    }

    fn hash_at(&self, height: u64) -> Result<Option<BlockHash>, SourceError> {
        self.hashes_read.borrow_mut().push(height);
        Ok((height <= self.tip.get()).then(|| hash(height)))
    }

    fn block_at(&self, height: u64) -> Result<Option<BlockBatch>, SourceError> {
        self.blocks_read.borrow_mut().push(height);
        if height == 0 || height > self.tip.get() {
            return Ok(None);
        }
        let parent_hash = if self.broken_parent_at.get() == Some(height) {
            [255; 32]
        } else {
            hash(height - 1)
        };
        let events = [HistoryTable::CoinTransfer, HistoryTable::Transaction]
            .into_iter()
            .map(|table| HistoryEvent {
                table,
                payload: json!(height),
            })
            .collect();
        Ok(Some(BlockBatch {
            height,
            hash: hash(height),
            parent_hash,
            events,
            aggregates: vec![AggregateDelta {
                scope: "chain".into(),
                key: "blocks".into(),
                amount: 1,
            }],
        }))
    }
}

fn policy(scan: ScanMode, rolling_blocks: Option<u64>) -> IndexPolicy {
    IndexPolicy {
        scan,
        retention: RetentionPolicy {
            rolling_blocks,
            ..RetentionPolicy::default()
        },
    }
}

#[test]
fn cancellation_discards_only_the_uncommitted_batch_and_can_resume() {
    let source = Chain::new(5);
    let mut store = Store::open_in_memory().unwrap();
    let limits = BatchLimits {
        max_blocks: 2,
        max_items: 100,
    };
    let report = Indexer::new(&source, &mut store, IndexPolicy::default())
        .with_batch_limits(limits)
        .run_controlled(|_| source.blocks_read.borrow().len() < 3)
        .unwrap();
    assert_eq!(&*source.blocks_read.borrow(), &[1, 2, 3]);
    assert_eq!(report.blocks_scanned, 2);
    assert_eq!(report.checkpoint, store.checkpoint().unwrap());
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(2));

    let resumed = Indexer::new(&source, &mut store, IndexPolicy::default())
        .with_batch_limits(limits)
        .run()
        .unwrap();
    assert_eq!(&*source.blocks_read.borrow(), &[1, 2, 3, 3, 4, 5]);
    assert_eq!(resumed.blocks_scanned, 3);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(5));
}

#[test]
fn scans_full_chain_with_rolling_and_independent_table_limits() {
    let source = Chain::new(5);
    let mut store = Store::open_in_memory().unwrap();
    let mut policy = policy(ScanMode::All, Some(3));
    policy.retention.tables = BTreeMap::from([
        (
            HistoryTable::CoinTransfer,
            TableRetention {
                max_rows: Some(2),
                max_payload_bytes: None,
            },
        ),
        (
            HistoryTable::Transaction,
            TableRetention {
                max_rows: None,
                max_payload_bytes: Some(1),
            },
        ),
    ]);

    let report = Indexer::new(&source, &mut store, policy).run().unwrap();

    assert_eq!(&*source.blocks_read.borrow(), &[1, 2, 3, 4, 5]);
    assert_eq!(report.blocks_scanned, 5);
    assert_eq!(store.first_height().unwrap(), Some(1));
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(5));
    let transfers = store.coverage(HistoryTable::CoinTransfer).unwrap().unwrap();
    assert_eq!(transfers.retained_rows, 2);
    assert_eq!(transfers.complete_from_height, Some(4));
    let transactions = store.coverage(HistoryTable::Transaction).unwrap().unwrap();
    assert_eq!(transactions.retained_rows, 1);
    assert_eq!(transactions.retained_payload_bytes, 1);
    assert_eq!(transactions.complete_from_height, Some(5));
}

#[test]
fn recent_scan_only_reads_its_window_and_anchor() {
    let source = Chain::new(12);
    let mut store = Store::open_in_memory().unwrap();
    let policy = policy(ScanMode::Recent(3), Some(20));

    Indexer::new(&source, &mut store, policy.clone())
        .run()
        .unwrap();

    assert_eq!(&*source.hashes_read.borrow(), &[9]);
    assert_eq!(&*source.blocks_read.borrow(), &[10, 11, 12]);
    assert_eq!(store.first_height().unwrap(), Some(10));
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(3));

    source.tip.set(15);
    Indexer::new(&source, &mut store, policy.clone())
        .run()
        .unwrap();
    assert_eq!(&*source.hashes_read.borrow(), &[9, 12]);
    assert_eq!(&*source.blocks_read.borrow(), &[10, 11, 12, 13, 14, 15]);
    let coverage = store.coverage(HistoryTable::Transaction).unwrap().unwrap();
    assert_eq!(coverage.first_indexed_height, 10);
    assert_eq!(coverage.oldest_retained_height, Some(13));
    assert_eq!(coverage.retained_rows, 3);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(6));

    source.tip.set(19);
    let error = Indexer::new(&source, &mut store, policy).run().unwrap_err();
    assert!(matches!(
        error,
        IndexError::CheckpointOutsideWindow {
            checkpoint: 15,
            window_start: 17
        }
    ));
    assert_eq!(&*source.hashes_read.borrow(), &[9, 12]);
    assert_eq!(&*source.blocks_read.borrow(), &[10, 11, 12, 13, 14, 15]);
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 15);
    let error = Indexer::new(&source, &mut store, IndexPolicy::default())
        .run()
        .unwrap_err();
    assert!(matches!(
        error,
        IndexError::FullScanRequiresRebuild { first_height: 10 }
    ));
}

#[test]
fn refreshes_retention_at_tip_without_reconstructing_pruned_history() {
    let source = Chain::new(5);
    let mut store = Store::open_in_memory().unwrap();
    let mut index = Indexer::new(&source, &mut store, IndexPolicy::default());
    index.run().unwrap();

    let tightened = policy(ScanMode::All, Some(2));
    let report = Indexer::new(&source, &mut store, tightened).run().unwrap();
    assert_eq!(report.blocks_scanned, 0);
    let report = Indexer::new(&source, &mut store, IndexPolicy::default())
        .run()
        .unwrap();
    assert_eq!(report.blocks_scanned, 0);
    let coverage = store.coverage(HistoryTable::Transaction).unwrap().unwrap();
    assert_eq!(coverage.complete_from_height, Some(4));
    assert_eq!(coverage.retained_rows, 2);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(5));
}

#[test]
fn validates_parent_tip_and_checkpoint_before_applying_blocks() {
    let source = Chain::new(5);
    let mut store = Store::open_in_memory().unwrap();
    let limits = BatchLimits {
        max_blocks: 2,
        ..BatchLimits::default()
    };
    source.broken_parent_at.set(Some(4));
    let error = Indexer::new(&source, &mut store, IndexPolicy::default())
        .with_batch_limits(limits)
        .run()
        .unwrap_err();
    assert!(matches!(error, IndexError::ParentMismatch { height: 4 }));
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 2);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(2));

    source.broken_parent_at.set(None);
    source.wrong_tip.set(true);
    let error = Indexer::new(&source, &mut store, IndexPolicy::default())
        .with_batch_limits(limits)
        .run()
        .unwrap_err();
    assert!(matches!(error, IndexError::StableTipMismatch { height: 5 }));
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 4);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(4));

    source.tip.set(4);
    let error = Indexer::new(&source, &mut store, IndexPolicy::default())
        .run()
        .unwrap_err();
    assert!(matches!(
        error,
        IndexError::CheckpointMismatch { height: 4 }
    ));
    source.tip.set(5);
    source.wrong_tip.set(false);
    Indexer::new(&source, &mut store, IndexPolicy::default())
        .run()
        .unwrap();
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 5);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(5));
}

#[test]
fn splits_before_the_item_budget_and_commits_an_oversized_block_alone() {
    let source = Chain::new(4);
    source.broken_parent_at.set(Some(3));
    let mut store = Store::open_in_memory().unwrap();
    let limits = BatchLimits {
        max_blocks: 8,
        max_items: 5,
    };
    let error = Indexer::new(&source, &mut store, IndexPolicy::default())
        .with_batch_limits(limits)
        .run()
        .unwrap_err();
    assert!(matches!(error, IndexError::ParentMismatch { height: 3 }));
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 1);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(1));

    let limits = BatchLimits {
        max_blocks: 8,
        max_items: 2,
    };
    let error = Indexer::new(&source, &mut store, IndexPolicy::default())
        .with_batch_limits(limits)
        .run()
        .unwrap_err();
    assert!(matches!(error, IndexError::ParentMismatch { height: 3 }));
    assert_eq!(store.checkpoint().unwrap().unwrap().height, 2);
    assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(2));
}

#[test]
fn rejects_zero_batch_limits_before_reading_blocks() {
    let source = Chain::new(4);
    let mut store = Store::open_in_memory().unwrap();
    let limits = BatchLimits {
        max_blocks: 0,
        ..BatchLimits::default()
    };
    let error = Indexer::new(&source, &mut store, IndexPolicy::default())
        .with_batch_limits(limits)
        .run()
        .unwrap_err();
    assert!(matches!(
        error,
        IndexError::Policy(PolicyError::ZeroBatchLimit)
    ));
    assert!(source.blocks_read.borrow().is_empty());
    assert!(source.hashes_read.borrow().is_empty());
}

#[test]
fn whole_block_memory_and_age_budgets_bound_pending_work() {
    for (bytes, age) in [
        (1, std::time::Duration::MAX),
        (usize::MAX, std::time::Duration::ZERO),
    ] {
        let source = Chain::new(5);
        source.broken_parent_at.set(Some(3));
        let mut store = Store::open_in_memory().unwrap();
        let result = Indexer::new(&source, &mut store, IndexPolicy::default())
            .with_batch_budget(bytes, age)
            .run();
        assert!(matches!(
            result,
            Err(IndexError::ParentMismatch { height: 3 })
        ));
        assert_eq!(store.checkpoint().unwrap().unwrap().height, 2);
        source.broken_parent_at.set(None);
        Indexer::new(&source, &mut store, IndexPolicy::default())
            .run()
            .unwrap();
        assert_eq!(store.aggregate("chain", "blocks").unwrap(), Some(5));
    }
}
