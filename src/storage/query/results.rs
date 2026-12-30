use super::*;

pub(super) fn transfers(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let page = params.page(15, 200)?;
    let coin_kind = params
        .get("coin_type")?
        .map(|kind| match kind.to_ascii_uppercase().as_str() {
            "1" | "HAC" => Ok(1),
            "2" | "SAT" | "BTC" => Ok(2),
            "3" | "HACD" => Ok(3),
            "4" | "ASSET" => Ok(4),
            _ => Err(bad(
                "coin_type must be HAC, SAT, HACD, ASSET, or 1 through 4",
            )),
        })
        .transpose()?;
    let filter = match (params.get("from")?, params.get("to")?, params.get("both")?) {
        (Some(value), _, _) if !value.is_empty() => Filter::From(address(value)?),
        (_, Some(value), _) if !value.is_empty() => Filter::To(address(value)?),
        (_, _, Some(value)) if !value.is_empty() => Filter::Both(address(value)?),
        _ => Filter::None,
    };
    let coverage = ctx.require(HistoryTable::CoinTransfer, true)?;
    let (events, cursor) = page.finish(history_rows(
        ctx.conn,
        HistoryTable::CoinTransfer,
        page,
        filter,
        Some(coin_kind.unwrap_or(0)),
    )?);
    let mut addrs = Addresses::default();
    let list = events
        .into_iter()
        .map(|row| {
            let (kind, amount) =
                facts::coin_transfer(&row.payload).ok_or(StorageError::MalformedFact {
                    dataset: HistoryTable::CoinTransfer,
                    key: "coin_amt",
                })?;
            let mut list = vec![
                json!(row.height),
                addrs.id(&row.payload["from"]),
                addrs.id(&row.payload["to"]),
                json!(kind),
                json!(amount),
            ];
            if kind == 4 {
                list.push(
                    row.payload
                        .get("serial")
                        .or_else(|| row.payload.get("asset_serial"))
                        .cloned()
                        .unwrap_or_default(),
                );
            }
            Ok(Value::Array(list))
        })
        .collect::<Result<Vec<_>, StorageError>>()?;
    Ok(QueryReply::success(
        json!({"scope": TRANSFER_SCOPE, "list": list, "addrs": addrs.wire()}),
        coverage,
        cursor,
    ))
}

pub(super) fn operations(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let page = params.page(15, 200)?;
    let filter = match params.get("both")?.filter(|raw| !raw.is_empty()) {
        Some(raw) => Filter::Both(address(raw)?),
        None => Filter::None,
    };
    let coverage = ctx.require(HistoryTable::DefiOperate, true)?;
    let (events, cursor) = page.finish(history_rows(
        ctx.conn,
        HistoryTable::DefiOperate,
        page,
        filter,
        None,
    )?);
    let mut addrs = Addresses::default();
    let list: Vec<_> = events
        .into_iter()
        .map(|row| {
            let value = row.payload;
            let target = value["tarid"].as_str().unwrap_or_default();
            let target = target
                .strip_prefix("0x")
                .unwrap_or(target)
                .to_ascii_uppercase();
            json!([
                row.height,
                value["kind"],
                addrs.id(&value["addr1"]),
                addrs.id(&value["addr2"]),
                target,
                value["data"]
            ])
        })
        .collect();
    Ok(QueryReply::success(
        json!({"list": list, "addrs": addrs.wire()}),
        coverage,
        cursor,
    ))
}

pub(super) fn accounts(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let raw = params.get("address")?.unwrap_or_default();
    let addresses = raw
        .split(',')
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(address)
        .collect::<QueryResult<Vec<_>>>()?;
    if !(1..=200).contains(&addresses.len()) {
        return Err(bad("address count must be between 1 and 200"));
    }
    let coverage = ctx.require(HistoryTable::Account, false)?;
    let mut lookup = ctx.conn.prepare_cached(
        "SELECT timestamp,minted_diamond,block_reward,used_fee FROM query_account WHERE address=?1",
    )?;
    let mut list = Vec::new();
    for (index, address) in addresses.into_iter().enumerate() {
        let row = lookup.query_row([address], |row| {
            Ok(json!({"id": index + 1, "address": address, "timestamp": row.get::<_, u64>(0)?,
                "minted_diamond": row.get::<_, u64>(1)?, "block_reward": row.get::<_, u64>(2)?, "used_fee": row.get::<_, String>(3)?}))
        }).optional()?;
        if let Some(row) = row {
            list.push(row);
        }
    }
    Ok(QueryReply::success(json!({"list": list}), coverage, None))
}

pub(super) fn activity(ctx: &Snapshot<'_>) -> QueryResult<QueryReply> {
    let coverage = ctx.require_any(&[
        HistoryTable::Block,
        HistoryTable::Account,
        HistoryTable::CoinTransfer,
    ])?;
    let mut query = ctx.conn.prepare_cached("SELECT section,accounts,transactions,hac_count,hac_volume,sat_count,sat_volume,hacd_count,hacd_volume FROM query_activity ORDER BY section DESC LIMIT 25")?;
    let field = |row: &rusqlite::Row<'_>, column, dataset| -> rusqlite::Result<Option<u64>> {
        ctx.support(dataset).then(|| row.get(column)).transpose()
    };
    let rows = query
        .query_map((), |row| {
            let transfers = HistoryTable::CoinTransfer;
            let section = row.get::<_, u64>(0)?;
            Ok((
                section,
                json!([
                    section,
                    field(row, 1, HistoryTable::Account)?,
                    field(row, 2, HistoryTable::Block)?,
                    field(row, 3, transfers)?,
                    field(row, 4, transfers)?.map(|n| n as f64 / 100_000_000.0),
                    field(row, 5, transfers)?,
                    field(row, 6, transfers)?.map(|n| n as f64 / 100_000_000.0),
                    field(row, 7, transfers)?,
                    field(row, 8, transfers)?
                ]),
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let section = |height: u64| height.saturating_sub(1) / facts::SECTION_BLOCKS + 1;
    let last = section(coverage.indexed_through_height.unwrap_or_default());
    let first =
        section(coverage.first_indexed_height.unwrap_or_default()).max(last.saturating_sub(24));
    let transfer_zero = ctx.support(HistoryTable::CoinTransfer).then_some(0);
    let list = (first..=last)
        .rev()
        .map(|section| {
            rows.get(&section).cloned().unwrap_or_else(|| {
                json!([
                    section,
                    ctx.support(HistoryTable::Account).then_some(0),
                    ctx.support(HistoryTable::Block).then_some(0),
                    transfer_zero,
                    transfer_zero,
                    transfer_zero,
                    transfer_zero,
                    transfer_zero,
                    transfer_zero,
                ])
            })
        })
        .collect::<Vec<_>>();
    Ok(QueryReply::success(
        json!({"num": list.len(), "list": list}),
        coverage,
        None,
    ))
}

pub(super) fn ranking(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let coin = match params
        .get("coin")?
        .unwrap_or("HAC")
        .to_ascii_uppercase()
        .as_str()
    {
        "HAC" => RankCoin::Hac,
        "BTC" => RankCoin::Btc,
        "HACD" => RankCoin::Hacd,
        _ => return Err(bad("coin must be HAC, BTC, or HACD")),
    };
    let mut coverage = ctx.range();
    let metadata = ctx
        .conn
        .prepare_cached(
            "SELECT height,hash,anchor_height,anchor_hash FROM query_ranking_head WHERE id=1",
        )?
        .query_row((), |row| {
            Ok((
                row.get::<_, u64>(0)?,
                row.get::<_, BlockHash>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, BlockHash>(3)?,
            ))
        })
        .optional()?;
    let Some((height, hash, anchor_height, anchor_hash)) = metadata else {
        coverage.state = CoverageState::Unavailable;
        coverage.reason = Some("ranking_unavailable");
        coverage.complete_from_height = None;
        return Err(Failure::Unavailable(
            Box::new(coverage),
            "ranking_unavailable",
            "a verified balance snapshot has not been published",
        ));
    };
    if ctx
        .checkpoint
        .map(|(_, checkpoint)| (checkpoint.height, checkpoint.hash))
        != Some((anchor_height, anchor_hash))
    {
        coverage.state = CoverageState::Partial;
        coverage.reason = Some("ranking_snapshot_stale");
    }
    // Older V1 snapshots have no fractional component. Digits have no
    // trailing zeroes, so binary text ordering is decimal fraction ordering.
    let precise = coin == RankCoin::Hac && ctx.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='query_hac_fraction')",
        (),
        |row| row.get::<_, bool>(0),
    )?;
    let mut query = ctx.conn.prepare_cached(if precise {
        "SELECT q.address,q.amount,COALESCE(f.digits,'') AS tail
         FROM query_ranking q LEFT JOIN query_hac_fraction f ON f.address=q.address
         WHERE q.coin=?1 ORDER BY q.amount DESC,tail DESC,q.address LIMIT 100"
    } else {
        "SELECT address,amount,'' FROM query_ranking WHERE coin=?1 ORDER BY amount DESC,address LIMIT 100"
    })?;
    let rows = query
        .query_map([coin.id()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut list = Vec::with_capacity(rows.len());
    let mut atomic = Vec::with_capacity(rows.len());
    let mut zhu_fraction = Vec::with_capacity(rows.len());
    for (address, amount, fraction) in rows {
        atomic.push(amount.to_string());
        zhu_fraction.push(fraction);
        list.push(if coin == RankCoin::Hacd {
            json!([address, amount])
        } else {
            json!([address, amount as f64 / 100_000_000.0])
        });
    }
    Ok(QueryReply::success(
        json!({"num": list.len(), "list": list, "atomic": atomic, "zhu_fraction": zhu_fraction, "ranking_scope": "indexed_accounts", "ranking_height": height, "ranking_hash": hex_hash(hash),
        "ranking_anchor_height": anchor_height, "ranking_anchor_hash": hex_hash(anchor_hash)}),
        coverage,
        None,
    ))
}

pub(super) fn catalog(
    ctx: &Snapshot<'_>,
    params: &Params<'_>,
    table: HistoryTable,
) -> QueryResult<QueryReply> {
    let page = params.page(15, 200)?;
    let coverage = ctx.require(table, false)?;
    let (events, cursor) = page.finish(directory_rows(ctx.conn, table, page)?);
    Ok(QueryReply::success(
        catalog_list(ctx, table, events, false)?,
        coverage,
        cursor,
    ))
}

pub(super) fn asset(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let serial = params
        .number("serial")?
        .ok_or_else(|| bad("serial must be an unsigned integer"))?;
    let coverage = ctx.require(HistoryTable::AssetCreate, false)?;
    let row = directory_detail(ctx.conn, HistoryTable::AssetCreate, &serial.to_string())?;
    Ok(QueryReply::success(
        catalog_list(ctx, HistoryTable::AssetCreate, row, true)?,
        coverage,
        None,
    ))
}

pub(super) fn issuers(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let serials = params
        .values("serial")
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| bad("serial must be an unsigned integer"))
        })
        .collect::<QueryResult<Vec<_>>>()?;
    if !(1..=50).contains(&serials.len()) {
        return Err(bad("serial count must be between 1 and 50"));
    }
    let coverage = ctx.require(HistoryTable::AssetCreate, false)?;
    let mut issuers = BTreeMap::new();
    for serial in serials {
        if issuers.contains_key(&serial) {
            continue;
        }
        if let Some(row) =
            directory_detail(ctx.conn, HistoryTable::AssetCreate, &serial.to_string())?
            && let Some(issuer) = row.payload["issuer"].as_str()
        {
            issuers.insert(serial, issuer.to_owned());
        }
    }
    Ok(QueryReply::success(
        json!({"issuers": issuers}),
        coverage,
        None,
    ))
}

pub(super) fn contract(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let address = address(params.get("address")?.unwrap_or_default())?;
    let coverage = ctx.require(HistoryTable::ContractDeploy, false)?;
    let row = directory_detail(ctx.conn, HistoryTable::ContractDeploy, address)?;
    Ok(QueryReply::success(
        catalog_list(ctx, HistoryTable::ContractDeploy, row, true)?,
        coverage,
        None,
    ))
}

pub(super) fn contract_detail(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let address = address(params.get("address")?.unwrap_or_default())?;
    let mut coverage =
        ctx.require_any(&[HistoryTable::ContractDeploy, HistoryTable::ContractUpdate])?;
    let deploy = if ctx.support(HistoryTable::ContractDeploy) {
        let row = directory_detail(ctx.conn, HistoryTable::ContractDeploy, address)?;
        catalog_list(ctx, HistoryTable::ContractDeploy, row, true)?
    } else {
        json!({"list": [], "addrs": {}, "degraded": true})
    };
    let update_range = ctx.coverage(HistoryTable::ContractUpdate, true)?;
    let (mut updates, next) = if update_range.state != CoverageState::Unavailable {
        update_list(ctx, address, params.page(20, 200)?)?
    } else {
        (json!({"list": [], "addrs": {}, "degraded": true}), None)
    };
    updates["coverage"] = json!(update_range);
    updates["limit"] = json!(params.limit(20, 200)?);
    updates["next_cursor"] = json!(next);
    if update_range.state == CoverageState::Partial {
        coverage.state = CoverageState::Partial;
        coverage.reason = update_range.reason;
        coverage.complete_from_height = update_range.complete_from_height;
    }
    Ok(QueryReply::success(
        json!({"contract": deploy["list"][0], "addrs": deploy["addrs"], "degraded": deploy["degraded"].as_bool().unwrap_or(false), "updates": updates}),
        coverage,
        next,
    ))
}

fn catalog_list(
    ctx: &Snapshot<'_>,
    table: HistoryTable,
    records: impl IntoIterator<Item = StoredEvent>,
    detail: bool,
) -> QueryResult<Value> {
    let mut addrs = Addresses::default();
    let mut list = Vec::new();
    for row in records {
        let mut value = row.payload;
        value["height"] = json!(row.height);
        if table == HistoryTable::AssetCreate {
            value["issuer_aid"] = addrs.id(&value["issuer"]);
        } else {
            value["deployer_aid"] = addrs.id(&value["deployer"]);
            if detail {
                value["deploy_tx_id"] = json!(facts::transaction_id(&value["deploy_tx_id"]));
                let calls = if ctx.support(HistoryTable::ContractCall) {
                    let address = value["address"].as_str().unwrap_or_default();
                    Some(ctx.conn.prepare_cached("SELECT calls,last_height FROM query_contract_calls WHERE address=?1")?
                        .query_row([address], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?))).optional()?.unwrap_or_default())
                } else {
                    None
                };
                value["calls"] = json!(calls.map(|(calls, _)| calls));
                value["last_call_height"] = json!(calls.map(|(_, last)| last));
            }
        }
        list.push(value);
    }
    Ok(json!({"list": list, "addrs": addrs.wire()}))
}

pub(super) fn updates(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let address = address(params.get("address")?.unwrap_or_default())?;
    let page = params.page(15, 200)?;
    let coverage = ctx.require(HistoryTable::ContractUpdate, true)?;
    let (data, cursor) = update_list(ctx, address, page)?;
    Ok(QueryReply::success(data, coverage, cursor))
}

fn update_list(
    ctx: &Snapshot<'_>,
    address: &str,
    page: Page,
) -> QueryResult<(Value, Option<String>)> {
    let (events, cursor) = page.finish(history_rows(
        ctx.conn,
        HistoryTable::ContractUpdate,
        page,
        Filter::From(address),
        None,
    )?);
    let mut addrs = Addresses::default();
    let list = events
        .into_iter()
        .map(|row| {
            let mut value = row.payload;
            value["height"] = json!(row.height);
            value["updater_aid"] = addrs.id(&value["updater"]);
            value["tx_id"] = json!(facts::transaction_id(&value["tx_id"]));
            value
        })
        .collect::<Vec<_>>();
    Ok((json!({"list": list, "addrs": addrs.wire()}), cursor))
}

pub(super) fn calls(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let limit = params.limit(10, 50)?;
    let coverage = ctx.require(HistoryTable::ContractCall, false)?;
    let mut query = ctx.conn.prepare_cached("SELECT address,calls,first_height,last_height FROM query_contract_calls ORDER BY calls DESC,last_height DESC,address LIMIT ?1")?;
    let list = query
        .query_map([limit], |row| {
            Ok(
                json!({"address": row.get::<_, String>(0)?, "calls": row.get::<_, u64>(1)?,
        "first_height": row.get::<_, u64>(2)?, "last_height": row.get::<_, u64>(3)?}),
            )
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(QueryReply::success(
        json!({"list": list, "address_role": "transaction_main_address"}),
        coverage,
        None,
    ))
}

pub(super) fn scripts(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let page = params.page(20, 100)?;
    let coverage = ctx.require_any(&[HistoryTable::Account, HistoryTable::P2shProof])?;
    let (events, cursor) = page.finish(directory_rows(ctx.conn, HistoryTable::P2shProof, page)?);
    let rows = events
        .into_iter()
        .map(|row| row.payload)
        .collect::<Vec<_>>();
    let total = counter(ctx, "p2sh")?;
    Ok(QueryReply::success(
        json!({"list": rows, "addrs": {}, "total": total}),
        coverage,
        cursor,
    ))
}

pub(super) fn stats(ctx: &Snapshot<'_>) -> QueryResult<QueryReply> {
    use HistoryTable::*;
    let coverage = ctx.require_any(&[
        AssetCreate,
        CoinTransfer,
        ContractDeploy,
        ContractUpdate,
        ContractCall,
        Block,
        Account,
        P2shProof,
    ])?;
    let mut query = ctx
        .conn
        .prepare_cached("SELECT key,value FROM index_aggregate WHERE scope=?1")?;
    let counts: BTreeMap<String, u64> = query
        .query_map([facts::COUNTERS], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let value = |key: &str, depends| {
        ctx.support(depends)
            .then(|| counts.get(key).copied().unwrap_or_default())
    };
    let recent = ctx
        .support(ContractCall)
        .then(|| {
            ctx.conn.query_row(
                "SELECT COALESCE(SUM(calls),0) FROM query_recent_calls",
                (),
                |row| row.get::<_, u64>(0),
            )
        })
        .transpose()?;
    let script = (ctx.support(Account) || ctx.support(P2shProof))
        .then(|| counts.get("p2sh").copied().unwrap_or_default());
    let data = json!({"backfill": coverage.state == CoverageState::Partial,
        "assets": {"create_total": value("asset_create", AssetCreate), "transfer_total": value("asset_transfer", CoinTransfer)},
        "contracts": {"deploy_total": value("contract_deploy", ContractDeploy), "update_total": value("contract_update", ContractUpdate),
            "maincall_total": value("maincall", ContractCall), "maincall_recent": recent},
        "channels": {"open_total": value("channel_open", Block), "close_total": value("channel_close", Block)},
        "inscriptions": {"push_total": value("insc_push", Block), "clean_total": value("insc_clean", Block), "edit_total": value("insc_edit", Block),
            "move_total": value("insc_move", Block), "drop_total": value("insc_drop", Block)},
        "messages": {"message_total": value("message", Block), "blob_total": value("blob", Block)},
        "script": {"p2sh_total": script}, "heights": {"scanned": coverage.indexed_through_height, "last_maincall": value("last_maincall", ContractCall)}});
    Ok(QueryReply::success(data, coverage, None))
}

fn counter(ctx: &Snapshot<'_>, name: &str) -> rusqlite::Result<u64> {
    Ok(ctx
        .conn
        .prepare_cached("SELECT value FROM index_aggregate WHERE scope=?1 AND key=?2")?
        .query_row(params![facts::COUNTERS, name], |row| row.get(0))
        .optional()?
        .unwrap_or_default())
}

pub(super) fn block_summary(ctx: &Snapshot<'_>, params: &Params<'_>) -> QueryResult<QueryReply> {
    let height = params
        .number("height")?
        .filter(|height| (1..=i64::MAX as u64).contains(height))
        .ok_or_else(|| bad("height must be a positive integer"))?;
    let mut coverage = ctx.require(HistoryTable::Block, true)?;
    if Some(height) > coverage.indexed_through_height
        || Some(height) < coverage.first_indexed_height
    {
        coverage.state = CoverageState::Unavailable;
        coverage.reason = Some("height_unavailable");
        return Err(Failure::Unavailable(
            Box::new(coverage),
            "height_unavailable",
            "requested height is outside scanned blocks",
        ));
    }
    let page = Page {
        limit: 1,
        offset: 0,
        before: Some(EventCursor {
            height: height + 1,
            ordinal: 0,
        }),
    };
    let data = history_rows(ctx.conn, HistoryTable::Block, page, Filter::None, None)?
        .0
        .into_iter()
        .next()
        .filter(|event| event.height == height)
        .and_then(|event| {
            let mut summary = event
                .payload
                .get("summary")
                .filter(|s| s.is_object())?
                .clone();
            summary["block_hash"] = event.payload["hash"].clone();
            Some(summary)
        });
    let Some(mut data) = data else {
        coverage.state = CoverageState::Unavailable;
        coverage.reason = if coverage
            .complete_from_height
            .is_none_or(|first| height < first)
        {
            Some("history_pruned")
        } else {
            Some("missing_data")
        };
        return Err(Failure::Unavailable(
            Box::new(coverage),
            "height_unavailable",
            "summary was pruned or was not projected at this height",
        ));
    };
    data["height"] = json!(height);
    if coverage
        .complete_from_height
        .is_some_and(|first| height >= first)
    {
        coverage.state = CoverageState::Complete;
        coverage.reason = None;
    }
    Ok(QueryReply::success(data, coverage, None))
}

pub(super) fn raw_history(
    ctx: &Snapshot<'_>,
    params: &Params<'_>,
    dataset: &str,
) -> QueryResult<QueryReply> {
    let Ok(table) = dataset.parse::<HistoryTable>() else {
        return Ok(QueryReply::error(
            "not_found",
            "unknown history dataset",
            None,
        ));
    };
    if !table.is_history() {
        return Ok(QueryReply::error(
            "not_found",
            "dataset has no retained history",
            None,
        ));
    }
    let page = params.page(15, 200)?;
    let coverage = ctx.require(table, true)?;
    let (rows, cursor) = page.finish(history_rows(ctx.conn, table, page, Filter::None, None)?);
    let list = rows
        .into_iter()
        .map(|row| json!({"height": row.height, "ordinal": row.ordinal, "payload": row.payload}))
        .collect::<Vec<_>>();
    Ok(QueryReply::success(json!({"list": list}), coverage, cursor))
}
