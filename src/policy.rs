use std::{collections::BTreeMap, fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryTable {
    CoinTransfer,
    DefiOperate,
    AssetCreate,
    ContractDeploy,
    ContractUpdate,
    Transaction,
    VmLog,
    Block,
    P2shProof,
    Account,
    ContractCall,
}

impl HistoryTable {
    pub const ALL: [Self; 11] = [
        Self::CoinTransfer,
        Self::DefiOperate,
        Self::AssetCreate,
        Self::ContractDeploy,
        Self::ContractUpdate,
        Self::Transaction,
        Self::VmLog,
        Self::Block,
        Self::P2shProof,
        Self::Account,
        Self::ContractCall,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CoinTransfer => "coin_transfer",
            Self::DefiOperate => "defi_operate",
            Self::AssetCreate => "asset_create",
            Self::ContractDeploy => "contract_deploy",
            Self::ContractUpdate => "contract_update",
            Self::Transaction => "transaction",
            Self::VmLog => "vm_log",
            Self::Block => "block",
            Self::P2shProof => "p2sh_proof",
            Self::Account => "account",
            Self::ContractCall => "contract_call",
        }
    }

    pub const fn is_history(self) -> bool {
        !matches!(self, Self::Account | Self::ContractCall)
    }
}

impl fmt::Display for HistoryTable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for HistoryTable {
    type Err = PolicyError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|table| table.as_str() == value)
            .ok_or_else(|| PolicyError::UnknownHistoryTable(value.to_owned()))
    }
}

/// Identifies a version of a source's event and aggregate projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Projection {
    /// Versioned identifier. Change it whenever projected data semantics change.
    pub name: &'static str,
    /// History tables whose event stream the source produces.
    pub tables: &'static [HistoryTable],
}

/// Bounds the number of stable blocks and their derived items in a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BatchLimits {
    pub max_blocks: usize,
    /// Counts projected history events and aggregate deltas. A block that
    /// exceeds this limit is committed in a transaction of its own.
    pub max_items: usize,
}

impl Default for BatchLimits {
    fn default() -> Self {
        Self {
            max_blocks: 32,
            max_items: 4096,
        }
    }
}

impl BatchLimits {
    pub(crate) fn validate(self) -> Result<(), PolicyError> {
        if self.max_blocks == 0 || self.max_items == 0 {
            return Err(PolicyError::ZeroBatchLimit);
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanMode {
    #[default]
    All,
    Recent(u64),
}

impl ScanMode {
    pub(crate) fn first_height(self, stable_height: u64) -> u64 {
        match self {
            Self::All => 1,
            Self::Recent(blocks) => stable_height.saturating_sub(blocks - 1).max(1),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TableRetention {
    /// The exact maximum number of rows retained for the table.
    pub max_rows: Option<u64>,
    /// The maximum total UTF-8 byte length of retained JSON payloads.
    pub max_payload_bytes: Option<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionPolicy {
    pub rolling_blocks: Option<u64>,
    pub tables: BTreeMap<HistoryTable, TableRetention>,
}

impl RetentionPolicy {
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.rolling_blocks == Some(0) {
            return Err(PolicyError::ZeroRollingBlocks);
        }
        if let Some(table) = self.tables.keys().find(|table| !table.is_history()) {
            return Err(PolicyError::CumulativeTable(*table));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexPolicy {
    pub scan: ScanMode,
    pub retention: RetentionPolicy,
}

impl IndexPolicy {
    pub fn effective_retention(&self) -> Result<RetentionPolicy, PolicyError> {
        self.retention.validate()?;
        let mut retention = self.retention.clone();
        if let ScanMode::Recent(blocks) = self.scan {
            if blocks == 0 {
                return Err(PolicyError::ZeroRecentBlocks);
            }
            retention.rolling_blocks = Some(retention.rolling_blocks.unwrap_or(blocks).min(blocks));
        }
        Ok(retention)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("the recent scan window must include at least one block")]
    ZeroRecentBlocks,
    #[error("the rolling history window must include at least one block")]
    ZeroRollingBlocks,
    #[error("both batch limits must be greater than zero")]
    ZeroBatchLimit,
    #[error("unknown history table {0}")]
    UnknownHistoryTable(String),
    #[error("{0} is a cumulative dataset and has no history retention rule")]
    CumulativeTable(HistoryTable),
}
