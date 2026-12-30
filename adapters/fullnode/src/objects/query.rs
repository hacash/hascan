use super::*;
use hascan::{CoverageState, QueryCoverage, QueryReply};
use serde_json::{Value, json};
use sys::ToHex;

type Params = [(String, String)];

fn bad(reason: &str) -> QueryReply {
    QueryReply::error("bad_request", reason, None)
}
fn valid(p: &Params, allowed: &[&str]) -> bool {
    p.iter().enumerate().all(|(i, (k, v))| {
        allowed.contains(&k.as_str()) && !v.is_empty() && !p[..i].iter().any(|(a, _)| a == k)
    })
}
fn get<'a>(p: &'a Params, key: &str) -> Option<&'a str> {
    p.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}
fn position(r: &Row) -> String {
    format!("{}-{}-{}", r.height, r.tx, r.event)
}
fn pct(n: u128, total: u64) -> String {
    let scaled = n * 1_000_000 / u128::from(total);
    format!("{}.{:04}", scaled / 10000, scaled % 10000)
}

impl ObjectHistory {
    /// An administrative rewrite may occur between stable height notifications.
    /// Never serve the previous projection while waiting for the next scan.
    pub fn live_query(
        &self,
        reader: &chain::ChainReader<MainnetChain>,
        route: &str,
        p: &Params,
    ) -> QueryReply {
        let Ok((revision, floor)) = reader.stable_blocks().and_then(|b| b.receipt_revision())
        else {
            return storage_error();
        };
        if let Ok(x) = self.0.try_read() {
            if x.height > 0
                && (x.revision != revision
                    || floor.min(x.height) > x.diamonds.pruned.min(x.assets.pruned))
            {
                return QueryReply::error("busy", "receipt index requires refresh", None);
            }
        } else {
            return QueryReply::error("busy", "object index updating", None);
        }
        self.query(route, p)
    }

    pub fn query(&self, route: &str, p: &Params) -> QueryReply {
        if route == "prune" {
            if !valid(p, &["scope", "through"]) {
                return bad("invalid prune parameters");
            }
            let Ok(mut index) = self.0.try_write() else {
                return QueryReply::error("busy", "object index busy", None);
            };
            let Some(h) = get(p, "through")
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&n| n > 0 && n <= index.height)
            else {
                return bad("through must be inside the indexed prefix");
            };
            let reader = index.disk.as_ref().map(|d| d.reader.clone());
            let (scope, result) = match get(p, "scope") {
                Some("diamond") => ("diamond", index.diamonds.manual(reader.as_deref(), h)),
                Some("asset") => ("asset", index.assets.manual(reader.as_deref(), h)),
                _ => return bad("invalid prune parameters"),
            };
            let Ok((pruned, bytes)) = result else {
                return storage_error();
            };
            return QueryReply {
                ok: true,
                data: Some(
                    json!({"scope":scope,"pruned_through":pruned,"retained_bytes":bytes,"persistent":false}),
                ),
                coverage: None,
                error: None,
                next_cursor: None,
            };
        }
        let Ok(index) = self.0.try_read() else {
            return QueryReply::error("busy", "object index updating", None);
        };
        let Ok(limit @ 1..=100) = get(p, "limit").unwrap_or("25").parse::<usize>() else {
            return bad("limit must be 1..100");
        };
        let cursor = get(p, "cursor");
        match route {
            "diamond/history" if valid(p, &["name", "limit", "cursor"]) => {
                let Ok(name) = DiamondName::from_readable(get(p, "name").unwrap_or_default())
                else {
                    return bad("invalid diamond name");
                };
                index
                    .diamonds
                    .page(&index, name, "diamond_history", limit, cursor, None)
            }
            "asset/analysis" if valid(p, &["serial", "limit", "cursor"]) => {
                let Some(s) = get(p, "serial")
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&v| v > 0 && Fold64::from(v).is_ok())
                else {
                    return bad("invalid serial");
                };
                index
                    .assets
                    .page(&index, s, "asset_analysis", limit, cursor, Some(s))
            }
            _ => bad("invalid object query"),
        }
    }
}

impl Index {
    pub(super) fn distribution(&self, s: u64) -> Value {
        let Some(m) = self
            .holdings
            .get(&s)
            .filter(|_| self.verified_at == Some(self.height))
        else {
            return Value::Null;
        };
        let sum = m.balances.values().map(|&n| u128::from(n)).sum::<u128>();
        let verified = sum == m.supply as u128 && m.supply != 0 && !m.limited;
        let mut related = self
            .holdings
            .iter()
            .filter(|(serial, a)| **serial != s && a.issuer == m.issuer)
            .map(|(s, _)| s.to_string());
        let mut result = json!({"verified":verified,"height":self.height,"supply":m.supply.to_string(),
            "balance_sum":sum.to_string(),"difference":(m.supply as i128-sum as i128).to_string(),
            "related":related.by_ref().take(100).collect::<Vec<_>>(),"more_related":related.next().is_some()});
        if verified {
            let mut top = m
                .balances
                .iter()
                .map(|(&a, &v)| (std::cmp::Reverse(v), a))
                .collect::<Vec<_>>();
            if top.len() > 100 {
                top.select_nth_unstable(100);
                top.truncate(100);
            }
            top.sort_unstable();
            let ten = top.iter().take(10).map(|(n, _)| n.0 as u128).sum();
            result["holders"] = json!(m.balances.len());
            result["top10_percent"] = json!(pct(ten, m.supply));
            result["top"]=Value::Array(top.iter().map(|(v,a)|json!({"address":a.to_readable(),"amount":v.0.to_string(),"percent":pct(v.0 as u128,m.supply)})).collect());
        }
        result
    }
}

pub(super) trait ObjectKey: Key {
    fn label(self) -> String;
}
impl ObjectKey for DiamondName {
    fn label(self) -> String {
        self.to_readable()
    }
}
impl ObjectKey for u64 {
    fn label(self) -> String {
        self.to_string()
    }
}

fn storage_error() -> QueryReply {
    QueryReply::error("storage_error", "object page unavailable", None)
}
impl<K: ObjectKey> History<K> {
    fn manual(
        &mut self,
        reader: Option<&pages::Reader>,
        height: u64,
    ) -> std::io::Result<(u64, usize)> {
        if self.paged {
            self.temporary = self.temporary.max(height)
        } else {
            self.prune(height)
        }
        let cut = self.pruned.max(self.temporary);
        Ok((cut, self.stats(reader, cut)?.bytes))
    }

    fn page(
        &self,
        index: &Index,
        key: K,
        scope: &'static str,
        limit: usize,
        cursor: Option<&str>,
        serial: Option<u64>,
    ) -> QueryReply {
        if !self.limits.enabled {
            return QueryReply::error("not_projected", "history disabled", None);
        }
        if index.height == 0 {
            return QueryReply::error("not_scanned", "history not ready", None);
        }
        let reader = index.disk.as_ref().map(|d| d.reader.as_ref());
        let cut = self.pruned.max(self.temporary);
        let Ok(stats) = self.stats(reader, cut) else {
            return storage_error();
        };
        let floor = cut.max(self.gap);
        let coverage = QueryCoverage {
            scope: Some(scope),
            state: if floor == 0 {
                CoverageState::Complete
            } else {
                CoverageState::Partial
            },
            reason: if self.gap > cut {
                Some("receipt_gap")
            } else if cut > 0 {
                Some("history_pruned")
            } else {
                None
            },
            first_indexed_height: Some(1),
            indexed_through_height: Some(index.height),
            complete_from_height: (floor < index.height).then_some(floor + 1),
            oldest_retained_height: stats.oldest,
            retained_rows: Some(stats.count as u64),
        };
        let mut total = 0usize;
        let mut transfers = 0usize;
        let mut volume = 0u128;
        let mut active = BTreeSet::new();
        let mut limited = false;
        let mut page = Vec::new();
        let mut next = None;
        let mut more = false;
        let mut skip = cursor.is_some();
        let mut end = index.height;
        let mut until = index.tip_time;
        let mut owner = None;
        let mut continuous = true;
        let result=self.visit(reader,key,cut,|r,keys| {
            total+=1;
            if r.kind.transfer() {
                transfers += 1;
                volume += u128::from(r.amount);
            }
            if serial.is_some() && r.kind != Kind::Issue {
                for a in [r.from,r.to].into_iter().flatten(){
                    if self.paged && active.len()>=4096 && !active.contains(&a) {
                        limited=true;
                    }else{active.insert(a);}
                }
            }
            let mut held = None;
            let mut seconds = None;
            if serial.is_none() && (r.kind == Kind::Mint || r.kind.transfer()) {
                if owner.is_some() && owner != r.to {
                    continuous = false;
                }
                if continuous && r.height > self.gap {
                    held = Some(end - r.height);
                    seconds = until.and_then(|t| t.checked_sub(r.timestamp));
                }
                end = r.height;
                until = Some(r.timestamp);
                owner = r.from;
            }
            if skip {
                skip = cursor != Some(position(r).as_str());
                return;
            }
            if page.len() >= limit {
                more = true;
                return;
            }
            let mut row = json!({"height":r.height,"timestamp":r.timestamp,"tx_index":r.tx,"event_index":r.event,
                "tx_id":r.id.to_hex(),"type":r.kind.name(),"from":r.from.map(|a|a.to_readable()),
                "to":r.to.map(|a|a.to_readable()),"held_blocks":held,"held_seconds":seconds});
            if serial.is_some() {
                row["amount"] = json!(r.amount.to_string());
            }
            if matches!(r.kind, Kind::Edit | Kind::Drop | Kind::Move) {
                row["index"] = json!(r.amount);
            }
            if r.kind == Kind::Move {
                row["source"] = json!(keys[0].label());
                row["target"] = json!(keys[1].label());
            }
            page.push(row);
            if page.len() == limit {
                next = Some(position(r));
            }
        });
        if result.is_err() {
            return storage_error();
        }
        if skip {
            return QueryReply::error(
                "height_unavailable",
                "cursor expired or not in this history",
                Some(coverage),
            );
        }
        if !more {
            next = None;
        }
        let mut data = json!({"object":key.label(),"list":page,"total":total,"transfers":transfers,
            "block_hash":index.hash.to_hex(),"pruned_through":cut,"last_gap":self.gap,"retained_bytes":stats.bytes});
        if let Some(s) = serial {
            data["active_addresses"] = json!((!limited).then_some(active.len()));
            if limited {
                data["active_address_limit"] = json!(true);
            }
            data["volume"] = json!(volume.to_string());
            data["distribution"] = index.distribution(s);
            data["candidate_limit"] = json!(index.limited(s));
        } else {
            data["continuous"] = json!(continuous);
        }
        QueryReply {
            ok: true,
            data: Some(data),
            coverage: Some(coverage),
            error: None,
            next_cursor: next,
        }
    }
}
