//! Paired, same-parent benchmark. Run through testing/bsc-ef-tests/frame_bench.py.
use super::*;
use alloy_eips::eip2718::Decodable2718;
use evm2::{interpreter::GasTracker, precompiles::frame_verifiers};
use reth_bsc::node::pool::BscTxValidator;
use reth_provider::providers::BlockchainProvider;
use reth_transaction_pool::{
    blobstore::InMemoryBlobStore, CoinbaseTipOrdering, EthPooledTransaction, Pool, PoolConfig,
    TransactionOrigin, TransactionPool, TransactionValidationTaskExecutor,
};
use serde_json::{json, Value};
use std::{hint::black_box, path::PathBuf, time::Instant};

fn usage() -> libc::rusage {
    let mut out = std::mem::MaybeUninit::uninit();
    // SAFETY: getrusage initializes the complete result on success.
    unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, out.as_mut_ptr()), 0);
        out.assume_init()
    }
}

fn cpu_us() -> i64 {
    let u = usage();
    let micros = |v: libc::timeval| v.tv_sec as i64 * 1_000_000 + v.tv_usec as i64;
    micros(u.ru_utime) + micros(u.ru_stime)
}

#[derive(serde::Serialize)]
struct Timing {
    wall_ns: u64,
    cpu_us: i64,
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Timing) {
    let cpu = cpu_us();
    let start = Instant::now();
    let result = black_box(f());
    let wall_ns = start.elapsed().as_nanos() as u64;
    (result, Timing { wall_ns, cpu_us: cpu_us() - cpu })
}

fn indexed(base: Address, index: usize) -> Address {
    let mut address = base;
    address.as_mut_slice()[19] = index as u8;
    address
}

struct Batch {
    scheme: &'static str,
    senders: Vec<Address>,
    ids: Vec<B256>,
    raw: Vec<Vec<u8>>,
    claims: Vec<Vec<u8>>,
}

impl Batch {
    fn new(base: Address, count: usize, genesis: &mut Value) -> Self {
        let mut batch = Self {
            scheme: if base == EC { "ecdsa" } else { "leansphincs" },
            senders: vec![],
            ids: vec![],
            raw: vec![],
            claims: vec![],
        };
        for i in 0..count {
            let sender = indexed(base, i);
            genesis["alloc"][sender.to_string()] = genesis["alloc"][base.to_string()].clone();
            let mut tx = fixtures::transfer(base);
            tx.sender = sender;
            tx.frames[1].target = sender.into();
            tx.frames[1].limits.execution = 70_000;
            tx.frames[2].target = indexed(RECIPIENT, i).into();
            let tx = sign(tx);
            // The public native precompiles take an explicit message. Supply the
            // same digest EVM2 resolves for the zero-message claim on the wire.
            let mut claim = tx.frames[0].data.to_vec();
            let width = usize::from(claim[0]);
            claim[2 + width..2 + 2 * width].copy_from_slice(&tx.signing_hash_40()[..width]);
            batch.claims.push(claim);
            batch.ids.push(tx.tx_hash());
            batch.raw.push(tx.encoded_2718());
            batch.senders.push(sender);
        }
        batch
    }

    fn verify(&self) {
        let verify = if self.scheme == "ecdsa" {
            frame_verifiers::secp256k1
        } else {
            frame_verifiers::leansphincs
        };
        for claim in &self.claims {
            let mut gas = GasTracker::new_isolated(30_000, 0);
            black_box(verify(black_box(claim), &mut gas).expect("native proof"));
        }
    }

    fn decode(&self) -> Vec<EthPooledTransaction> {
        self.raw
            .iter()
            .map(|raw| {
                let tx = TransactionSigned::decode_2718_exact(raw)
                    .unwrap()
                    .try_into_recovered()
                    .unwrap();
                EthPooledTransaction::new(tx, raw.len())
            })
            .collect()
    }
}

fn setting(name: &str, default: usize, min: usize, max: usize) -> usize {
    let n = std::env::var(name).map(|v| v.parse().expect("integer option")).unwrap_or(default);
    assert!((min..=max).contains(&n), "{name} outside {min}..={max}");
    n
}

#[test]
#[ignore = "local performance harness, use frame_bench.py"]
fn matched_transfers() {
    let path = PathBuf::from(std::env::var_os("FRAME_BENCH_OUTPUT").expect("FRAME_BENCH_OUTPUT"));
    let replay = std::env::var_os("FRAME_BENCH_IMPORT").map(PathBuf::from);
    let count = setting("FRAME_BENCH_BATCH", 16, 1, 32);
    let warmup = setting("FRAME_BENCH_WARMUP", 6, 0, 1000);
    let samples = setting("FRAME_BENCH_SAMPLES", 50, 2, 10000);
    let (genesis, batches) = if let Some(block_file) = &replay {
        (std::fs::read_to_string(block_file.with_extension("genesis.json")).unwrap(), None)
    } else {
        let mut genesis: Value = serde_json::from_str(&local_genesis(true)).unwrap();
        genesis["config"]["experimentalFrameTime"] = json!(3);
        let batches = [Batch::new(EC, count, &mut genesis), Batch::new(PQ, count, &mut genesis)];
        (genesis.to_string(), Some(batches))
    };
    let chain = reth_bsc::chainspec::parser::parse_genesis_json(&genesis).unwrap();
    let validator = Address::from_slice(&chain.genesis_header().extra_data[32..52]);
    let parent = SealedHeader::new(chain.genesis_header().clone(), chain.genesis_hash());
    let snapshot = genesis_snapshot(chain.clone());
    let snapshots: Arc<dyn SnapshotProvider + Send + Sync> =
        Arc::new(MockSnapshotProvider::default());
    snapshots.insert(snapshot.clone());
    assert!(reth_bsc::shared::set_snapshot_provider(snapshots.clone()).is_ok());
    let headers = Arc::new(reth_provider::test_utils::MockEthProvider::default());
    headers.add_header(parent.hash(), parent.header().clone());
    assert!(reth_bsc::shared::set_header_provider(headers.clone()).is_ok());
    init_global_signer(B256::repeat_byte(9)).unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _entered = runtime.enter();
    let factory = create_test_provider_factory_with_node_types::<BscNode>(chain.clone());
    init_genesis(&factory).unwrap();
    let config = BscEvmConfig::new(chain.clone());
    let parlia = Arc::new(Parlia::new(chain.clone(), 200));
    // Block 1 initializes Parlia system contracts. Commit it once so that pool
    // validation sees the active fork and block 2 only adds the usual deposit.
    let (parent, snapshot) = {
        let provider = factory.database_provider_rw().unwrap();
        let state = provider.latest();
        let mut db = StateProviderDatabase::new(EvmStateProviderAdapter(&state));
        let attrs = mining_attributes(&parent, &snapshot, validator);
        let mut builder = config.builder_for_next_block(&mut db, &parent, attrs).unwrap();
        builder.apply_pre_execution_changes().unwrap();
        let built = builder.finish(&state, None).unwrap();
        let mut plain = built.block.sealed_block().clone_block();
        finalize_new_header(
            parlia.clone(),
            &snapshot,
            &parent,
            &mut plain.header,
            &snapshots,
            (parent.timestamp + 3) * 1000,
            None,
        )
        .unwrap();
        let snapshot = snapshot
            .apply(validator, &plain.header, vec![], None, None, None, chain.as_ref())
            .unwrap();
        snapshots.insert(snapshot.clone());
        let parent = SealedHeader::seal_slow(plain.header.clone());
        headers.add_header(parent.hash(), plain.header.clone());
        let block = SealedBlock::seal_slow(plain).try_recover().unwrap();
        let exec =
            config.batch_executor(StateProviderDatabase::new(EvmStateProviderAdapter(&state)));
        let output = exec.execute(&block).unwrap();
        let hashed = HashedPostState::from_bundle_state::<KeccakKeyHasher>(output.state.state());
        let (root, updates) = state.state_root_with_updates(hashed.clone()).unwrap();
        assert_eq!(parent.state_root, root);
        drop(state);
        provider
            .append_blocks_with_state(
                vec![block],
                &ExecutionOutcome::single(1, output),
                hashed.into_sorted(),
            )
            .unwrap();
        provider.write_trie_updates(updates).unwrap();
        provider.static_file_provider().commit().unwrap();
        provider.commit().unwrap();
        (parent, snapshot)
    };
    // Both paths include the same decoding, snapshot work, EVM execution and
    // trie computation. File reads and correctness assertions are untimed.
    let import_block = |raw: &[u8]| {
        let ((block, output, root, receipts_root, tx_root), import) = timed(|| {
            let plain: BscBlock = alloy_rlp::decode_exact(raw).unwrap();
            let tx_root = proofs::calculate_transaction_root(&plain.body.transactions);
            let current = snapshot
                .apply(validator, &plain.header, vec![], None, None, None, chain.as_ref())
                .unwrap();
            snapshots.insert(current);
            headers.add_header(plain.header.hash_slow(), plain.header.clone());
            let block = SealedBlock::seal_slow(plain).try_recover().unwrap();
            let provider = factory.database_provider_ro().unwrap();
            let state = provider.latest();
            let exec =
                config.batch_executor(StateProviderDatabase::new(EvmStateProviderAdapter(&state)));
            let output = exec.execute(&block).unwrap();
            let hashed =
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(output.state.state());
            let root = state.state_root_with_updates(hashed).unwrap().0;
            let receipts =
                output.result.receipts.iter().map(TxReceipt::with_bloom_ref).collect::<Vec<_>>();
            let receipts_root = proofs::calculate_receipt_root(&receipts);
            (block, output, root, receipts_root, tx_root)
        });
        let h = block.header();
        assert_eq!(h.parent_hash, parent.hash());
        assert_eq!(h.state_root, root);
        assert_eq!(h.receipts_root, receipts_root);
        assert_eq!(h.transactions_root, tx_root);
        assert_eq!(h.gas_used, output.result.gas_used);
        assert_eq!(output.result.receipts.len(), count + 1);
        (block, output, import)
    };
    if let Some(block_file) = replay {
        let (block, _, import) = import_block(&std::fs::read(block_file).unwrap());
        let report = json!({"block_hash": block.hash(), "import": import});
        std::fs::write(path, serde_json::to_vec(&report).unwrap()).unwrap();
        return;
    }
    let batches = batches.unwrap();
    let client = BlockchainProvider::new(factory.clone()).unwrap();
    let mut rows = Vec::with_capacity(2 * (warmup + samples));
    let mut reference = [None, None];
    for pair in 0..warmup + samples {
        for position in 0..2 {
            let index = (pair + position) % 2;
            let batch = &batches[index];
            let blob_store = InMemoryBlobStore::default();
            let inner =
                TransactionValidationTaskExecutor::eth_builder(client.clone(), config.clone())
                    .no_eip7594()
                    .with_custom_tx_type(alloy_consensus::TxType::Eip8141 as u8)
                    .build::<EthPooledTransaction, _>(blob_store.clone());
            let pool = Pool::new(
                BscTxValidator::from_eth(inner, false, None),
                CoinbaseTipOrdering::default(),
                blob_store,
                PoolConfig::default().with_disabled_protocol_base_fee(),
            );

            let (decoded, decode) = timed(|| batch.decode());
            let (results, admission) = timed(|| {
                runtime.block_on(pool.add_transactions(TransactionOrigin::Local, decoded))
            });
            assert_eq!(results.len(), count);
            for result in results {
                result.expect("pool admission");
            }
            assert_eq!(pool.pending_transactions().len(), count);
            let txs: Vec<_> =
                batch.ids.iter().map(|id| pool.get(id).unwrap().to_consensus()).collect();

            // Each block is built on the same post-initialization state. Never write the outcome
            // back to the database.
            let provider = factory.database_provider_ro().unwrap();
            let state = provider.latest();
            let mut db = StateProviderDatabase::new(EvmStateProviderAdapter(&state));
            let attrs = mining_attributes(&parent, &snapshot, validator);
            let (built, build) = timed(|| {
                let mut builder = config.builder_for_next_block(&mut db, &parent, attrs).unwrap();
                builder.apply_pre_execution_changes().unwrap();
                for tx in txs {
                    builder.execute_transaction(tx).unwrap();
                }
                builder.finish(&state, None).unwrap()
            });
            let mut plain = built.block.sealed_block().clone_block();
            let (raw, seal_encode) = timed(|| {
                finalize_new_header(
                    parlia.clone(),
                    &snapshot,
                    &parent,
                    &mut plain.header,
                    &snapshots,
                    (parent.timestamp + 3) * 1000,
                    None,
                )
                .unwrap();
                alloy_rlp::encode(&plain)
            });
            drop(state);
            drop(provider);
            let (block, output, import) = import_block(&raw);
            let ((), verify) = timed(|| batch.verify());

            let h = &plain.header;
            assert_eq!(built.execution_result.receipts, output.result.receipts);
            assert_eq!(block.senders()[..count], batch.senders);
            assert_eq!(block.senders()[count], validator);
            let account =
                |address: Address| output.state.account(&address).unwrap().info.as_ref().unwrap();
            let mut user_gas = 0;
            for (i, receipt) in output.result.receipts[..count].iter().enumerate() {
                let receipt = receipt.as_eip8141().unwrap();
                assert_eq!(receipt.payer, batch.senders[i]);
                assert_eq!(receipt.frame_receipts.len(), 3);
                assert!(receipt.frame_receipts.iter().all(|f| f.status == FrameStatus::Success));
                assert_eq!(receipt.frame_receipts[2].gas_used.state, 183_600);
                assert_eq!(block.body().transactions[i].encoded_2718(), batch.raw[i]);
                let used = receipt.cumulative_gas_used - user_gas;
                let sender = account(batch.senders[i]);
                assert_eq!(sender.nonce, 1);
                assert_eq!(sender.balance, U256::from(BALANCE - VALUE - used * PRICE));
                assert_eq!(account(indexed(RECIPIENT, i)).balance, U256::from(VALUE));
                user_gas = receipt.cumulative_gas_used;
            }
            let deposit = &block.body().transactions[count];
            assert_eq!(deposit.to(), Some(DEPOSIT));
            assert_eq!(deposit.value(), U256::from(user_gas * PRICE));
            assert!(output.result.receipts[count].status());
            assert_eq!(block.hash(), *reference[index].get_or_insert(block.hash()));
            assert_eq!(account(DEPOSIT).balance, U256::from(user_gas * PRICE));
            if pair == warmup {
                let file = path.with_extension(format!("{}.rlp", batch.scheme));
                std::fs::write(file.with_extension("genesis.json"), &genesis).unwrap();
                std::fs::write(file, &raw).unwrap();
            }
            rows.push(json!({
                "iteration":pair, "position":position, "warmup":pair<warmup, "scheme":batch.scheme,
                "count":count, "user_gas":user_gas, "block_gas":h.gas_used,
                "tx_bytes":batch.raw.iter().map(Vec::len).sum::<usize>(), "block_bytes":raw.len(),
                "block_hash":block.hash(), "state_root":h.state_root, "receipts_root":h.receipts_root,
                "stages":{"decode":decode, "admission":admission, "build":build,
                    "seal_encode":seal_encode, "import":import, "verify":verify},
            }));
        }
    }
    let rss = usage().ru_maxrss as u64;
    let report = json!({
        "batch":count, "warmup":warmup, "samples":samples, "parent":parent.hash(),
        "parent_state_root":parent.state_root, "chain_id":chain.chain_id(),
        "price_wei":PRICE, "transfer_wei":VALUE, "starting_balance_wei":BALANCE,
        "rayon_threads":rayon::current_num_threads(), "debug_assertions":cfg!(debug_assertions),
        "peak_rss_bytes":if cfg!(target_os="macos"){rss}else{rss*1024},
        "tx_ids":[batches[0].ids,batches[1].ids], "rows":rows,
    });
    std::fs::write(path, serde_json::to_vec(&report).unwrap()).unwrap();
}
