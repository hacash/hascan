//! In-process Hascan indexing of the validated mainnet stable prefix.

use std::path::{Path, PathBuf};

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

struct StableSource<'a, 'b> {
    blocks: &'a StableBlocks<'b, MainnetChain>,
    tip: Checkpoint,
    tip_block: std::cell::RefCell<Option<mainnet::BlockRef>>,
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
            tip_block: Default::default(),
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
        let events = block.as_ref().map(project::block_events).transpose()?;
        // The common one-block increment can reuse this exact block for both
        // projections, including the stable timestamp for holding periods.
        if height == self.tip.height {
            self.tip_block.replace(block);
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

/// Owns the index while scanning the stable chain.
pub struct Hascan {
    store: Store,
    batch_blocks: usize,
    stop_at: u64,
    complete: bool,
    objects: Option<ObjectHistory>,
    snapshots: SnapshotSettings,
    directory: Option<PathBuf>,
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
            batch_blocks,
            stop_at,
            complete: false,
            objects: None,
        })
    }

    pub fn with_objects(mut self, objects: ObjectHistory) -> Self {
        self.objects = Some(objects);
        self
    }

    fn scan_to(
        &mut self,
        source: &StableSource<'_, '_>,
        stopping: &dyn Fn() -> bool,
    ) -> sys::Ret<Option<Checkpoint>> {
        let mut last = None;
        let limits = BatchLimits {
            max_blocks: self.batch_blocks,
            ..BatchLimits::default()
        };
        let report = hascan::Indexer::new(source, &mut self.store, hascan::IndexPolicy::default())
            .with_batch_limits(limits)
            .run_controlled(|report| {
                if let Some(checkpoint) = report.checkpoint
                    && last != Some(checkpoint.height)
                {
                    eprintln!(
                        "[hascan] indexed height={} target={}",
                        checkpoint.height, report.stable_tip.height
                    );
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
                eprintln!("[hascan] restored snapshot {height}");
            }
            self.complete = true;
            eprintln!("[hascan] scanning paused");
            return Ok(());
        }
        let target = StableSource::new(blocks, self.stop_at)
            .map_err(|e| sys::errf!("hascan stable source: {e}"))?
            .tip
            .height;
        let interval = self.snapshots.interval;
        let automatic = self.directory.is_some() && interval != 0;
        let mut saved = self.store.last_auto_snapshot().map_err(storage_error)?;
        let mut height = self
            .store
            .checkpoint()
            .map_err(storage_error)?
            .map_or(0, |cp| cp.height);
        let tip_block = loop {
            // Finish the initial local catch-up once. On subsequent scans split
            // at each exact boundary, even if a normal batch would cross it.
            let end = if automatic && let Some(previous) = saved {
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
            let Some(cp) = self.scan_to(&source, stopping)? else {
                return Ok(());
            };
            if stopping() {
                return Ok(());
            }
            height = cp.height;
            if automatic
                && (saved.is_none() || (height.is_multiple_of(interval) && saved != Some(height)))
            {
                let dir = self.directory.as_ref().expect("persistent snapshots");
                self.store
                    .save_snapshot(dir, stable_hash(blocks, 0)?, cp, true)
                    .map_err(storage_error)?;
                saved = Some(height);
                eprintln!("[hascan] saved snapshot {height}");
            }
            if height >= target {
                break source.tip_block.into_inner();
            }
        };
        ranking::publish(&mut self.store, blocks, stopping)?;
        if let Some(objects) = &self.objects {
            objects.scan(blocks, height, tip_block, stopping)?;
        }
        self.complete = self.stop_at != 0 && height >= self.stop_at;
        Ok(())
    }
}
