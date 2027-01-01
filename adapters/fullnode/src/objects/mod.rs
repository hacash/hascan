//! Rebuildable object histories. Never persist a second copy of the receipts.
mod codec;
mod disk;
mod pages;
use codec::Key;
pub use disk::CacheConfig;
use disk::Disk;
mod project;
mod query;
#[cfg(test)]
mod tests;

use base::corestate::CoreStateRead;
use chain::StableBlocks;
use field::{Address, DiamondName, Fold64};
use mainnet::MainnetChain;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, RwLock},
};
use sys::{Ret, errf};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub enabled: bool,
    pub keep_blocks: u64,
    pub prune_through: u64,
    pub max_events: usize,
    pub max_bytes: usize,
}
impl Limits {
    pub fn diamond() -> Self {
        Self {
            enabled: false,
            keep_blocks: 0,
            prune_through: 0,
            max_events: 400_000,
            max_bytes: 64 << 20,
        }
    }
    pub fn asset() -> Self {
        Self {
            max_events: 50_000,
            max_bytes: 8 << 20,
            ..Self::diamond()
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct ObjectConfig {
    pub diamond: Limits,
    pub asset: Limits,
    pub max_pairs: usize,
}
#[cfg(test)]
fn both_histories() -> ObjectConfig {
    let mut config = ObjectConfig::default();
    config.diamond.enabled = true;
    config.asset.enabled = true;
    config
}

impl Default for ObjectConfig {
    fn default() -> Self {
        Self {
            diamond: Limits::diamond(),
            asset: Limits::asset(),
            max_pairs: 100_000,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Mint,
    Transfer,
    Directed,
    Delivery,
    EscrowIn,
    EscrowOut,
    Burn,
    Issue,
    Push,
    Clean,
    Edit,
    Move,
    Drop,
}
impl Kind {
    fn transfer(self) -> bool {
        matches!(self, Self::Transfer | Self::Directed | Self::Delivery)
    }
    fn name(self) -> &'static str {
        use Kind::*;
        match self {
            Mint => "diamond_mint",
            Transfer => "transfer",
            Directed => "tex_directed",
            Delivery => "tex_delivery",
            EscrowIn => "tex_debit",
            EscrowOut => "tex_credit",
            Burn => "burn",
            Issue => "asset_create",
            Push => "inscription_push",
            Clean => "inscription_clean",
            Edit => "inscription_edit",
            Move => "inscription_move",
            Drop => "inscription_drop",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Row {
    height: u64,
    timestamp: u64,
    tx: u32,
    event: u32,
    id: [u8; 32],
    kind: Kind,
    from: Option<Address>,
    to: Option<Address>,
    amount: u64,
}

struct History<K> {
    limits: Limits,
    paged: bool,
    segments: VecDeque<pages::Segment>,
    // Only administrative, process-local pruning uses this extra filter.
    temporary: u64,
    sealed_count: usize,
    sealed_bytes: usize,
    rows: VecDeque<(Row, Box<[K]>)>,
    // Batch members reference one row. Absolute sequence numbers survive front eviction.
    posts: BTreeMap<K, VecDeque<u32>>,
    base: u32,
    bytes: usize,
    pruned: u64,
    gap: u64,
}
impl<K: Ord + Copy> History<K> {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            paged: false,
            segments: VecDeque::new(),
            temporary: 0,
            sealed_count: 0,
            sealed_bytes: 0,
            rows: VecDeque::new(),
            posts: BTreeMap::new(),
            base: 0,
            bytes: 0,
            pruned: 0,
            gap: 0,
        }
    }
    fn charge(n: usize) -> usize {
        size_of::<(Row, Box<[K]>)>() + n * (size_of::<K>() + size_of::<u32>())
    }
    fn prune(&mut self, through: u64) {
        self.pruned = self.pruned.max(through);
        while self
            .segments
            .front()
            .is_some_and(|s| s.end() <= self.pruned)
        {
            for p in self.segments.pop_front().unwrap().events {
                self.sealed_count -= p.count as usize;
                self.sealed_bytes -= p.charge as usize;
            }
        }
        while self
            .rows
            .front()
            .is_some_and(|(r, _)| r.height <= self.pruned)
        {
            let (_, keys) = self.rows.pop_front().unwrap();
            self.bytes -= Self::charge(keys.len());
            if self.paged {
                continue;
            }
            for k in keys.iter() {
                let list = self.posts.get_mut(k).unwrap();
                let old = list.pop_front();
                debug_assert_eq!(old, Some(self.base));
                if list.is_empty() {
                    self.posts.remove(k);
                } else if list.capacity() > 64 && list.capacity() / 4 > list.len() {
                    list.shrink_to_fit();
                }
            }
            self.base = self.base.wrapping_add(1);
        }
        if self.rows.capacity() > 256 && self.rows.capacity() / 4 > self.rows.len() {
            self.rows.shrink_to_fit();
        }
    }
    fn advance(&mut self, height: u64, complete: bool) {
        if !complete {
            self.gap = height;
        }
        let mut cut = self.limits.prune_through.min(height);
        if self.limits.keep_blocks > 0 {
            cut = cut.max(height.saturating_sub(self.limits.keep_blocks));
        }
        if cut > self.pruned {
            self.prune(cut);
        }
    }
    fn push(&mut self, r: Row, keys: Box<[K]>) {
        if !self.limits.enabled || r.height <= self.pruned {
            return;
        }
        // At most u32::MAX live rows. Wrapping offsets remain unambiguous
        // even after billions of insertions in a long-running process.
        let seq = self.base.wrapping_add(self.rows.len() as u32);
        if !self.paged {
            for &k in keys.iter() {
                self.posts.entry(k).or_default().push_back(seq);
            }
        }
        self.bytes += Self::charge(keys.len());
        self.rows.push_back((r, keys));
        if self.paged {
            return;
        }
        while self.rows.len() > self.limits.max_events.min(u32::MAX as usize)
            || self.bytes > self.limits.max_bytes
        {
            self.prune(self.rows[0].0.height);
        }
    }
}

#[derive(Default)]
struct Holdings {
    limited: bool,
    issuer: Option<Address>,
    supply: u64,
    balances: BTreeMap<Address, u64>,
}
struct Index {
    config: ObjectConfig,
    disk: Option<Disk>,
    height: u64,
    tip_time: Option<u64>,
    hash: [u8; 32],
    diamonds: History<DiamondName>,
    assets: History<u64>,
    holdings: BTreeMap<u64, Holdings>,
    dirty: BTreeSet<(u64, Address)>,
    pairs: usize,
    max_pairs: usize,
    // Only for serials that could not even fit a metadata entry.
    omitted: bool,
    revision: [u8; 16],
    verified_at: Option<u64>,
}
impl Index {
    fn touch(&mut self, serial: u64, a: Address) {
        if self.dirty.contains(&(serial, a)) {
            return;
        }
        let existing = self
            .holdings
            .get(&serial)
            .is_some_and(|m| m.balances.contains_key(&a));
        if !existing
            && (self.pairs >= self.max_pairs
                || (self.holdings.len() >= self.max_pairs && !self.holdings.contains_key(&serial)))
        {
            if let Some(m) = self.holdings.get_mut(&serial) {
                m.limited = true;
            } else {
                self.omitted = true;
            }
            return;
        }
        let asset = self.holdings.entry(serial).or_default();
        if !existing {
            asset.balances.insert(a, 0);
            self.pairs += 1;
        }
        self.dirty.insert((serial, a));
    }
    fn limited(&self, serial: u64) -> bool {
        self.holdings
            .get(&serial)
            .map_or(self.omitted, |m| m.limited)
    }

    // Only a candidate overflow can require a balance-prefix walk. Free spent
    // slots first. The visitor reads the same pinned generation, one row at
    // a time, without another address set or a replay of historical receipts.
    fn reconcile(
        &mut self,
        state: CoreStateRead<'_>,
        balances: impl FnOnce(&mut dyn FnMut(&[u8], &[u8]) -> sys::Rerr) -> sys::Rerr,
    ) -> sys::Rerr {
        use field::{Balance, Decode};
        if self.verified_at == Some(self.height) && self.dirty.is_empty() {
            return Ok(());
        }
        // A collection gap may have changed a previously known balance.
        if self.verified_at.is_none_or(|h| h < self.assets.gap) {
            for (&serial, m) in &self.holdings {
                self.dirty
                    .extend(m.balances.keys().map(|&addr| (serial, addr)));
            }
        }
        while let Some(&(s, addr)) = self.dirty.first() {
            let serial = Fold64::from(s)?;
            let m = self.holdings.get_mut(&s).unwrap();
            if m.issuer.is_none() {
                let meta = state
                    .asset(&serial)?
                    .ok_or_else(|| errf!("missing asset {s}"))?;
                m.issuer = Some(meta.issuer);
                m.supply = meta.supply.uint();
            }
            let n = state
                .balance(&addr)?
                .and_then(|b| b.asset(serial))
                .map_or(0, |v| v.amount.uint());
            if n == 0 {
                m.balances.remove(&addr);
                self.pairs -= 1;
            } else {
                m.balances.insert(addr, n);
            }
            self.dirty.remove(&(s, addr));
        }
        // A complete supply proves no positive holder was skipped. Keep true
        // capacity failures local to the affected serial and retry when room opens.
        for m in self.holdings.values_mut().filter(|m| m.limited) {
            if m.supply != 0
                && m.balances.values().map(|&n| n as u128).sum::<u128>() == m.supply as u128
            {
                m.limited = false;
            }
        }
        if self.pairs < self.max_pairs
            && (self.omitted || self.holdings.values().any(|m| m.limited))
        {
            self.verified_at = None;
            self.holdings.retain(|_, m| !m.balances.is_empty());
            self.omitted = false;
            for m in self.holdings.values_mut() {
                m.limited = false;
            }
            balances(&mut |key, bytes| {
                let raw: [u8; 21] = key
                    .get(1..)
                    .and_then(|v| v.try_into().ok())
                    .ok_or_else(|| errf!("invalid balance key"))?;
                let addr = Address::from(raw);
                let (balance, used) = Balance::decode(bytes, state.0.decode_context())?;
                if used != bytes.len() {
                    return Err(errf!("invalid balance record"));
                }
                for value in balance.assets.as_list() {
                    let s = value.serial.uint();
                    let amount = value.amount.uint();
                    if amount == 0
                        || self
                            .holdings
                            .get(&s)
                            .is_some_and(|m| m.balances.contains_key(&addr))
                    {
                        continue;
                    }
                    if self.pairs >= self.max_pairs {
                        if let Some(m) = self.holdings.get_mut(&s) {
                            m.limited = true;
                        } else {
                            self.omitted = true;
                        }
                        continue;
                    }
                    self.holdings
                        .entry(s)
                        .or_default()
                        .balances
                        .insert(addr, amount);
                    self.pairs += 1;
                }
                Ok(())
            })
            .inspect_err(|_| self.omitted = true)?;
            // Do point reads after the iterator closes, including metadata for
            // assets that were absent from the bounded candidate set.
            for (&s, m) in self.holdings.iter_mut().filter(|(_, m)| m.issuer.is_none()) {
                let meta = state
                    .asset(&Fold64::from(s)?)?
                    .ok_or_else(|| errf!("missing asset {s}"))?;
                m.issuer = Some(meta.issuer);
                m.supply = meta.supply.uint();
            }
        }
        self.verified_at = Some(self.height);
        Ok(())
    }
}
#[derive(Clone)]
pub struct ObjectHistory(Arc<RwLock<Index>>);
impl Index {
    fn empty(mut c: ObjectConfig) -> Self {
        // Normalize before pruning, staging and checkpoint policy comparisons.
        for limits in [&mut c.asset, &mut c.diamond] {
            if limits.max_events == 0 {
                limits.max_events = usize::MAX;
            }
            if limits.max_bytes == 0 {
                limits.max_bytes = usize::MAX;
            }
        }
        if c.max_pairs == 0 {
            c.max_pairs = usize::MAX;
        }
        Self {
            config: c,
            disk: None,
            height: 0,
            tip_time: None,
            hash: [0; 32],
            diamonds: History::new(c.diamond),
            assets: History::new(c.asset),
            holdings: BTreeMap::new(),
            dirty: BTreeSet::new(),
            pairs: 0,
            max_pairs: c.max_pairs,
            omitted: false,
            revision: [0; 16],
            verified_at: None,
        }
    }
}
impl ObjectHistory {
    pub fn new(c: ObjectConfig) -> Self {
        Self(Arc::new(RwLock::new(Index::empty(c))))
    }
    pub(crate) fn scan(
        &self,
        blocks: &StableBlocks<'_, MainnetChain>,
        height: u64,
        mut bodies: super::ScanBodies,
        defer_commit: bool,
        stop: &dyn Fn() -> bool,
    ) -> Ret<()> {
        let mut index = self
            .0
            .write()
            .map_err(|_| errf!("object index unavailable"))?;
        if !index.diamonds.limits.enabled && !index.assets.limits.enabled {
            return Ok(());
        }
        let (revision, floor) = blocks.receipt_revision()?;
        // A rolling floor can move beyond the replayable tail at the next
        // publication. Preserve synchronous checkpoints for all such windows.
        let defer_commit = defer_commit
            && blocks.receipt_keep_blocks() == 0
            && index.diamonds.limits.keep_blocks == 0
            && index.assets.limits.keep_blocks == 0
            && index.revision == revision;
        index.bind_revision(revision)?;
        if index.disk.as_ref().is_some_and(|d| !d.ready) {
            let genesis = crate::stable_hash(blocks, 0)?;
            index.restore(genesis, height, |h| crate::stable_hash(blocks, h))?;
        }
        let before = index.height;
        let verified = index.verified_at;
        if index.height > 0
            && (index.height > height
                || blocks.hash(index.height)?.map(|h| *h.as_array()) != Some(index.hash))
        {
            return Err(errf!("object history stable anchor mismatch"));
        }
        // Honour a tighter node window even when a row was already in RAM.
        // A pruned diamond needs no lookups, but earlier asset events can
        // still supply candidates for the independent balance snapshot.
        let node_cut = blocks.receipt_pruned_through().max(floor).min(height);
        let cut = |l: Limits| {
            if !l.enabled {
                height
            } else {
                node_cut
                    .max(l.prune_through.min(height))
                    .max(if l.keep_blocks == 0 {
                        0
                    } else {
                        height.saturating_sub(l.keep_blocks)
                    })
            }
        };
        let d = cut(index.diamonds.limits);
        let a = cut(index.assets.limits);
        let changed = d > index.diamonds.pruned || a > index.assets.pruned;
        index.diamonds.prune(d);
        index.assets.prune(a);
        let skip = if index.assets.limits.enabled && index.max_pairs > 0 {
            node_cut
        } else {
            a.min(d)
        };
        if skip > index.height {
            index.hash = *blocks
                .hash(skip)?
                .ok_or_else(|| errf!("missing stable hash"))?
                .as_array();
            index.height = skip;
            index.assets.gap = skip;
        }
        if height > 0 && index.diamonds.limits.enabled && d < height {
            if bodies.tip.is_none() {
                bodies.tip = blocks.block(height)?;
            }
            index.tip_time = bodies
                .tip
                .as_ref()
                .map(|b| b.block().header.timestamp.value());
        }
        for h in index.height + 1..=height {
            if stop() {
                return index.commit();
            }
            let receipt = blocks.receipts(h)?;
            if let Some(r) = receipt.as_ref() {
                index.apply(h, r, || {
                    if h == height
                        && let Some(b) = bodies.tip.take()
                    {
                        return Ok(b);
                    }
                    if let Some(b) = bodies.earlier.remove(&h) {
                        return Ok(b);
                    }
                    blocks.block(h)?.ok_or_else(|| errf!("missing block {h}"))
                })?;
                index.hash = *r.block_hash.as_array();
            } else {
                index.diamonds.advance(h, false);
                index.assets.advance(h, false);
                index.hash = *blocks
                    .hash(h)?
                    .ok_or_else(|| errf!("missing stable hash"))?
                    .as_array();
            }
            index.height = h;
            index.maintain()?;
            if defer_commit && index.catchup_due() && h < height {
                index.commit()?;
            }
        }
        // A persistent collection outage must not trigger a full balance
        // refresh on every new block. Refresh once on return to coverage.
        if height == blocks.tip().height && index.assets.limits.enabled && index.assets.gap < height
        {
            blocks.with_state(|state| {
                index.reconcile(CoreStateRead::wrap(state), |visit| {
                    blocks.visit_prefix(&[base::corestate::KEY_BALANCE], visit)
                })
            })?;
        }
        let dirty = before != index.height
            || verified != index.verified_at
            || changed
            || index.disk.as_ref().is_some_and(|d| d.saved != height);
        if dirty && (!defer_commit || changed || index.catchup_due()) {
            index.commit()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod bench;
