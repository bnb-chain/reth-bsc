# Amsterdam BAL execution for BSC

This implementation starts from reth-bsc `develop` at
`57fc627f3eed844b9b148942343d80b0840e755c` and adds the consensus prerequisites
for the existing Reth BAL parallel executor. The five-part review stack is rebased onto develop
`18807fa7ad122f494effd68dab741ddadc0f0b8f`. It is an experimental integration
draft for a future opt-in protocol configuration, not a Jenner compatibility
fix or a scheduled mainnet/testnet upgrade. Public genesis activation and the
parallel worker hooks are introduced only in the final part of the stack.

A block access list (BAL) describes the accounts and storage accessed by each
transaction, including their intermediate values. Workers can execute different
transactions concurrently using those values. Results are committed in block
order, and the BAL reconstructed from execution must match the signed header.
Missing attachments use sequential execution and still verify that commitment.

## Build the paired implementation

The companion engine change is [bnb-chain/reth #263](https://github.com/bnb-chain/reth/pull/263),
based on `5e971cf5060a018824342755fd23ef2ccea89588` (the dependency previously
pinned by develop). Cargo.toml and Cargo.lock pin its published commit
`0cc955dfafe965825c972c250296b5e563eb93e9`; no local engine checkout is required
to build reth-bsc:

```sh
cargo +1.99.0 build --locked --bin reth-bsc
```

The companion PR must be integrated before merging this upgrade.

## Activation and fallback

Use a custom genesis with an explicit unsigned `config.amsterdamTime` timestamp
and the preceding BSC forks scheduled coherently. London must also be active.
Absent or null `amsterdamTime` leaves Amsterdam unscheduled. The named networks
remain unscheduled.

After activation, headers require `blockAccessListHash` and `slotNumber`, with
BSC slot equal to block number. Both fields enter the Parlia signing preimage.
Miners build the full BAL and attach it to new-block announcements and builder
payloads. Incoming attachments are checked for hash, decoding, structure and gas
bounds before execution. The computed BAL includes pre-execution upgrades,
committed user transactions, deferred system transactions and finalization.

Parallel execution uses the existing engine defaults. For a sequential control
node, add `--engine.disable-bal-parallel-execution`; this disables the
optimization, not Amsterdam consensus rules. Historical block retrieval currently
uses the sequential path when the full attachment is unavailable.

## BSC integration

- The canonical executor runs pre-execution once. Workers receive immutable
  parent-derived Parlia and payment-lane context.
- System transactions remain deferred until ordered finalization. Worker results
  queue them on the canonical executor without executing them twice. Their
  receipts are included in the engine receipt stream after finalization.
- Direct protocol writes coalesce with the following included transaction;
  omitted system calls and rejected mining candidates consume no BAL index.
- Amsterdam accounts for execution and state gas separately. Block gas uses the
  larger dimension; receipt cumulative gas remains transaction gas. Payment-lane
  reservations and builder payment reservations apply to both dimensions.
- CAS20 native operations use Amsterdam storage/code gas and its state reservoir.
  EIP-7702 authorizations retain BSC blacklist filtering. Beneficiary fees exclude
  the sender's unused state reservoir.
- A missing BAL account during payment classification is a validation failure,
  not a local database fault. Actual database failures remain local faults.

## Review map

| Area | Main files |
| --- | --- |
| Activation and headers | `src/chainspec/parser.rs`, `src/hardforks/`, `src/consensus/parlia/{validation,util}.rs` |
| Recording and worker integration | `src/node/evm/{bal,config,executor,post_execution}.rs` |
| Dual gas and builder reservations | `src/node/evm/gas.rs`, `src/node/miner/{payload,bid_simulator}.rs` |
| Native EVM behavior | `src/evm/handler.rs`, `src/evm/precompiles/cas20/`, `src/evm/precompiles/double_sign.rs` |
| Commitments and transport | `src/node/consensus.rs`, `src/node/engine_api/`, `src/node/network/`, `src/node/miner/bid_block.rs` |
| Companion engine | [bnb-chain/reth #263](https://github.com/bnb-chain/reth/pull/263) |

## Validation

Run the BSC library tests serially because existing vote-pool tests share global
state. To run the engine tests separately, check out its pinned revision:

```sh
cargo +1.99.0 test --locked --lib -- --test-threads=1
git clone https://github.com/bnb-chain/reth.git ../reth-bsc-bal-engine
git -C ../reth-bsc-bal-engine checkout --detach 0cc955dfafe965825c972c250296b5e563eb93e9
cd ../reth-bsc-bal-engine
cargo +1.99.0 test --locked -p reth-engine-tree tree::payload_processor::bal -- --test-threads=1
```

The local cross-client run uses two Reth validators (parallel enabled/disabled),
one Go-BSC validator and one Reth observer. Go-BSC develop at
`f2b329f1d3a4d692a4413f07498f3e7125640426` lacks this Amsterdam integration, so the
reference is its geth-1.17.9 upgrade revision
`e5e6ff018771b6aada1744ae40a12274d812a074`. That reference also requires the included
`testing/bal/go-reference.patch`: its Amsterdam CLI override was not wired through
startup. It is therefore a patched reference, not unmodified Go-BSC develop.

The run directory retains genesis, commands, source snapshots, binary hashes,
workload receipts and node logs. See `amsterdam-bal-validation.md` for outcomes
and limitations. Functional agreement demonstrates correctness for the tested
workloads; it does not establish a performance improvement or production release
readiness.
