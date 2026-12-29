//! Read stable explorer input without coupling the indexer to a node or codec.

use thiserror::Error;

use crate::policy::Projection;
use crate::storage::{BlockBatch, BlockHash, Checkpoint};

/// Canonical, inclusive stable prefix. Height zero is the genesis anchor.
/// A source must keep the hash of any advertised stable height immutable.
pub trait BlockSource {
    /// Identifies the projection schema and its supported history tables.
    fn projection(&self) -> Option<Projection> {
        None
    }

    fn stable_tip(&self) -> Result<Checkpoint, SourceError>;
    fn hash_at(&self, height: u64) -> Result<Option<BlockHash>, SourceError>;
    /// Materialize a stable block. The indexer starts scanning at height one.
    fn block_at(&self, height: u64) -> Result<Option<BlockBatch>, SourceError>;
}

#[derive(Debug, Error)]
pub enum SourceError {
    #[error("chain source read: {0}")]
    Read(String),
    #[error("block decode or projection: {0}")]
    Decode(String),
    #[error("stable block at height {0} is unavailable")]
    MissingStable(u64),
    #[error("block hash disagrees with the stable anchor at height {0}")]
    AnchorMismatch(u64),
}
