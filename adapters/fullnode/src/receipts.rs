//! Read the same stable prefix as the declaration scan, including coinbase.
//! Reuse the node's versioned event codecs, action resolution and HVM types.
use chain::ChainReader;
use hascan::storage::receipts::{ReceiptError, ReceiptSource};
use std::sync::Arc;
mod cache;
pub use cache::ReceiptCacheConfig;
use engine::receipts::BlockReceipts;
use field::Amount;
use fullnode_api::RECEIPT_PROFILE as PROFILE;
use hascan::{
    Checkpoint,
    storage::receipts::{ReceiptBlock, ReceiptTransaction},
};
use mainnet::{BlockRef, MainnetChain};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use sys::{Ret, ToHex, errf};

#[derive(Default)]
struct Stats {
    used: u64,
    charged: u64,
    counts: BTreeMap<String, u64>,
    sums: BTreeMap<&'static str, Amount>,
    missing_push: bool,
    // Numeric amounts for SAT, HACD and user-issued assets, keyed by serial.
    moved_units: BTreeMap<String, u128>,
}

impl Stats {
    fn add(&mut self, key: &'static str, v: &Value) -> sys::Rerr {
        let value = Amount::from(v.as_str().ok_or_else(|| errf!("invalid {key} amount"))?)?;
        let total = self.sums.entry(key).or_default();
        *total = total.add_exact(&value)?;
        Ok(())
    }

    fn movement(&mut self, asset: &Value) -> sys::Rerr {
        let (key, units) = match asset["type"].as_str() {
            Some("hac") => return self.add("hac_moved", &asset["amount"]),
            Some("hacd") => {
                let names = asset["diamonds"]
                    .as_str()
                    .ok_or_else(|| errf!("missing diamond names"))?;
                ("hacd", (names.len() / 6) as u128)
            }
            Some(ty @ ("sat" | "asset")) => {
                let key = if ty == "sat" {
                    ty
                } else {
                    asset["serial"]
                        .as_str()
                        .ok_or_else(|| errf!("missing asset serial"))?
                };
                let units = asset["amount"]
                    .as_str()
                    .and_then(|n| n.parse::<u64>().ok())
                    .ok_or_else(|| errf!("invalid transfer amount"))?;
                (key, units as u128)
            }
            _ => return Err(errf!("unknown asset type")),
        };
        *self.moved_units.entry(key.to_owned()).or_default() += units;
        Ok(())
    }

    fn event(&mut self, e: &Value) -> sys::Rerr {
        let ty = e["type"]
            .as_str()
            .ok_or_else(|| errf!("missing event type"))?;
        *self.counts.entry(ty.into()).or_default() += 1;
        match ty {
            "transfer" | "tex_directed" | "tex_delivery" if e["from"] != e["to"] => {
                *self.counts.entry("movements".into()).or_default() += 1;
                self.movement(&e["asset"])?;
            }
            "inscription_push" => {
                // A single push action can inscribe several named diamonds.
                if let Some(names) = e["action"]["diamonds"].as_str() {
                    let bytes = names.bytes().filter(|b| *b != b',').count();
                    if bytes > 0 && bytes.is_multiple_of(6) {
                        *self.counts.entry("pushed".into()).or_default() += (bytes / 6) as u64;
                    } else {
                        self.missing_push = true;
                    }
                } else {
                    self.missing_push = true;
                }
            }
            "inscription_clean" => {
                *self.counts.entry("removed".into()).or_default() += e["removed"]
                    .as_u64()
                    .ok_or_else(|| errf!("invalid removed count"))?;
            }
            "fee" => self.add("fee_paid", &e["paid"])?,
            "fee_credit" => self.add("fee_credit", &e["amount"])?,
            "gas_fee" => self.add("gas_burned", &e["burned"])?,
            "burn" if e["asset"]["type"] == "hac" => {
                self.add("hac_burned", &e["asset"]["amount"])?
            }
            _ => {}
        }
        Ok(())
    }

    fn summary(&self, gas: bool) -> Value {
        let mut v = json!({"counts":self.counts});
        if gas {
            v["gas_used"] = json!(self.used);
            v["gas_charged"] = json!(self.charged);
        }
        if self.missing_push {
            v["counts"]["pushed"] = Value::Null;
        }
        for (key, units) in &self.moved_units {
            v["moved_units"][key] = json!(units.to_string());
        }
        for (name, value) in &self.sums {
            v[*name] = json!(value.to_unit_string("mei"));
        }
        v
    }
}

fn project(block: &BlockRef, record: &BlockReceipts) -> Ret<ReceiptBlock> {
    let height = block.block().header.height;
    let txs = &block.block().txs;
    if txs.is_empty() || record.block_hash != block.hash() || record.transactions.len() != txs.len()
    {
        return Err(errf!(
            "receipt identity or transaction count mismatch at {height}"
        ));
    }
    let policy = mainnet::params::address_policy();
    let ctx = policy.context();
    let features = PROFILE.names(&record.features);
    let gas = features.contains(&"gas");
    let mut total = Stats::default();
    let mut transactions = Vec::with_capacity(txs.len());
    for (tx, r) in txs.iter().zip(&record.transactions) {
        let mut execution = PROFILE.tx_events(r, tx, &record.features, "mei", ctx)?;
        let mut stats = Stats::default();
        if gas {
            if r.gas_charged < 0 || r.gas_used < r.gas_charged {
                return Err(errf!("invalid gas in block {height}"));
            }
            stats.used = r.gas_used as u64;
            stats.charged = r.gas_charged as u64;
            total.used = total
                .used
                .checked_add(stats.used)
                .ok_or_else(|| errf!("gas total overflow"))?;
            total.charged = total
                .charged
                .checked_add(stats.charged)
                .ok_or_else(|| errf!("charged total overflow"))?;
        }
        for e in execution["events"]
            .as_array()
            .ok_or_else(|| errf!("missing transaction events"))?
        {
            stats.event(e)?;
            total.event(e)?;
        }
        let summary = stats.summary(gas);
        execution["counts"] = summary["counts"].clone();
        transactions.push(ReceiptTransaction::new(
            tx.id().to_hex(),
            &summary,
            &execution,
        ));
    }
    let events = PROFILE.block_events(record, "mei", ctx)?;
    for e in events
        .as_array()
        .ok_or_else(|| errf!("missing block events"))?
    {
        total.event(e)?;
    }
    let mut data = total.summary(gas);
    data["features"] = json!(features);
    data["block_events"] = events;
    data["tx_count"] = json!(txs.len() - 1);
    Ok(ReceiptBlock::new(
        Checkpoint {
            height,
            hash: *record.block_hash.as_array(),
        },
        &data,
        transactions,
    ))
}

pub struct LiveReceipts {
    reader: ChainReader<MainnetChain>,
    cache: cache::Cache,
}

impl LiveReceipts {
    pub fn new(reader: ChainReader<MainnetChain>, config: ReceiptCacheConfig) -> Self {
        Self {
            reader,
            cache: cache::Cache::new(config),
        }
    }
}

fn read_error(error: sys::Error) -> ReceiptError {
    sys::notice!("[hascan] receipt read: {error}");
    ReceiptError::Read
}

impl ReceiptSource for LiveReceipts {
    fn load(
        &self,
        height: u64,
        expected_hash: Option<&str>,
    ) -> Result<Arc<ReceiptBlock>, ReceiptError> {
        let blocks = self.reader.stable_blocks().map_err(read_error)?;
        let tip = blocks.tip().height;
        if height > tip {
            return Err(ReceiptError::NotStable(tip));
        }
        // Always read the current record. StableBlocks checks its hash against
        // the pinned chain. Pruned records never reach the projection cache.
        let record = blocks
            .receipts(height)
            .map_err(read_error)?
            .ok_or_else(|| {
                if self.reader.receipt_config().is_some() {
                    ReceiptError::Missing
                } else {
                    ReceiptError::Disabled
                }
            })?;
        if expected_hash.is_some_and(|s| !s.eq_ignore_ascii_case(&record.block_hash.to_hex())) {
            return Err(ReceiptError::Mismatch);
        }
        self.cache.get(height, record.encode(), || {
            let block = blocks
                .block(height)
                .map_err(read_error)?
                .ok_or(ReceiptError::Read)?;
            project(&block, &record).map(Arc::new).map_err(read_error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::{
        action::TransferAsset,
        types::{BlockBuilder, TX_TYPE_3, TxBuilder},
    };
    use engine::{EngineConfig, receipts::*};
    use field::{Address, DiamondNameListMax200};
    use mainnet::{
        MainnetAction,
        receipt::{CHANNEL, ChannelClosed, INSCRIPTION, InscriptionClean, MainnetEvent},
    };

    #[test]
    fn project_wire_events_preserves_settlement_and_distinct_totals() {
        let policy = mainnet::params::address_policy();
        let genesis = mainnet::Mainnet.genesis().unwrap();
        let a = Address::default();
        let mut b = [0; 21];
        b[20] = 1;
        let b = Address::from(b);
        let mut tx = TxBuilder::standard_by(TX_TYPE_3, a, Amount::zhu(1), 1).unwrap();
        tx.push_action(MainnetAction::from_json(r#"{"kind":32,"diamonds":"WTYUIAHXVMEK","protocol_cost":"0:0","engraved_type":1,"engraved_content":"aa"}"#,policy.context()).unwrap()).unwrap();
        let mut builder = BlockBuilder::new(genesis.block().header);
        builder.set_height(1);
        builder
            .push_transaction(genesis.block().txs[0].clone())
            .unwrap();
        builder
            .push_transaction(tx.finalize(policy.context()).unwrap())
            .unwrap();
        builder.update_mrklroot();
        let block = builder
            .finalize(mainnet::block_hash, policy.context())
            .unwrap();
        let ev = |e: EventData| Event::new(ActionPath::default(), e);
        let ext = |e: MainnetEvent| Event::new(ActionPath::from_slice(&[0]), e.into_event());
        let diamonds =
            TransferAsset::Diamond(DiamondNameListMax200::from_readable("WTYUIA").unwrap());
        let events = vec![
            ev(EventData::TexEscrow {
                kind: 22,
                repeat: 1,
                cell: 0,
                owner: a,
                pay: true,
                value: TexValue::Asset(diamonds.clone()),
            }),
            ev(EventData::TexDelivery {
                from: a,
                to: a,
                asset: diamonds.clone(),
            }),
            ev(EventData::TexDelivery {
                from: a,
                to: b,
                asset: diamonds,
            }),
            ev(EventData::TexDirected {
                kind: 23,
                repeat: 2,
                cell: 1,
                from: b,
                to: a,
                asset: TransferAsset::Hac(Amount::zhu(7)),
            }),
            ext(MainnetEvent::ChannelClosed(ChannelClosed {
                reuse_version: 1.into(),
                left: a,
                right: b,
                left_locked: Amount::mei(2),
                right_locked: Amount::mei(1),
                left_paid: Amount::mei(1),
                right_paid: Amount::mei(2),
                left_sat: 2.into(),
                right_sat: 9.into(),
                interest_238: 12.into(),
            })),
            ext(MainnetEvent::InscriptionPush),
            ext(MainnetEvent::InscriptionClean(InscriptionClean {
                removed: 7.into(),
            })),
            ev(EventData::GasFee {
                payer: a,
                escrow: Amount::zhu(5),
                refund: Amount::zhu(3),
                burned: Amount::zhu(2),
            }),
            ev(EventData::Burn {
                owner: a,
                asset: TransferAsset::Hac(Amount::zhu(2)),
                kind: BURN_GAS_FEE_KIND,
            }),
            ev(EventData::Extension {
                kind: EventKind::new(42, 1, 2),
                data: vec![3],
            }),
        ];
        let record = BlockReceipts {
            block_hash: block.hash(),
            features: Features::from_groups([
                GAS, GAS_FEE, BURN, FEE, CHANNEL, TEX, INSCRIPTION,
                &[EventKind::new(42, 1, 2).selector()],
            ]),
            transactions: vec![
                TxReceipt {
                    gas_used: 0,
                    gas_charged: 0,
                    events: vec![].into(),
                },
                TxReceipt {
                    gas_used: 113,
                    gas_charged: 101,
                    events: events.into(),
                },
            ],
            block_events: vec![ev(EventData::FeeCredit {
                receiver: b,
                amount: Amount::zhu(1),
            })],
        };
        let mut record = BlockReceipts::decode(&record.encode()).unwrap();
        let result = project(&block, &record).unwrap();
        let data: Value = serde_json::from_slice(&result.data).unwrap();
        assert_eq!(data["counts"]["movements"], 2);
        assert_eq!(data["hac_moved"], "0.00000007");
        assert_eq!(data["moved_units"]["hacd"], "1");
        assert_eq!(data["counts"]["pushed"], 2);
        assert_eq!(data["counts"]["removed"], 7);
        assert_eq!(data["counts"]["channel_close"], 1);
        assert_eq!(data["counts"]["raw"], 1);
        assert_eq!(data["gas_used"], 113);
        assert_eq!(data["gas_charged"], 101);
        assert_eq!(data["gas_burned"], "0.00000002");
        assert_eq!(data["hac_burned"], "0.00000002");
        assert_eq!(data["fee_credit"], "0.00000001");
        assert_eq!(data["block_events"][0]["type"], "fee_credit");
        let execution: Value = serde_json::from_slice(&result.transactions[1].execution).unwrap();
        let events = &execution["events"];
        assert_eq!(events[3]["repeat"], 2);
        assert_eq!(events[4]["interest_238"], "12");
        assert_eq!(events[4]["right_paid"], "2");
        assert_eq!(events[5]["path"], json!([0]));
        record.transactions.pop();
        assert!(project(&block, &record).is_err());
    }
}

#[cfg(test)]
mod history;
