//! Project mainnet wire blocks into Hascan batches. Consensus is checked upstream.
#![forbid(unsafe_code)]
use vmwire::VmPolicyExt as _;
mod ranking;
pub use ranking::BalanceRanking;

use std::collections::{BTreeMap, BTreeSet};

use base::action::{ActionConf, ActionDescribe, ActionWire, TransferAsset, intent_against};
use base::types::TxProtocol;
use field::{Address, Amount, Encode, Json};
use hascan::{AggregateDelta, BlockBatch, HistoryEvent, HistoryTable, SourceError};
use mainnet::{BlockRef, MainnetAction};
use serde_json::{Value, json};
use sys::{ToHex, left_readable_string};
use vmwire::contract::{ContractDeploy, ContractMainCall, ContractUpdate};
use vmwire::rt::{CodeConf, ContractAddress, calc_scriptmh_from_lockbox};

/// Project a nonempty page from Next `/block/data` starting at `height`.
/// A page may end before the inclusive stable bound `end`, but each frame
/// must be complete, in sequence and within that bound.
pub fn project_range(
    mut raw: &[u8],
    mut height: u64,
    end: u64,
) -> Result<std::collections::VecDeque<BlockBatch>, SourceError> {
    let mut blocks = std::collections::VecDeque::new();
    let mut projector = Projector::default();
    if raw.is_empty() {
        return Err(SourceError::MissingStable(height));
    }
    while !raw.is_empty() {
        let (block, consumed) = BlockRef::decode(
            raw,
            mainnet::block_hash,
            mainnet::params::address_policy().context(),
        )
        .map_err(|e| SourceError::Decode(e.msg))?;
        if height > end || consumed == 0 || block.block().header.height != height {
            return Err(SourceError::AnchorMismatch(height));
        }
        blocks.push_back(projector.block_events(&block)?);
        raw = &raw[consumed..];
        height = next_height(height)?;
    }
    Ok(blocks)
}

fn next_height(height: u64) -> Result<u64, SourceError> {
    height
        .checked_add(1)
        .ok_or(SourceError::AnchorMismatch(height))
}

pub const PROJECTION: hascan::Projection = hascan::Projection {
    name: "mainnet-explorer-v1",
    tables: &[
        HistoryTable::CoinTransfer,
        HistoryTable::DefiOperate,
        HistoryTable::AssetCreate,
        HistoryTable::ContractDeploy,
        HistoryTable::ContractUpdate,
        HistoryTable::Transaction,
        HistoryTable::Block,
        HistoryTable::P2shProof,
        HistoryTable::Account,
        HistoryTable::ContractCall,
    ],
};

#[derive(Default)]
struct AccountDelta {
    reward: u64,
    minted: u64,
    fee: Amount,
}

#[derive(Default)]
struct Summary {
    hac: Amount,
    fee: Amount,
    sat: u64,
    hacd: u64,
    asset_transfers: u64,
    serials: BTreeSet<u64>,
    kinds: BTreeMap<u16, u64>,
    other: u64,
}

impl Summary {
    fn json(&self, height: u64, txs: usize) -> Value {
        let count = |kind: u16| self.kinds.get(&kind).copied().unwrap_or(0);
        json!({
            "height": height, "txs": txs, "hac": self.hac.to_unit_string("mei"),
            "sat": self.sat.to_string(), "hacd": self.hacd,
            "asset_transfer": self.asset_transfers, "asset_serials": self.serials.len(),
            "asset_create": count(16),
            "insc": {"push": count(32), "clean": count(33), "edit": count(34), "move": count(35), "drop": count(36)},
            "contract": {
                "deploy": count(ContractDeploy::KIND), "update": count(ContractUpdate::KIND),
                "maincall": count(ContractMainCall::KIND),
            },
            "channel": {"open": count(2), "close": count(3)},
            "msg": count(0x0401) + count(0x0402), "message": count(0x0401), "blob": count(0x0402), "other": self.other,
            "fee": self.fee.to_unit_string("mei"),
        })
    }
}

struct ProjectionBlock {
    height: u64,
    timestamp: u64,
    accounts: BTreeMap<Address, AccountDelta>,
    summary: Summary,
    events: Vec<HistoryEvent>,
    proofs: Vec<HistoryEvent>,
    aggregates: Vec<AggregateDelta>,
}

pub fn block_events(sealed: &BlockRef) -> Result<BlockBatch, SourceError> {
    Projector::default().block_events(sealed)
}

/// Scoped to one stable scan or wire page. Retains no blocks or transaction data.
#[derive(Default)]
pub struct Projector {
    names: BTreeMap<Address, String>,
}

impl Projector {
    fn render(&mut self, address: &Address) -> String {
        if let Some(s) = self.names.get(address) {
            return s.clone();
        }
        let s = address.to_readable();
        if self.names.len() == 128 {
            self.names.clear();
        }
        self.names.insert(*address, s.clone());
        s
    }

    pub fn block_events(&mut self, sealed: &BlockRef) -> Result<BlockBatch, SourceError> {
        let block = sealed.block();
        let header = &block.header;
        let mut projection = ProjectionBlock {
            height: header.height,
            timestamp: header.timestamp.value(),
            accounts: BTreeMap::new(),
            summary: Summary::default(),
            events: Vec::new(),
            proofs: Vec::new(),
            aggregates: Vec::new(),
        };
        let tx_count = block.txs.len().saturating_sub(1);
        let mut miner = None;
        let mut reward = None;
        let mut message = String::new();
        let mut tx_ids = Vec::with_capacity(tx_count);
        for (tx_index, tx_ref) in block.txs.iter().enumerate() {
            let tx = tx_ref.tx();
            let id = tx_ref.id().to_hex();
            let main = tx.main();
            let addresses = tx.addrs();
            if tx_index == 0 {
                if let Some(author) = tx.author() {
                    let account = projection.accounts.entry(author).or_default();
                    if let Some(value) = tx.block_reward() {
                        account.reward = value.to_mei_u64().map_err(decode_error)?;
                        reward = Some(value.to_fin_string());
                    }
                    miner = Some(self.render(&author));
                }
                if let Some(value) = tx.block_message() {
                    message = left_readable_string(value.as_ref());
                }
            } else {
                let account = projection.accounts.entry(main).or_default();
                add_amount(&mut account.fee, tx.fee())?;
                add_amount(&mut projection.summary.fee, tx.fee())?;
            }
            let mut actions = Vec::with_capacity(tx.actions().len());
            let mut needs_wire = false;
            for (action_index, action) in tx.actions().iter().enumerate() {
                projection.action(
                    action,
                    &main,
                    &addresses,
                    &id,
                    (tx_index, action_index),
                    self,
                )?;
                match describe_action(action) {
                    Ok(value) => actions.push(value),
                    Err(error) => {
                        needs_wire = true;
                        sys::notice!(
                            "retained wire for {} at block {} transaction {tx_index} action {action_index}: {error}",
                            action.name(),
                            header.height
                        );
                        let mut wire = Vec::with_capacity(action.size());
                        action.encode_to(&mut wire);
                        actions.push(json!({"kind":action.kind(), "name":action.name(), "wire":wire.as_slice().to_hex()}));
                    }
                }
            }
            // Move the nested values into their final rows. json! would serialize
            // already built action values and allocate another copy of every key.
            let hash = if tx_ref.hash() == tx_ref.id() {
                id.clone()
            } else {
                tx_ref.hash().to_hex()
            };
            if tx_index != 0 {
                tx_ids.push(Value::String(id.clone()));
            }
            let mut tx_data = row([
                ("height", header.height.into()),
                ("id", id.into()),
                ("hash", hash.into()),
                ("tx_index", tx_index.into()),
                ("timestamp", tx.timestamp().value().into()),
                ("type", tx.ty().into()),
                ("main_address", self.render(&main).into()),
                (
                    "addresses",
                    Value::Array(addresses.iter().map(|a| self.render(a).into()).collect()),
                ),
                ("fee", tx.fee().to_fin_string().into()),
                ("fee_paid", tx.fee_pay().to_fin_string().into()),
                ("coinbase", (tx_index == 0).into()),
                ("size", tx_ref.bytes().len().into()),
                ("actions", Value::Array(actions)),
            ]);
            if needs_wire {
                tx_data["wire"] = json!(tx_ref.bytes().as_ref().to_hex());
            }
            projection.event(HistoryTable::Transaction, tx_data);
        }
        for (address, account) in std::mem::take(&mut projection.accounts) {
            projection.event(
                HistoryTable::Account,
                json!({
                    "address": self.render(&address), "timestamp": projection.timestamp,
                    "minted_diamond": account.minted, "block_reward": account.reward,
                    "used_fee": account.fee.to_unit_string("mei"),
                    "script": mainnet::params::address_policy().is_scriptmh(&address),
                }),
            );
        }
        projection.events.append(&mut projection.proofs);
        let summary = if tx_count == 0 && projection.summary.kinds.is_empty() {
            static EMPTY: std::sync::LazyLock<Value> =
                std::sync::LazyLock::new(|| Summary::default().json(0, 0));
            let mut value = EMPTY.clone();
            value["height"] = header.height.into();
            value
        } else {
            projection.summary.json(header.height, tx_count)
        };
        projection.event(
            HistoryTable::Block,
            row([
                ("height", header.height.into()),
                ("hash", sealed.hash().to_hex().into()),
                ("prevhash", header.prev_hash.to_hex().into()),
                ("mrklroot", header.mrkl_root.to_hex().into()),
                ("timestamp", projection.timestamp.into()),
                ("time", projection.timestamp.into()),
                ("version", header.version.into()),
                ("nonce", header.nonce.into()),
                ("difficulty", header.difficulty.into()),
                ("message", message.clone().into()),
                ("msg", message.into()),
                ("miner", miner.into()),
                ("reward", reward.into()),
                ("transaction", tx_count.into()),
                ("txs", tx_count.into()),
                ("tx_ids", Value::Array(tx_ids)),
                ("summary", summary),
            ]),
        );
        projection.aggregate("chain", "blocks", 1);
        if tx_count != 0 {
            projection.aggregate("chain", "transactions", tx_count as i64);
        }
        Ok(BlockBatch {
            height: header.height,
            hash: *sealed.hash().as_array(),
            parent_hash: *header.prev_hash.as_array(),
            events: projection.events,
            aggregates: projection.aggregates,
        })
    }
}

fn row<const N: usize>(fields: [(&str, Value); N]) -> Value {
    let mut data = serde_json::Map::with_capacity(N);
    for (key, value) in fields {
        data.insert(key.to_owned(), value);
    }
    Value::Object(data)
}

fn describe_action(action: &MainnetAction) -> serde_json::Result<Value> {
    let mut output = Json::new();
    action.to_json(&mut output);
    serde_json::from_str(&output.into_string())
}

impl ProjectionBlock {
    fn action(
        &mut self,
        action: &MainnetAction,
        main: &Address,
        addresses: &[Address],
        tx_id: &str,
        (tx_index, action_index): (usize, usize),
        projector: &mut Projector,
    ) -> Result<(), SourceError> {
        let kind = action.kind();
        *self.summary.kinds.entry(kind).or_default() += 1;
        if let Some(intent) = action.declared_intent() {
            let counted = match &intent.asset {
                TransferAsset::Hac(value) => {
                    add_amount(&mut self.summary.hac, value)?;
                    let zhu = value.to_zhu_u128().map_err(decode_error)?;
                    // Match the legacy transfer feed's thresholds. The full amount
                    // remains in the transaction action and block summary.
                    if !(10_000..=100_000_000_000_000).contains(&zhu) {
                        return Ok(());
                    }
                    (
                        1,
                        "HAC",
                        zhu as u64,
                        json!(value.to_fin_string()),
                        None,
                        None,
                    )
                }
                TransferAsset::Sat(value) => {
                    let sat = value.uint();
                    self.summary.sat = self.summary.sat.saturating_add(sat);
                    (2, "SAT", sat, json!(sat), None, None)
                }
                TransferAsset::Diamond(value) => {
                    let count = value.as_list().len() as u64;
                    self.summary.hacd = self.summary.hacd.saturating_add(count);
                    (3, "HACD", count, json!(count), Some(value.readable()), None)
                }
                TransferAsset::Asset(value) => {
                    let serial = value.serial.uint();
                    let amount = value.amount.uint();
                    self.summary.asset_transfers += 1;
                    self.summary.serials.insert(serial);
                    self.aggregate("scan_stats", "asset_transfer_total", 1);
                    (
                        4,
                        "ASSET",
                        amount,
                        json!(amount.to_string()),
                        None,
                        Some(serial),
                    )
                }
            };
            let (from, to) = intent_against(&intent, main, addresses).map_err(decode_error)?;
            if counted.0 != 4 {
                self.accounts.entry(from).or_default();
                self.accounts.entry(to).or_default();
            }
            self.event(
                HistoryTable::CoinTransfer,
                json!({
                    "height": self.height, "timestamp": self.timestamp, "kind": kind,
                    "tx_index": tx_index, "tx_id": tx_id, "action_index": action_index,
                    "from": projector.render(&from), "to": projector.render(&to), "coin_type": counted.0,
                    "asset": counted.1, "coin_amt": counted.2, "amount": counted.3,
                    "diamonds": counted.4, "serial": counted.5,
                }),
            );
            return Ok(());
        }

        match action {
            MainnetAction::HacdMint(mint) => {
                self.accounts.entry(mint.d.address).or_default().minted += 1;
                self.summary.hacd += 1;
            }
            MainnetAction::ChannelOpen(channel) => {
                let left = channel.left_bill.address;
                let right = channel.right_bill.address;
                self.accounts.entry(left).or_default();
                self.accounts.entry(right).or_default();
                let amounts = format!(
                    "{},{}",
                    channel.left_bill.amount.to_fin_string(),
                    channel.right_bill.amount.to_fin_string()
                );
                self.event(HistoryTable::DefiOperate, json!({
                    "kind": 1, "height": self.height, "addr1": projector.render(&left), "addr2": projector.render(&right),
                    "tarid": channel.channel_id.as_ref().to_hex(), "data": amounts, "tx_id": tx_id,
                }));
                self.aggregate("scan_stats", "channel_open_total", 1);
            }
            MainnetAction::ChannelClose(channel) => {
                self.event(
                    HistoryTable::DefiOperate,
                    json!({
                        "kind": 2, "height": self.height, "addr1": projector.render(main), "addr2": "",
                        "tarid": channel.channel_id.as_ref().to_hex(), "data": "", "tx_id": tx_id,
                    }),
                );
                self.aggregate("scan_stats", "channel_close_total", 1);
            }
            MainnetAction::AssetCreate(asset) => {
                let metadata = &asset.metadata;
                self.accounts.entry(metadata.issuer).or_default();
                self.event(HistoryTable::AssetCreate, json!({
                    "serial":metadata.serial.uint(), "height": self.height, "issuer":metadata.issuer.to_readable(),
                    "ticket":String::from_utf8_lossy(metadata.ticket.as_ref()), "name":String::from_utf8_lossy(metadata.name.as_ref()),
                    "decimal":metadata.decimal.uint(), "supply":metadata.supply.uint().to_string(),
                    "protocol_cost":asset.protocol_cost.to_fin_string(), "tx_id":tx_id,
                }));
            }
            MainnetAction::ContractDeploy(contract) => {
                let address = ContractAddress::calculate(
                    main,
                    &contract.nonce,
                    &mainnet::params::address_policy(),
                )
                .map_err(decode_error)?
                .to_addr();
                self.event(HistoryTable::ContractDeploy, json!({
                    "address":address.to_readable(), "height": self.height, "deployer":projector.render(main),
                    "nonce":contract.nonce.uint(), "code_size":contract.contract.size(),
                    "protocol_cost":contract.protocol_cost.to_fin_string(), "deploy_tx_id": format!("0x{tx_id}"),
                }));
            }
            MainnetAction::ContractUpdate(contract) => {
                self.event(HistoryTable::ContractUpdate, json!({
                    "address":contract.address.to_readable(), "height": self.height, "updater":projector.render(main),
                    "edit_size":contract.edit.size(), "protocol_cost":contract.protocol_cost.to_fin_string(), "tx_id":format!("0x{tx_id}"),
                }));
            }
            MainnetAction::ContractMainCall(_) => {
                self.event(
                    HistoryTable::ContractCall,
                    json!({"address": projector.render(main)}),
                );
                self.aggregate("scan_stats", "maincall_total", 1);
            }
            MainnetAction::P2SHScriptProve(proof) => {
                let configuration = CodeConf::parse(proof.codeconf.uint())
                    .map_err(|error| decode_error(format!("{error:?}")))?;
                let script = calc_scriptmh_from_lockbox(
                    &proof.adrlibs,
                    configuration,
                    proof.lockbox.as_ref(),
                    &proof.merkels,
                    &mainnet::params::address_policy(),
                )
                .map_err(decode_error)?;
                self.proofs.push(HistoryEvent { table: HistoryTable::P2shProof, payload: json!({
                    "address":script.address.to_readable(), "height":self.height, "timestamp":self.timestamp,
                    "first_ts":self.timestamp, "tx_id":format!("0x{tx_id}"),
                }) });
                self.summary.other += 1;
            }
            _ => match kind {
                32 => self.aggregate("scan_stats", "insc_push_total", 1),
                33 => self.aggregate("scan_stats", "insc_clean_total", 1),
                34 => self.aggregate("scan_stats", "insc_edit_total", 1),
                35 => self.aggregate("scan_stats", "insc_move_total", 1),
                36 => self.aggregate("scan_stats", "insc_drop_total", 1),
                0x0401 => self.aggregate("scan_stats", "message_total", 1),
                0x0402 => self.aggregate("scan_stats", "blob_total", 1),
                _ => self.summary.other += 1,
            },
        }
        Ok(())
    }

    fn event(&mut self, table: HistoryTable, payload: Value) {
        self.events.push(HistoryEvent { table, payload });
    }

    fn aggregate(&mut self, scope: &str, key: &str, amount: i64) {
        self.aggregates.push(AggregateDelta {
            scope: scope.to_owned(),
            key: key.to_owned(),
            amount,
        });
    }
}

fn add_amount(total: &mut Amount, amount: &Amount) -> Result<(), SourceError> {
    *total = total.add_mode_u128(amount).map_err(decode_error)?;
    Ok(())
}

fn decode_error(error: impl std::fmt::Display) -> SourceError {
    SourceError::Decode(error.to_string())
}

#[cfg(test)]
mod range_tests {
    use super::*;
    use engine::EngineConfig;

    #[test]
    fn bounded_names_and_coinbase_summary_are_independent_of_scan_order() {
        let mut projector = Projector::default();
        let genesis = mainnet::Mainnet.genesis().unwrap();
        let first = projector.block_events(&genesis).unwrap();
        for i in 0..=255 {
            let mut raw = [0; 21];
            raw[20] = i;
            let address = Address::from(raw);
            assert_eq!(projector.render(&address), address.to_readable());
            assert!(projector.names.len() <= 128);
        }
        assert_eq!(projector.block_events(&genesis).unwrap(), first);
        let block = first
            .events
            .iter()
            .find(|e| e.table == HistoryTable::Block)
            .unwrap();
        assert_eq!(
            block.payload["summary"],
            Summary::default().json(first.height, 0)
        );
    }

    #[test]
    fn transfer_history_includes_only_top_level_declarations_in_either_branch_order() {
        use base::types::{BlockBuilder, TX_TYPE_3, TxBuilder};
        let policy = mainnet::params::address_policy();
        let genesis = mainnet::Mainnet.genesis().unwrap();
        let transfer = |recipient: &str| {
            MainnetAction::from_json(
                &format!(r#"{{"kind":1,"to":"{recipient}","hacash":"1:248"}}"#),
                policy.context(),
            )
            .unwrap()
        };
        let recipient = |n| {
            let mut address = [0; 21];
            address[20] = n;
            Address::from(address).to_readable()
        };
        let direct = recipient(1);
        let b = recipient(2);
        let c = recipient(3);
        for (first, second) in [(&b, &c), (&c, &b)] {
            let mut tx =
                TxBuilder::standard_by(TX_TYPE_3, Address::default(), Amount::zhu(1), 1).unwrap();
            tx.push_action(transfer(&direct)).unwrap();
            tx.push_action(MainnetAction::AstSelect(
                mainnet::AstSelect::new(1, 1, vec![transfer(first), transfer(second)]).unwrap(),
            ))
            .unwrap();
            let mut block = BlockBuilder::new(genesis.block().header);
            block.set_height(1);
            block
                .push_transaction(genesis.block().txs[0].clone())
                .unwrap();
            block
                .push_transaction(tx.finalize(policy.context()).unwrap())
                .unwrap();
            block.update_mrklroot();
            let bytes = block
                .finalize(mainnet::block_hash, policy.context())
                .unwrap()
                .bytes();
            let batch = project_range(&bytes, 1, 1).unwrap().pop_front().unwrap();
            let rows = batch
                .events
                .iter()
                .filter(|e| e.table == HistoryTable::CoinTransfer)
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].payload["to"], direct);
            assert_eq!(rows[0].payload["action_index"], 0);
        }
    }

    #[test]
    fn projection_links_by_id_and_preserves_the_fee_version() {
        use base::types::{BlockBuilder, TX_TYPE_2, TxBuilder};

        let genesis = mainnet::Mainnet.genesis().unwrap();
        let project = |fee| {
            let tx: mainnet::TxRef =
                TxBuilder::standard_by(TX_TYPE_2, Address::default(), Amount::zhu(fee), 1)
                    .unwrap()
                    .finalize(mainnet::params::address_policy().context())
                    .unwrap();
            let mut block = BlockBuilder::new(genesis.block().header);
            block.set_height(1);
            block
                .push_transaction(genesis.block().txs[0].clone())
                .unwrap();
            block.push_transaction(tx.clone()).unwrap();
            block.update_mrklroot();
            let batch = block_events(
                &block
                    .finalize(
                        mainnet::block_hash,
                        mainnet::params::address_policy().context(),
                    )
                    .unwrap(),
            )
            .unwrap();
            let payload = |table| {
                &batch
                    .events
                    .iter()
                    .rev()
                    .find(|e| e.table == table)
                    .unwrap()
                    .payload
            };
            let row = payload(HistoryTable::Transaction);
            assert_eq!(row["id"], tx.id().to_hex());
            assert_eq!(row["hash"], tx.hash().to_hex());
            assert_eq!(payload(HistoryTable::Block)["tx_ids"], json!([row["id"]]));
            (row["id"].clone(), row["hash"].clone())
        };
        let (id, hash) = project(1);
        let (raised_id, raised_hash) = project(2);
        assert_eq!(id, raised_id);
        assert_ne!(hash, raised_hash);
    }

    #[test]
    fn project_range_decodes_the_chain_bound_extension_actions() {
        use base::types::{BlockBuilder, TX_TYPE_3, TxBuilder};
        use field::{BytesW2, Uint4};
        use vmwire::contract::P2SHScriptProve;

        let main = Address::default();
        let nonce = Uint4::from(7);
        let address = ContractAddress::calculate(&main, &nonce, &mainnet::params::address_policy())
            .unwrap()
            .to_addr();
        let code = BytesW2::from(vec![0xef]).unwrap();
        let proof = P2SHScriptProve {
            argvkey: Default::default(),
            adrlibs: Default::default(),
            codeconf: Default::default(),
            lockbox: code.clone(),
            merkels: Default::default(),
            marks: Default::default(),
        };
        let expected_script = calc_scriptmh_from_lockbox(
            &proof.adrlibs,
            CodeConf::parse(0).unwrap(),
            proof.lockbox.as_ref(),
            &proof.merkels,
            &mainnet::params::address_policy(),
        )
        .unwrap()
        .address;
        let actions = [
            MainnetAction::ContractDeploy(ContractDeploy {
                protocol_cost: Amount::zhu(101),
                nonce,
                construct_argv: Default::default(),
                marks: Default::default(),
                contract: Default::default(),
            }),
            MainnetAction::ContractUpdate(ContractUpdate {
                protocol_cost: Amount::zhu(17),
                address,
                marks: Default::default(),
                edit: Default::default(),
            }),
            MainnetAction::P2SHScriptProve(proof),
            MainnetAction::ContractMainCall(ContractMainCall {
                marks: Default::default(),
                codeconf: Default::default(),
                codes: code,
            }),
        ];

        let genesis = mainnet::Mainnet.genesis().unwrap();
        let mut block = BlockBuilder::new(genesis.block().header);
        block.set_height(1);
        block
            .push_transaction(genesis.block().txs[0].clone())
            .unwrap();
        for action in actions {
            let mut tx = TxBuilder::standard_by(TX_TYPE_3, main, Amount::zhu(1), 1).unwrap();
            tx.push_action(action).unwrap();
            block
                .push_transaction(
                    tx.finalize(mainnet::params::address_policy().context())
                        .unwrap(),
                )
                .unwrap();
        }
        block.update_mrklroot();
        let bytes = block
            .finalize(
                mainnet::block_hash,
                mainnet::params::address_policy().context(),
            )
            .unwrap()
            .bytes();
        let batch = project_range(&bytes, 1, 1).unwrap().pop_front().unwrap();
        for (table, owner) in [
            (HistoryTable::ContractDeploy, address),
            (HistoryTable::ContractUpdate, address),
            (HistoryTable::ContractCall, main),
            (HistoryTable::P2shProof, expected_script),
        ] {
            let rows: Vec<_> = batch.events.iter().filter(|e| e.table == table).collect();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].payload["address"], owner.to_readable());
        }
    }

    #[test]
    fn short_page_is_valid_but_empty_or_partial_frames_are_not() {
        let genesis = mainnet::Mainnet.genesis().unwrap().bytes();
        let page = project_range(&genesis, 0, 5).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].height, 0);
        assert_eq!(page[0].hash, mainnet::params::GENESIS_HASH);
        assert!(matches!(
            project_range(&[], 3, 5),
            Err(SourceError::MissingStable(3))
        ));
        let mut truncated = genesis.to_vec();
        truncated.pop();
        assert!(matches!(
            project_range(&truncated, 0, 5),
            Err(SourceError::Decode(_))
        ));
    }

    #[test]
    fn page_cannot_skip_repeat_or_exceed_requested_heights() {
        let genesis = mainnet::Mainnet.genesis().unwrap().bytes();
        assert!(matches!(
            project_range(&genesis, 1, 5),
            Err(SourceError::AnchorMismatch(1))
        ));
        let repeated = [genesis.as_ref(), genesis.as_ref()].concat();
        for end in [0, 5] {
            assert!(matches!(
                project_range(&repeated, 0, end),
                Err(SourceError::AnchorMismatch(1))
            ));
        }
        // The wire height is only five bytes, so test cursor overflow directly.
        assert!(matches!(
            next_height(u64::MAX),
            Err(SourceError::AnchorMismatch(u64::MAX))
        ));
    }
}
