pub mod policy;
#[cfg(feature = "http-api")]
pub mod server;
pub mod source;
pub mod storage;

use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use thiserror::Error;

pub use policy::{
    BatchLimits, HistoryTable, IndexPolicy, PolicyError, Projection, RetentionPolicy, ScanMode,
    TableRetention,
};
pub use source::{BlockSource, SourceError};
pub use storage::{
    AggregateDelta, BlockBatch, BlockHash, Checkpoint, CoverageState, EventCursor, HistoryCoverage,
    HistoryEvent, QueryCoverage, QueryProblem, QueryReply, QueryStore, RankBalance, RankCoin,
    StorageError, Store, StoredEvent, TransferDirection,
};

#[derive(Debug, Clone)]
pub struct ScanPlan {
    pub stable_tip: Checkpoint,
    pub checkpoint: Option<Checkpoint>,
    pub first_height: u64,
    pub blocks: Option<RangeInclusive<u64>>,
    parent_hash: BlockHash,
}

#[derive(Debug, Clone)]
pub struct ScanReport {
    pub stable_tip: Checkpoint,
    pub checkpoint: Option<Checkpoint>,
    pub blocks_scanned: u64,
}

#[derive(Debug, Error)]
pub enum IndexError {
    #[error(transparent)]
    Policy(#[from] PolicyError),
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("checkpoint {checkpoint} is ahead of the source stable tip {stable_tip}")]
    CheckpointAhead { checkpoint: u64, stable_tip: u64 },
    #[error(
        "checkpoint {checkpoint} precedes the recent window starting at {window_start}; use a fresh index database to rebuild the window"
    )]
    CheckpointOutsideWindow { checkpoint: u64, window_start: u64 },
    #[error(
        "this index started at height {first_height}; use a fresh index database to scan from height 1"
    )]
    FullScanRequiresRebuild { first_height: u64 },
    #[error("the canonical hash at height {height} differs from the saved checkpoint")]
    CheckpointMismatch { height: u64 },
    #[error("the index has a checkpoint without a recorded initial height")]
    MissingInitialHeight,
    #[error("the stable source does not provide a hash at height {height}")]
    MissingHash { height: u64 },
    #[error("the stable source does not provide the block at height {height}")]
    MissingBlock { height: u64 },
    #[error("the source returned height {actual} when asked for height {expected}")]
    BlockHeightMismatch { expected: u64, actual: u64 },
    #[error("the parent of the block at height {height} differs from the canonical anchor")]
    ParentMismatch { height: u64 },
    #[error("the last block hash differs from the stable tip at height {height}")]
    StableTipMismatch { height: u64 },
}

pub struct Indexer<'a, S: BlockSource + ?Sized> {
    source: &'a S,
    store: &'a mut Store,
    policy: IndexPolicy,
    batch_limits: BatchLimits,
    budget: Option<(usize, Duration)>,
}

impl<'a, S: BlockSource + ?Sized> Indexer<'a, S> {
    pub fn new(source: &'a S, store: &'a mut Store, policy: IndexPolicy) -> Self {
        Self {
            source,
            store,
            policy,
            batch_limits: BatchLimits::default(),
            budget: None,
        }
    }

    pub fn with_batch_limits(mut self, batch_limits: BatchLimits) -> Self {
        self.batch_limits = batch_limits;
        self
    }

    /// Additional limits for a group of whole blocks. A single block always
    /// makes progress, even when larger than the grouping budget.
    pub fn with_batch_budget(mut self, bytes: usize, age: Duration) -> Self {
        self.budget = Some((bytes, age));
        self
    }

    pub fn plan(&self) -> Result<ScanPlan, IndexError> {
        self.batch_limits.validate()?;
        self.policy.effective_retention()?;
        self.build_plan(self.source.projection())
    }

    pub fn run(&mut self) -> Result<ScanReport, IndexError> {
        self.run_controlled(|_| true)
    }

    /// Stops cooperatively when `keep_running` returns false. The returned
    /// report reflects committed transactions; a pending batch is discarded.
    pub fn run_controlled(
        &mut self,
        mut keep_running: impl FnMut(&ScanReport) -> bool,
    ) -> Result<ScanReport, IndexError> {
        self.batch_limits.validate()?;
        let retention = self.policy.effective_retention()?;
        let projection = self.source.projection();
        let plan = self.build_plan(projection)?;
        let mut report = ScanReport {
            stable_tip: plan.stable_tip,
            checkpoint: plan.checkpoint,
            blocks_scanned: 0,
        };
        if !keep_running(&report) {
            return Ok(report);
        }
        let Some(blocks) = plan.blocks else {
            if let Some(checkpoint) = &report.checkpoint {
                self.store
                    .prune_projected(checkpoint, &retention, projection)?;
            }
            return Ok(report);
        };

        let mut parent_hash = plan.parent_hash;
        let mut pending = Vec::new();
        let mut pending_items = 0usize;
        let mut pending_bytes = 0usize;
        let mut started = Instant::now();
        for height in blocks {
            if !keep_running(&report) {
                return Ok(report);
            }
            let batch = self
                .source
                .block_at(height)?
                .ok_or(IndexError::MissingBlock { height })?;
            if batch.height != height {
                return Err(IndexError::BlockHeightMismatch {
                    expected: height,
                    actual: batch.height,
                });
            }
            if batch.parent_hash != parent_hash {
                return Err(IndexError::ParentMismatch { height });
            }
            if height == plan.stable_tip.height && batch.hash != plan.stable_tip.hash {
                return Err(IndexError::StableTipMismatch { height });
            }
            parent_hash = batch.hash;
            let items = batch.events.len().saturating_add(batch.aggregates.len());
            let bytes = self.budget.map_or(0, |_| batch.group_charge());
            if pending_items.saturating_add(items) > self.batch_limits.max_items
                || self
                    .budget
                    .is_some_and(|(max, _)| pending_bytes.saturating_add(bytes) > max)
            {
                if !keep_running(&report) {
                    return Ok(report);
                }
                self.commit(
                    &mut pending,
                    plan.first_height,
                    &retention,
                    projection,
                    &mut report,
                )?;
                pending_items = 0;
            }
            if pending.is_empty() {
                started = Instant::now();
                pending_bytes = 0;
            }
            pending_bytes = pending_bytes.saturating_add(bytes);
            pending_items = pending_items.saturating_add(items);
            pending.push(batch);
            if pending.len() == self.batch_limits.max_blocks
                || pending_items >= self.batch_limits.max_items
                || self
                    .budget
                    .is_some_and(|(max, age)| pending_bytes >= max || started.elapsed() >= age)
            {
                if !keep_running(&report) {
                    return Ok(report);
                }
                self.commit(
                    &mut pending,
                    plan.first_height,
                    &retention,
                    projection,
                    &mut report,
                )?;
                pending_items = 0;
            }
        }
        if !keep_running(&report) {
            return Ok(report);
        }
        self.commit(
            &mut pending,
            plan.first_height,
            &retention,
            projection,
            &mut report,
        )?;
        keep_running(&report);
        Ok(report)
    }

    fn commit(
        &mut self,
        pending: &mut Vec<BlockBatch>,
        first_height: u64,
        retention: &RetentionPolicy,
        projection: Option<Projection>,
        report: &mut ScanReport,
    ) -> Result<(), StorageError> {
        let Some(last) = pending.last() else {
            return Ok(());
        };
        self.store
            .apply_projected_blocks(pending, first_height, retention, projection)?;
        report.checkpoint = Some(Checkpoint {
            height: last.height,
            hash: last.hash,
        });
        report.blocks_scanned += pending.len() as u64;
        pending.clear();
        Ok(())
    }

    fn build_plan(&self, projection: Option<Projection>) -> Result<ScanPlan, IndexError> {
        self.store.check_projection(projection)?;
        let stable_tip = self.source.stable_tip()?;
        let checkpoint = self.store.checkpoint()?;
        let window_start = self.policy.scan.first_height(stable_tip.height);
        let anchor_height = window_start - 1;

        if let Some(saved) = checkpoint {
            if saved.height > stable_tip.height {
                return Err(IndexError::CheckpointAhead {
                    checkpoint: saved.height,
                    stable_tip: stable_tip.height,
                });
            }
            if saved.height < anchor_height {
                return Err(IndexError::CheckpointOutsideWindow {
                    checkpoint: saved.height,
                    window_start,
                });
            }
            let first_height = self
                .store
                .first_height()?
                .ok_or(IndexError::MissingInitialHeight)?;
            if self.policy.scan == ScanMode::All && first_height > 1 {
                return Err(IndexError::FullScanRequiresRebuild { first_height });
            }
            if self.canonical_hash(saved.height, &stable_tip)? != saved.hash {
                return Err(IndexError::CheckpointMismatch {
                    height: saved.height,
                });
            }
            let blocks =
                (saved.height < stable_tip.height).then(|| saved.height + 1..=stable_tip.height);
            return Ok(ScanPlan {
                stable_tip,
                parent_hash: saved.hash,
                checkpoint: Some(saved),
                first_height,
                blocks,
            });
        }

        let parent_hash = self.canonical_hash(anchor_height, &stable_tip)?;
        let blocks =
            (window_start <= stable_tip.height).then_some(window_start..=stable_tip.height);
        Ok(ScanPlan {
            stable_tip,
            checkpoint: None,
            first_height: window_start,
            blocks,
            parent_hash,
        })
    }

    fn canonical_hash(
        &self,
        height: u64,
        stable_tip: &Checkpoint,
    ) -> Result<BlockHash, IndexError> {
        if height == stable_tip.height {
            return Ok(stable_tip.hash);
        }
        self.source
            .hash_at(height)?
            .ok_or(IndexError::MissingHash { height })
    }
}
