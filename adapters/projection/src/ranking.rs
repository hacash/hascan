use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use hascan::{RankBalance, RankCoin};

/// Bounded top 100 for each coin. Equal balances prefer the smaller address,
/// matching the public query order. Inputs are zhu, satoshi and diamond count.
#[derive(Default)]
pub struct BalanceRanking([BTreeSet<(u64, String, Reverse<String>)>; 3]);

impl BalanceRanking {
    pub fn push_balance(
        &mut self,
        address: &str,
        hac: &field::Amount,
        sat: u64,
        hacd: u64,
    ) -> sys::Rerr {
        let decimal = hac.to_unit_string("zhu");
        let fraction = decimal
            .split_once('.')
            .map(|(_, digits)| digits)
            .unwrap_or("");
        self.insert(address, [hac.to_zhu_u64()?, sat, hacd], fraction);
        Ok(())
    }

    fn insert(&mut self, address: &str, amounts: [u64; 3], fraction: &str) {
        for (i, (pool, atomic)) in self.0.iter_mut().zip(amounts).enumerate() {
            let tail = if i == 0 { fraction } else { "" };
            if atomic > 0 || !tail.is_empty() {
                pool.insert((atomic, tail.to_owned(), Reverse(address.to_owned())));
                if pool.len() > 100 {
                    pool.pop_first();
                }
            }
        }
    }

    pub fn finish(self) -> (Vec<RankBalance>, BTreeMap<String, String>) {
        let mut entries = Vec::new();
        let mut fractions = BTreeMap::new();
        for (coin, ranks) in [RankCoin::Hac, RankCoin::Btc, RankCoin::Hacd]
            .into_iter()
            .zip(self.0)
        {
            for (atomic, tail, Reverse(address)) in ranks {
                if !tail.is_empty() {
                    fractions.insert(address.clone(), tail);
                }
                entries.push(RankBalance {
                    address,
                    coin,
                    atomic,
                });
            }
        }
        (entries, fractions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hac_fraction_precedes_address_at_the_cutoff() {
        let mut ranks = BalanceRanking::default();
        for n in 0..100 {
            ranks.insert(&format!("a{n:03}"), [1, 0, 0], "03");
        }
        ranks.insert("zz", [1, 0, 0], "031");
        let (entries, tails) = ranks.finish();
        assert_eq!(entries.len(), 100);
        assert_eq!(tails.len(), 100);
        assert_eq!(tails["zz"], "031");
        assert!(!tails.contains_key("a099"));
    }

    #[test]
    fn top100_is_bounded_per_coin_and_ties_follow_address_order() {
        let mut ranks = BalanceRanking::default();
        for n in (0..105).rev() {
            ranks.insert(&format!("a{n:03}"), [1, n, 0], "");
        }
        ranks.insert("b", [0, 0, 3], "");
        let (entries, _) = ranks.finish();
        assert_eq!(entries.len(), 201);
        assert!(
            entries
                .iter()
                .any(|r| r.coin == RankCoin::Hac && r.address == "a000")
        );
        assert!(
            !entries
                .iter()
                .any(|r| r.coin == RankCoin::Hac && r.address == "a100")
        );
        assert!(
            entries
                .iter()
                .any(|r| r.coin == RankCoin::Btc && r.atomic == 104)
        );
        assert!(
            entries
                .iter()
                .any(|r| r.coin == RankCoin::Hacd && r.atomic == 3)
        );
        assert!(entries.iter().all(|r| r.atomic > 0));
    }
}
