//! Publish balances for indexed accounts at the captured stable state.

use crate::BalanceRanking;
use base::corestate::CoreStateRead;
use chain::StableBlocks;
use field::Address;
use hascan::{Checkpoint, Store};
use mainnet::MainnetChain;

pub(super) fn publish(
    store: &mut Store,
    blocks: &StableBlocks<'_, MainnetChain>,
    stopping: &dyn Fn() -> bool,
) -> sys::Rerr {
    let Some(anchor) = store.checkpoint().map_err(crate::storage_error)? else {
        return Ok(());
    };
    let tip = blocks.tip();
    let head = Checkpoint {
        height: tip.height,
        hash: *tip.block_hash.as_array(),
    };
    if anchor.height < head.height {
        sys::notice!(
            "[hascan] skipping rankings at stable height {} for index ending at {}",
            head.height, anchor.height
        );
        return Ok(());
    }
    if anchor != head {
        return Err(sys::errf!(
            "hascan ranking checkpoint differs from stable tip"
        ));
    }
    if stopping()
        || (store.ranking_checkpoint().map_err(crate::storage_error)? == Some(head)
            && store.has_precise_rankings().map_err(crate::storage_error)?)
    {
        return Ok(());
    }
    if store.first_height().map_err(crate::storage_error)? != Some(1) {
        return Err(sys::errf!(
            "full rankings require an account index starting at height 1"
        ));
    }

    let entries = blocks.with_state(|state| {
        let state = CoreStateRead::wrap(state);
        let mut top = BalanceRanking::default();
        let mut after: Option<String> = None;
        loop {
            if stopping() {
                return Ok(None);
            }
            let addresses = store
                .account_addresses_after(after.as_deref(), 200)
                .map_err(crate::storage_error)?;
            if addresses.is_empty() {
                break;
            }
            for address in &addresses {
                let addr =
                    Address::from_readable(address, mainnet::params::address_policy().context())?;
                let Some(balance) = state.balance(&addr)? else {
                    continue;
                };
                top.push_balance(
                    address,
                    &balance.hacash,
                    balance.satoshi.uint(),
                    balance.diamond.uint(),
                )?;
            }
            after = addresses.into_iter().last();
        }
        Ok(Some(top.finish()))
    })?;
    if let Some((entries, fractions)) = entries
        && !stopping()
    {
        store
            .replace_rankings_precise(&head, &anchor, &entries, &fractions)
            .map_err(crate::storage_error)?;
    }
    Ok(())
}
