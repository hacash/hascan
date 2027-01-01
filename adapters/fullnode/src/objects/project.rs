use super::*;
use base::{action::TransferAsset, types::TxProtocol};
use engine::receipts::{self as r, BlockReceipts, EventData, TexValue};
use fullnode_api::RECEIPT_PROFILE;
use mainnet::{
    BlockRef, MainnetAction as Action,
    receipt::{self as m, MainnetEvent as M},
};

fn coverage(features: &r::Features) -> (bool, bool) {
    let has = |group: &[r::Selector]| group.iter().all(|&s| features.contains(s));
    let common = has(r::TRANSFER) && has(r::TEX) && has(r::BURN);
    (
        common && has(m::INSCRIPTION) && has(m::DIAMOND_MINT),
        common && has(m::ASSET_CREATE),
    )
}

impl ObjectConfig {
    pub fn validate_receipts(&self, features: &r::Features) -> sys::Rerr {
        let (diamond, asset) = coverage(features);
        if self.diamond.enabled && !diamond {
            return Err(errf!(
                "[hascan.diamond_history] requires [receipt.collect] transfer, tex, burn and [receipt.collect.hacd] mint, inscription"
            ));
        }
        if self.asset.enabled && !asset {
            return Err(errf!(
                "[hascan.asset_history] requires [receipt.collect] transfer, tex, burn, asset_create"
            ));
        }
        Ok(())
    }
}

enum Target {
    Diamonds(Box<[DiamondName]>),
    Asset(u64),
}

impl Index {
    /// Decode only relevant selectors, and don't load the original block for
    /// coinbase-only heights, HAC or SAT transfers. Commit an entire block at once.
    pub(super) fn apply(
        &mut self,
        h: u64,
        record: &BlockReceipts,
        load: impl FnOnce() -> Ret<BlockRef>,
    ) -> sys::Rerr {
        use Kind::*;
        let (mut dia_ok, mut asset_ok) = coverage(&record.features);
        let retain = |l: Limits, cut: u64| l.enabled && h > cut.max(l.prune_through);
        let dia = retain(self.diamonds.limits, self.diamonds.pruned);
        let asset_rows = retain(self.assets.limits, self.assets.pruned);
        let asset = asset_rows || (self.assets.limits.enabled && self.max_pairs > 0);
        if !asset && !dia {
            return Ok(());
        }
        let policy = mainnet::params::address_policy();
        let ctx = policy.context();
        let mut load = Some(load);
        let mut block = None;
        let mut pending = Vec::new();
        let budget = self
            .disk
            .as_ref()
            .map_or(usize::MAX, |d| d.cfg.max_pending_bytes);
        let mut staged = [0usize; 2];
        let mut oversized = [false; 2];
        let mut counts = [0usize; 2];
        for (i, t) in record.transactions.iter().enumerate() {
            for (j, e) in t.events.iter().enumerate() {
                let key = e.kind.selector();
                let extension = (dia
                    && (m::DIAMOND_MINT.contains(&key) || m::INSCRIPTION.contains(&key)))
                    || (asset && m::ASSET_CREATE.contains(&key));
                let mut kind = Mint;
                let mut from = None;
                let mut to = None;
                let mut amount = 0;
                let target = if extension {
                    None
                } else {
                    if !r::TRANSFER.contains(&key)
                        && !r::TEX.contains(&key)
                        && !r::BURN.contains(&key)
                    {
                        continue;
                    }
                    let (k, f, d, value) = match EventData::decode(e, ctx)? {
                        EventData::Transfer { transfer: a } => {
                            (Transfer, Some(a.from), Some(a.to), a.asset)
                        }
                        EventData::TexDirected {
                            from, to, asset, ..
                        } => (Directed, Some(from), Some(to), asset),
                        EventData::TexDelivery { from, to, asset } => {
                            (Delivery, Some(from), Some(to), asset)
                        }
                        EventData::TexEscrow {
                            value: TexValue::Asset(a @ TransferAsset::Asset(_)),
                            owner,
                            pay,
                            ..
                        } => {
                            if pay {
                                (EscrowIn, Some(owner), None, a)
                            } else {
                                (EscrowOut, None, Some(owner), a)
                            }
                        }
                        EventData::TexEscrow { .. } => continue,
                        EventData::Burn { owner, asset, .. } => (Burn, Some(owner), None, asset),
                        _ => {
                            dia_ok = false;
                            asset_ok = false;
                            continue;
                        }
                    };
                    if k.transfer() && f == d {
                        continue;
                    }
                    kind = k;
                    from = f;
                    to = d;
                    Some(match value {
                        TransferAsset::Diamond(names) if dia => {
                            Target::Diamonds(names.into_vec().into_boxed_slice())
                        }
                        TransferAsset::Asset(v) if asset => {
                            amount = v.amount.uint();
                            Target::Asset(v.serial.uint())
                        }
                        _ => continue,
                    })
                };
                if let Some(fetch) = load.take() {
                    let b = fetch()?;
                    if b.hash() != record.block_hash
                        || b.block().header.height != h
                        || b.block().txs.len() != record.transactions.len()
                    {
                        return Err(errf!("object receipt mismatch at {h}"));
                    }
                    block = Some(b);
                }
                let b = block.as_ref().unwrap().block();
                let tx = &b.txs[i];
                let target = if let Some(v) = target {
                    v
                } else {
                    let action = RECEIPT_PROFILE.source_action(tx.tx().actions(), e);
                    match (M::decode_event(e.kind, &e.data, ctx)?, action) {
                        (Some(M::DiamondMinted(_)), Some(Action::HacdMint(a))) => {
                            from = Some(tx.tx().main());
                            to = Some(a.d.address);
                            Target::Diamonds(Box::new([a.d.diamond]))
                        }
                        (Some(M::AssetCreated), Some(Action::AssetCreate(a))) => {
                            kind = Issue;
                            to = Some(a.metadata.issuer);
                            amount = a.metadata.supply.uint();
                            Target::Asset(a.metadata.serial.uint())
                        }
                        (Some(M::InscriptionPush), Some(Action::HacdInscPush(a))) => {
                            kind = Push;
                            Target::Diamonds(a.diamonds.as_list().clone().into_boxed_slice())
                        }
                        (Some(M::InscriptionClean(_)), Some(Action::HacdInscClean(a))) => {
                            kind = Clean;
                            Target::Diamonds(a.diamonds.as_list().clone().into_boxed_slice())
                        }
                        (Some(M::InscriptionEdit(x)), _) => {
                            kind = Edit;
                            amount = x.index.uint() as u64;
                            Target::Diamonds(Box::new([x.diamond]))
                        }
                        (Some(M::InscriptionMove(_)), Some(Action::HacdInscMove(a))) => {
                            kind = Move;
                            amount = a.index.uint() as u64;
                            Target::Diamonds(Box::new([a.from_diamond, a.to_diamond]))
                        }
                        (Some(M::InscriptionDrop(_)), Some(Action::HacdInscDrop(a))) => {
                            kind = Drop;
                            amount = a.index.uint() as u64;
                            Target::Diamonds(Box::new([a.diamond]))
                        }
                        _ => {
                            if m::ASSET_CREATE.contains(&key) {
                                asset_ok = false;
                            } else {
                                dia_ok = false;
                            }
                            continue;
                        }
                    }
                };
                // Holder candidates survive independent history pruning. Rows
                // outside the retention window must never evict another scope.
                if let Target::Asset(s) = target {
                    if self.max_pairs > 0 {
                        for a in [from, to].into_iter().flatten() {
                            self.touch(s, a);
                        }
                    }
                    if !asset_rows {
                        continue;
                    }
                }
                // Keep at most one bounded block staging area per scope.
                // A block too large even by itself must never leave a suffix
                // masquerading as complete history.
                let (scope, cost) = match &target {
                    Target::Diamonds(names) => (0, History::<DiamondName>::charge(names.len())),
                    Target::Asset(_) => (1, History::<u64>::charge(1)),
                };
                let limits = if scope == 0 {
                    self.diamonds.limits
                } else {
                    self.assets.limits
                };
                counts[scope] += 1;
                if staged[scope] + cost > budget.min(limits.max_bytes)
                    || counts[scope] > limits.max_events
                    || oversized[scope]
                {
                    oversized[scope] = true;
                    continue;
                }
                staged[scope] += cost;
                pending.push((
                    Row {
                        height: h,
                        timestamp: b.header.timestamp.value(),
                        tx: i as u32,
                        event: j as u32,
                        id: *tx.id().as_array(),
                        kind,
                        from,
                        to,
                        amount,
                    },
                    target,
                ));
            }
        }
        let [diamonds, assets] = std::array::from_fn(|i| if oversized[i] { 0 } else { staged[i] });
        if diamonds + assets > budget {
            // If two individually admissible projections still exceed the
            // shared budget, keep the smaller one and mark the other cut.
            oversized[usize::from(assets > diamonds)] = true;
        }
        let incoming: usize = staged
            .into_iter()
            .zip(oversized)
            .filter_map(|(n, skip)| (!skip).then_some(n))
            .sum();
        while self.diamonds.bytes + self.assets.bytes + incoming > budget {
            self.seal(self.diamonds.bytes >= self.assets.bytes)
                .map_err(|e| errf!("seal object tail: {e}"))?;
        }
        if oversized[0] {
            self.diamonds.prune(h);
        }
        if oversized[1] {
            self.assets.prune(h);
        }
        self.diamonds.advance(h, dia_ok);
        self.assets.advance(h, asset_ok);
        for (row, target) in pending {
            match target {
                Target::Diamonds(names) => self.diamonds.push(row, names),
                Target::Asset(s) => self.assets.push(row, Box::new([s])),
            }
        }
        Ok(())
    }
}
