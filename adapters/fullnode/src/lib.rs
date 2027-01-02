//! In-process Hascan indexing of the validated mainnet stable prefix.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chain::StableBlocks;
use hascan::{
    BatchLimits, BlockBatch, BlockHash, BlockSource, Checkpoint, Projection, SourceError, Store,
};
use mainnet::MainnetChain;

use hascan_projection as project;
pub use project::{PROJECTION, block_events, project_range};
mod objects;
mod ranking;
pub use objects::{CacheConfig, Limits, ObjectConfig, ObjectHistory};
mod receipts;
pub use project::BalanceRanking;
pub use receipts::{LiveReceipts, ReceiptCacheConfig};

pub(crate) fn storage_error(error: hascan::StorageError) -> sys::Error {
    if error.is_busy() {
        sys::errc("index_retry", format!("hascan storage: {error}"))
    } else {
        sys::errf!("hascan storage: {error}")
    }
}

// Transfer verified, immutable bodies to the receipt projection only after
// SQLite succeeds. A cache miss always uses the pinned stable reader.
#[derive(Default)]
struct ScanBodies {
    tip: Option<mainnet::BlockRef>,
    earlier: std::collections::BTreeMap<u64, mainnet::BlockRef>,
    wire_bytes: usize,
    transactions: usize,
}

impl ScanBodies {
    const MAX_WIRE: usize = 128 << 10;
    const MAX_TX: usize = 256;

    fn remember(&mut self, block: mainnet::BlockRef, tip: u64) {
        let height = block.block().header.height;
        if height == tip {
            self.tip = Some(block);
            return;
        }
        // Only a short tail can be useful in a long initial local rebuild.
        // Independent wire and transaction caps bound retained decoded data.
        let count = block.block().txs.len();
        if count <= 1
            || tip.saturating_sub(height) >= 256
            || count > Self::MAX_TX - self.transactions
        {
            return;
        }
        let bytes = block.bytes().len();
        if bytes > Self::MAX_WIRE - self.wire_bytes {
            return;
        }
        self.wire_bytes += bytes;
        self.transactions += count;
        self.earlier.insert(height, block);
    }
}

struct StableSource<'a, 'b> {
    blocks: &'a StableBlocks<'b, MainnetChain>,
    tip: Checkpoint,
    projector: std::cell::RefCell<project::Projector>,
    bodies: std::cell::RefCell<ScanBodies>,
}

impl<'a, 'b> StableSource<'a, 'b> {
    fn new(blocks: &'a StableBlocks<'b, MainnetChain>, stop_at: u64) -> Result<Self, SourceError> {
        let stable = blocks.tip();
        let height = if stop_at == 0 {
            stable.height
        } else {
            stable.height.min(stop_at)
        };
        let hash = blocks
            .hash(height)
            .map_err(|error| SourceError::Read(error.to_string()))?
            .ok_or(SourceError::MissingStable(height))?;
        if height == stable.height && hash != stable.block_hash {
            return Err(SourceError::AnchorMismatch(height));
        }
        Ok(Self {
            blocks,
            bodies: Default::default(),
            projector: Default::default(),
            tip: Checkpoint {
                height,
                hash: *hash.as_array(),
            },
        })
    }
}

impl BlockSource for StableSource<'_, '_> {
    fn projection(&self) -> Option<Projection> {
        Some(project::PROJECTION)
    }

    fn stable_tip(&self) -> Result<Checkpoint, SourceError> {
        Ok(self.tip)
    }

    fn hash_at(&self, height: u64) -> Result<Option<BlockHash>, SourceError> {
        if height > self.tip.height {
            return Ok(None);
        }
        self.blocks
            .hash(height)
            .map(|hash| hash.map(|hash| *hash.as_array()))
            .map_err(|error| SourceError::Read(error.to_string()))
    }

    fn block_at(&self, height: u64) -> Result<Option<BlockBatch>, SourceError> {
        if height > self.tip.height {
            return Ok(None);
        }
        let block = self
            .blocks
            .block(height)
            .map_err(|error| SourceError::Read(error.to_string()))?;
        let events = block
            .as_ref()
            .map(|block| self.projector.borrow_mut().block_events(block))
            .transpose()?;
        if let Some(block) = block {
            self.bodies.borrow_mut().remember(block, self.tip.height);
        }
        Ok(events)
    }
}

#[derive(Clone, Copy)]
pub struct SnapshotSettings {
    pub pause: bool,
    pub interval: u64,
    pub restore: u64,
}

impl Default for SnapshotSettings {
    fn default() -> Self {
        Self {
            pause: false,
            interval: 10_000,
            restore: 0,
        }
    }
}

fn stable_hash(blocks: &StableBlocks<'_, MainnetChain>, height: u64) -> sys::Ret<BlockHash> {
    blocks
        .hash(height)?
        .map(|hash| *hash.as_array())
        .ok_or_else(|| sys::errf!("hascan height {height} exceeds stable prefix"))
}

pub fn manual_snapshot(
    path: &Path,
    reader: &chain::ChainReader<MainnetChain>,
) -> sys::Ret<Checkpoint> {
    let mut store = Store::open(path).map_err(storage_error)?;
    store
        .check_projection(Some(project::PROJECTION))
        .map_err(storage_error)?;
    let cp = store
        .checkpoint()
        .map_err(storage_error)?
        .ok_or_else(|| sys::errc("snapshot_empty", "no indexed block"))?;
    let blocks = reader.stable_blocks()?;
    if cp.height > blocks.tip().height || stable_hash(&blocks, cp.height)? != cp.hash {
        return Err(sys::errc(
            "snapshot_mismatch",
            "scan checkpoint is outside the stable chain",
        ));
    }
    store
        .save_snapshot(
            &path.with_file_name("snapshots"),
            stable_hash(&blocks, 0)?,
            cp,
            false,
        )
        .map_err(|error| match error {
            hascan::StorageError::CheckpointChanged => {
                sys::errc("index_retry", "scan checkpoint advanced")
            }
            other => storage_error(other),
        })?;
    Ok(cp)
}

const BURST: u64 = 32;
const QUIET: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Catchup {
    initialized: bool,
    pending: bool,
    last_rank: Option<(u64, Instant)>,
    skipped_backup: Option<u64>,
}

impl Catchup {
    fn rank_due(&self, height: u64) -> bool {
        self.last_rank.is_none_or(|(h, time)| {
            height.saturating_sub(h) >= 16_384 || time.elapsed() >= Duration::from_secs(60)
        })
    }
}

fn snapshot_due(saved: Option<u64>, height: u64, interval: u64) -> bool {
    interval != 0 && height != 0 && saved.is_none_or(|h| h / interval < height / interval)
}

/// Owns the index while scanning the stable chain.
pub struct Hascan {
    store: Store,
    index_progress: sys::display::ReplaceableLine,
    batch_blocks: usize,
    small_machine: bool,
    stop_at: u64,
    complete: bool,
    objects: Option<ObjectHistory>,
    snapshots: SnapshotSettings,
    directory: Option<PathBuf>,
    catchup: Catchup,
    optimize: bool,
    sparse: bool,
}

impl Hascan {
    pub fn open(
        path: Option<&Path>,
        synchronous: &str,
        batch_blocks: usize,
        stop_at: u64,
        snapshots: SnapshotSettings,
    ) -> sys::Ret<Self> {
        if snapshots.restore != 0 && (!snapshots.pause || path.is_none()) {
            return Err(sys::errf!(
                "restore_snapshot requires pause and a persistent index"
            ));
        }
        let directory = path.map(|path| path.with_file_name("snapshots"));
        let mut store = match path {
            Some(path) => Store::open(path),
            None => Store::open_in_memory(),
        }
        .map_err(|error| sys::errf!("open hascan store: {error}"))?;
        store
            .set_synchronous(synchronous)
            .map_err(|error| sys::errf!("configure hascan store: {error}"))?;
        if let Some(dir) = &directory {
            store.finish_snapshot_cleanup(dir).map_err(storage_error)?;
        }
        Ok(Self {
            snapshots,
            directory,
            store,
            index_progress: Default::default(),
            batch_blocks,
            small_machine: false,
            stop_at,
            complete: false,
            catchup: Catchup::default(),
            optimize: true,
            sparse: true,
            objects: None,
        })
    }

    /// Limit projection memory without changing retention or splitting a block.
    pub fn with_small_machine(mut self, enabled: bool) -> Self {
        self.small_machine = enabled;
        self
    }

    pub fn with_catchup(mut self, enabled: bool, sparse_snapshots: bool) -> Self {
        self.optimize = enabled;
        self.sparse = enabled && sparse_snapshots;
        self
    }

    fn save_auto(&mut self, blocks: &StableBlocks<'_, MainnetChain>, cp: Checkpoint) -> sys::Rerr {
        let dir = self.directory.as_ref().expect("persistent snapshots");
        let genesis = stable_hash(blocks, 0)?;
        if self.sparse {
            if self
                .catchup
                .skipped_backup
                .is_some_and(|h| cp.height.saturating_sub(h) < self.snapshots.interval)
            {
                return Ok(());
            }
            match self.store.save_managed_snapshot(dir, genesis, cp) {
                Err(hascan::StorageError::SnapshotBudget) => {
                    self.catchup.skipped_backup = Some(cp.height);
                    sys::notice!(
                        "[hascan] automatic snapshot {} exceeds budget, preserving previous backup",
                        cp.height
                    );
                    return Ok(());
                }
                other => other.map_err(storage_error)?,
            }
        } else {
            self.store
                .save_snapshot(dir, genesis, cp, true)
                .map_err(storage_error)?;
        }
        sys::notice!("[hascan] saved snapshot {}", cp.height);
        Ok(())
    }

    fn publish_rank(
        &mut self,
        blocks: &StableBlocks<'_, MainnetChain>,
        stopping: &dyn Fn() -> bool,
    ) -> sys::Rerr {
        ranking::publish(&mut self.store, blocks, stopping)?;
        self.catchup.last_rank = Some((blocks.tip().height, Instant::now()));
        Ok(())
    }

    pub fn with_objects(mut self, objects: ObjectHistory) -> Self {
        self.objects = Some(objects);
        self
    }

    fn scan_to(
        &mut self,
        source: &StableSource<'_, '_>,
        bulk: bool,
        stopping: &dyn Fn() -> bool,
    ) -> sys::Ret<Option<Checkpoint>> {
        let mut last = None;
        let mut limits = BatchLimits {
            max_blocks: self.batch_blocks,
            ..BatchLimits::default()
        };
        if self.small_machine {
            limits.max_items = 1024;
        }
        let mut indexer =
            hascan::Indexer::new(source, &mut self.store, hascan::IndexPolicy::default())
                .with_batch_limits(limits);
        if self.small_machine || bulk {
            let bytes = if self.small_machine { 2 << 20 } else { 8 << 20 };
            indexer = indexer.with_batch_budget(bytes, Duration::from_millis(250));
        }
        let report = indexer
            .run_controlled(|report| {
                if let Some(checkpoint) = report.checkpoint
                    && report.blocks_scanned > 0
                    && last != Some(checkpoint.height)
                {
                    self.index_progress.update(format_args!(
                        "[hascan] indexed height={} target={}",
                        checkpoint.height, report.stable_tip.height
                    ));
                    last = Some(checkpoint.height);
                }
                !stopping()
            })
            .map_err(|error| match error {
                hascan::IndexError::Storage(storage) => storage_error(storage),
                error => sys::errf!("hascan index: {error}"),
            })?;
        Ok(report.checkpoint)
    }
}

impl chain::Indexer<MainnetChain> for Hascan {
    fn coalesce(&self, pending: u64) -> Option<(u64, Duration)> {
        // The node normally publishes 64 blocks at a time. Waiting for 200
        // would usually produce 256 and an extra 56-block tail transaction.
        let limit = self.batch_blocks.min(256) as u64;
        let target = if limit < 64 { limit } else { limit / 64 * 64 };
        (self.optimize && !self.complete && self.stop_at == 0 && pending >= BURST)
            .then_some((target, Duration::from_millis(125)))
    }

    fn flush_after(&self) -> Option<Duration> {
        self.catchup.pending.then_some(QUIET)
    }

    fn flush(
        &mut self,
        blocks: &StableBlocks<'_, MainnetChain>,
        stopping: &dyn Fn() -> bool,
    ) -> sys::Rerr {
        if !self.catchup.pending || stopping() {
            return Ok(());
        }
        let cp = self
            .store
            .checkpoint()
            .map_err(storage_error)?
            .ok_or_else(|| sys::errf!("missing catch-up checkpoint"))?;
        if cp.height != blocks.tip().height || cp.hash != *blocks.tip().block_hash.as_array() {
            return Err(sys::errf!("deferred publication anchor mismatch"));
        }
        if let Some(objects) = &self.objects {
            objects.scan(blocks, cp.height, ScanBodies::default(), false, stopping)?;
        }
        if self.sparse
            && self.directory.is_some()
            && snapshot_due(
                self.store.last_auto_snapshot().map_err(storage_error)?,
                cp.height,
                self.snapshots.interval,
            )
        {
            self.save_auto(blocks, cp)?;
        }
        self.publish_rank(blocks, stopping)?;
        self.catchup.pending = false;
        // The burst's decoded blocks and temporary projections are now gone.
        // Ask glibc to release free arena pages once on idle, never per block.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // SAFETY: malloc_trim is thread-safe and takes no pointers.
        unsafe {
            libc::malloc_trim(0);
        }
        Ok(())
    }

    fn scan(
        &mut self,
        blocks: &StableBlocks<'_, MainnetChain>,
        stopping: &dyn Fn() -> bool,
    ) -> sys::Rerr {
        if self.complete || stopping() {
            return Ok(());
        }
        if self.snapshots.pause {
            let height = self.snapshots.restore;
            if height != 0 {
                self.store
                    .check_projection(Some(project::PROJECTION))
                    .map_err(storage_error)?;
                let target = Checkpoint {
                    height,
                    hash: stable_hash(blocks, height)?,
                };
                let dir = self
                    .directory
                    .as_ref()
                    .expect("validated persistent restore");
                self.store
                    .restore_snapshot(dir, stable_hash(blocks, 0)?, target)
                    .map_err(storage_error)?;
                sys::notice!("[hascan] restored snapshot {height}");
            }
            self.complete = true;
            sys::notice!("[hascan] scanning paused");
            return Ok(());
        }
        let target = if self.stop_at == 0 {
            blocks.tip().height
        } else {
            self.stop_at.min(blocks.tip().height)
        };
        let interval = self.snapshots.interval;
        let automatic = self.directory.is_some() && interval != 0;
        let mut saved = self.store.last_auto_snapshot().map_err(storage_error)?;
        let mut height = self
            .store
            .checkpoint()
            .map_err(storage_error)?
            .map_or(0, |cp| cp.height);
        let bulk = self.optimize && target.saturating_sub(height) >= BURST;
        let limited = self.stop_at != 0 && target == self.stop_at;
        // An initial local rebuild has no worker yet. Always finish it inline.
        let defer = bulk && self.catchup.initialized && !limited;
        let sparse = self.sparse && (bulk || self.catchup.pending || !self.catchup.initialized);
        self.catchup.initialized = true;
        let bodies = loop {
            // Finish the initial local catch-up once. On subsequent scans split
            // at each exact boundary, even if a normal batch would cross it.
            let end = if automatic
                && !sparse
                && let Some(previous) = saved
            {
                if height > previous && height.is_multiple_of(interval) {
                    // Retry a checkpoint committed just before interruption.
                    height.min(target)
                } else {
                    target.min(height.saturating_add(interval - height % interval))
                }
            } else {
                target
            };
            let source = StableSource::new(blocks, end)
                .map_err(|e| sys::errf!("hascan stable source: {e}"))?;
            let Some(cp) = self.scan_to(&source, bulk, stopping)? else {
                return Ok(());
            };
            if stopping() {
                return Ok(());
            }
            height = cp.height;
            let due = if sparse {
                !defer && snapshot_due(saved, height, interval)
            } else {
                saved.is_none()
                    || (interval != 0 && height.is_multiple_of(interval) && saved != Some(height))
            };
            if automatic && due {
                self.save_auto(blocks, cp)?;
                saved = Some(height);
            }
            if height >= target {
                break source.bodies.into_inner();
            }
        };
        if let Some(objects) = &self.objects {
            objects.scan(blocks, height, bodies, defer, stopping)?;
        }
        if !defer || self.catchup.rank_due(height) {
            self.publish_rank(blocks, stopping)?;
        }
        self.catchup.pending = defer;
        self.complete = limited;
        Ok(())
    }
}

#[cfg(test)]
mod catchup_tests {
    use super::*;
    use chain::Indexer;

    #[test]
    fn reuse_keeps_only_recent_small_non_coinbase_bodies_and_the_tip() {
        use base::types::{BlockBuilder, TX_TYPE_2, TxBuilder};
        use engine::EngineConfig;
        use field::{Address, Amount};
        let genesis = mainnet::Mainnet.genesis().unwrap();
        let policy = mainnet::params::address_policy();
        let context = policy.context();
        let tx: mainnet::TxRef =
            TxBuilder::standard_by(TX_TYPE_2, Address::default(), Amount::zhu(1), 1)
                .unwrap()
                .finalize(context)
                .unwrap();
        let make = |height| {
            let mut b = BlockBuilder::new(genesis.block().header);
            b.set_height(height);
            b.push_transaction(genesis.block().txs[0].clone()).unwrap();
            b.push_transaction(tx.clone()).unwrap();
            b.update_mrklroot();
            b.finalize(mainnet::block_hash, context).unwrap()
        };
        let mut cache = ScanBodies::default();
        cache.remember(genesis.clone(), 200);
        cache.remember(make(1), 257);
        assert!(cache.earlier.is_empty());
        for h in 2..=257 {
            cache.remember(make(h), 257);
        }
        assert!(cache.wire_bytes <= ScanBodies::MAX_WIRE);
        assert_eq!(cache.transactions, ScanBodies::MAX_TX);
        assert_eq!(cache.earlier.len(), 128);
        assert_eq!(cache.earlier[&2].hash(), make(2).hash());
        assert_eq!(cache.tip.unwrap().hash(), make(257).hash());
        let mut full = ScanBodies {
            wire_bytes: ScanBodies::MAX_WIRE,
            ..Default::default()
        };
        full.remember(make(2), 3);
        assert!(full.earlier.is_empty());
    }

    #[test]
    fn burst_wait_is_bounded_and_single_blocks_are_immediate() {
        let mut scan = Hascan::open(None, "NORMAL", 1000, 0, SnapshotSettings::default()).unwrap();
        assert_eq!(scan.coalesce(1), None);
        assert_eq!(scan.coalesce(64), Some((256, Duration::from_millis(125))));
        scan.batch_blocks = 200;
        assert_eq!(scan.coalesce(64), Some((192, Duration::from_millis(125))));
        scan.batch_blocks = 40;
        assert_eq!(scan.coalesce(32), Some((40, Duration::from_millis(125))));
        assert_eq!(scan.flush_after(), None);
        scan.catchup.pending = true;
        assert_eq!(scan.flush_after(), Some(QUIET));
        scan.stop_at = 100;
        assert_eq!(scan.coalesce(64), None);
        scan.stop_at = 0;
        assert_eq!(scan.with_catchup(false, true).coalesce(64), None);
    }

    #[test]
    fn sparse_backup_boundaries_and_ranking_both_have_a_tail() {
        assert!(!snapshot_due(None, 0, 10));
        assert!(!snapshot_due(None, 10, 0));
        assert!(snapshot_due(None, 6, 10));
        assert!(!snapshot_due(Some(6), 9, 10));
        assert!(snapshot_due(Some(6), 25, 10));
        assert!(!snapshot_due(Some(25), 29, 10));
        let mut state = Catchup::default();
        assert!(state.rank_due(64));
        state.last_rank = Some((64, Instant::now()));
        assert!(!state.rank_due(128));
        assert!(state.rank_due(64 + 16_384));
        state.last_rank = Some((64, Instant::now() - Duration::from_secs(61)));
        assert!(state.rank_due(128));
    }
}
