use reth_evm::{Database, Evm};
use revm::{
    database::State,
    state::bal::{Bal, BlockAccessIndex},
};

pub(super) fn normalize_scope(
    originals: &mut revm::state::EvmState,
    changes: &mut revm::state::EvmState,
) {
    for (address, account) in changes {
        let original = originals.entry(*address).or_insert_with(|| account.clone());
        *account.original_info_mut() = original.original_info();
        for (key, slot) in &mut account.storage {
            let original_slot = original.storage.entry(*key).or_insert_with(|| slot.clone());
            slot.original_value = original_slot.original_value;
        }
    }
}

pub(super) enum BalAction {
    Initialize,
    Disable,
    Index(u64),
}

pub(super) fn control<'db, DB: Database + 'db, EVM: Evm<DB = &'db mut State<DB>>>(
    evm: &mut EVM,
    action: BalAction,
) {
    let state = evm.db_mut();
    match action {
        BalAction::Initialize => {
            state.bal_state.bal_builder = Some(Bal::new());
            state.reset_bal_index();
        }
        BalAction::Disable => {
            state.bal_state.bal_builder = None;
            state.reset_bal_index();
        }
        BalAction::Index(index) => state.set_bal_index(BlockAccessIndex::new(index)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, U256};
    use revm::state::{Account, AccountInfo, EvmState, EvmStorageSlot};

    #[test]
    fn amsterdam_protocol_and_system_writes_share_a_net_change_scope() {
        let address = Address::repeat_byte(1);
        let mut originals = EvmState::default();
        let mut bal = Bal::new();
        for (before, after) in [(10, 20), (20, 10)] {
            let mut account =
                Account::from(AccountInfo { balance: U256::from(before), ..Default::default() });
            account.info.balance = U256::from(after);
            account.storage.insert(
                U256::ZERO,
                EvmStorageSlot::new_changed(
                    U256::from(before),
                    U256::from(after),
                    revm::state::TransactionId::ZERO,
                ),
            );
            let mut changes = EvmState::default();
            changes.insert(address, account);
            normalize_scope(&mut originals, &mut changes);
            bal.update_account(BlockAccessIndex::new(2), address, &changes[&address]);
        }
        let bal = bal.into_alloy_bal();
        assert_eq!(bal.len(), 1);
        assert!(bal[0].balance_changes.is_empty());
        assert!(bal[0].storage_changes.is_empty());
        assert_eq!(bal[0].storage_reads, vec![U256::ZERO]);
    }
}
