//! Exercise the production journal adapter. A reverted call can hide journal changes,
//! so count reads at the database boundary.
use super::{
    ctx::{Ctx, Frame},
    storage::Store,
    ALICE,
};
use alloy_evm::EvmInternals;
use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256};
use revm::{
    context::{BlockEnv, CfgEnv, Journal, JournalTr, TxEnv},
    database_interface::ErasedError,
    state::{AccountInfo, Bytecode},
    Database,
};

#[derive(Debug, Default)]
struct ReadDb {
    accounts: usize,
    slots: usize,
    fail: bool,
}

impl Database for ReadDb {
    type Error = ErasedError;

    fn basic(&mut self, _: Address) -> Result<Option<AccountInfo>, Self::Error> {
        self.accounts += 1;
        if self.fail {
            return Err(ErasedError::new(std::io::Error::other("account failure")));
        }
        Ok(Some(AccountInfo::default()))
    }

    fn storage(&mut self, _: Address, _: U256) -> Result<U256, Self::Error> {
        self.slots += 1;
        if self.fail {
            return Err(ErasedError::new(std::io::Error::other("storage failure")));
        }
        Ok(U256::from(7))
    }

    fn code_by_hash(&mut self, _: B256) -> Result<Bytecode, Self::Error> {
        unreachable!()
    }

    fn block_hash(&mut self, _: u64) -> Result<B256, Self::Error> {
        unreachable!()
    }
}

fn read<T>(
    journal: &mut Journal<ReadDb>,
    gas: u64,
    amsterdam: bool,
    op: impl FnOnce(&mut Ctx<'_, '_>) -> Option<T>,
) -> Option<T> {
    let (block, cfg, tx): (_, CfgEnv, _) =
        (BlockEnv::default(), CfgEnv::default(), TxEnv::default());
    let expect_fatal = journal.database.fail;
    let mut state = EvmInternals::new(journal, &block, &cfg, &tx);
    let mut frame = Frame::new(&mut state, gas);
    frame.amsterdam = amsterdam;
    let result = op(&mut Ctx {
        frame: &mut frame,
        self_addr: ALICE,
        caller: ALICE,
        read_only: true,
        direct_call: true,
        value: U256::ZERO,
        admin_renounced: false,
    });
    assert_eq!(frame.is_out_of_gas(), result.is_none());
    assert_eq!(frame.fatal.is_some(), expect_fatal);
    if frame.fatal.is_none() {
        // Each case supplies either the exact cost or too little.
        assert_eq!(frame.gas.left(), 0);
    }
    result
}

fn account(ctx: &mut Ctx<'_, '_>) -> Option<B256> {
    ctx.charge_account_access(ALICE)
}

fn slot(ctx: &mut Ctx<'_, '_>) -> Option<U256> {
    Store::new(ctx, ALICE).get_word_checked(U256::ZERO)
}

#[test]
fn account_read_respects_fork_price_and_warmth() {
    for (amsterdam, cold) in [(false, 2_600), (true, 3_000)] {
        let mut journal = Journal::new(ReadDb::default());
        assert_eq!(read(&mut journal, cold - 1, amsterdam, account), None);
        assert_eq!(journal.database.accounts, 0);
        assert_eq!(read(&mut journal, cold, amsterdam, account), Some(KECCAK256_EMPTY));
        assert_eq!(read(&mut journal, 100, amsterdam, account), Some(KECCAK256_EMPTY));
        assert_eq!(journal.database.accounts, 1);
    }
}

#[test]
fn storage_read_guards_both_account_and_slot() {
    for amsterdam in [false, true] {
        let mut journal = Journal::new(ReadDb::default());
        assert_eq!(read(&mut journal, 2_099, amsterdam, slot), None);
        assert_eq!((journal.database.accounts, journal.database.slots), (0, 0));
        journal.load_account(ALICE).unwrap();
        assert_eq!(read(&mut journal, 2_099, amsterdam, slot), None);
        assert_eq!(journal.database.slots, 0);
        assert_eq!(read(&mut journal, 2_100, amsterdam, slot), Some(U256::from(7)));
        assert_eq!(read(&mut journal, 100, amsterdam, slot), Some(U256::from(7)));
        assert_eq!(journal.database.slots, 1);
    }
}

#[test]
fn access_list_reads_require_the_warm_price_even_if_uncached() {
    let mut journal = Journal::new(ReadDb::default());
    journal.warm_access_list([(ALICE, [U256::ZERO].into_iter().collect())].into_iter().collect());
    assert_eq!(read(&mut journal, 99, false, account), None);
    assert_eq!(read(&mut journal, 99, false, slot), None);
    assert_eq!((journal.database.accounts, journal.database.slots), (0, 0));
    assert_eq!(read(&mut journal, 100, false, account), Some(KECCAK256_EMPTY));
    assert_eq!(read(&mut journal, 100, false, slot), Some(U256::from(7)));
}

#[test]
fn database_errors_remain_fatal() {
    let mut journal = Journal::new(ReadDb { fail: true, ..Default::default() });
    assert_eq!(read(&mut journal, 2_600, false, account), None);
    journal.database.fail = false;
    journal.load_account(ALICE).unwrap();
    journal.database.fail = true;
    assert_eq!(read(&mut journal, 2_100, false, slot), None);
    assert_eq!(journal.database.slots, 1);
}

#[test]
fn unpaid_reads_keep_trace_observations_without_database_access() {
    use super::super::access_list::capture;
    let mut journal = Journal::new(ReadDb::default());
    for storage in [false, true] {
        let ((_, reads), accesses) = capture(|| {
            reth_revm::native_reads::capture(true, || {
                if storage {
                    assert_eq!(read(&mut journal, 99, false, slot), None);
                } else {
                    assert_eq!(read(&mut journal, 99, false, account), None);
                }
            })
        });
        assert_eq!((journal.database.accounts, journal.database.slots), (0, 0));
        assert_eq!(reads.accounts[&ALICE].contains(&U256::ZERO), storage);
        let list = accesses.merge(Default::default(), |_| false);
        assert_eq!(list.0.len(), 1);
        assert_eq!(list.0[0].address, ALICE);
        assert_eq!(list.0[0].storage_keys.contains(&B256::ZERO), storage);
    }
}
