# Amsterdam BAL execution for BSC

BAL recording, validation and parallel execution activate at Amsterdam.
Block-height slots are a separate follow-up in [#711](https://github.com/bnb-chain/reth-bsc/pull/711).
No named network is scheduled.

A block access list (BAL) describes the accounts and storage accessed by each
transaction, including their intermediate values. Workers can execute different
transactions concurrently using those values. Results are committed in block
order, and the BAL reconstructed from execution must match the signed header.
Missing attachments use sequential execution and still verify that commitment.

## Build the paired implementation

The pinned Reth revision (`f415178643f071cdedb12736450f9e581f818a39`)
combines the Reth-BSC develop dependency `1d1a0a3` with the worker hooks from
[bnb-chain/reth #263](https://github.com/bnb-chain/reth/pull/263) and storage
support from [bnb-chain/reth #268](https://github.com/bnb-chain/reth/pull/268).
No sibling checkout is required.

```sh
cargo build --locked --bin reth-bsc
```

Both companion changes must be integrated before merging this upgrade.

## Activation and fallback

Use a custom genesis with an explicit unsigned `config.amsterdamTime` timestamp
and the preceding BSC forks scheduled coherently. London must also be active.
Absent or null `amsterdamTime` leaves Amsterdam unscheduled. The named networks
remain unscheduled.

After activation, headers require a signed `blockAccessListHash`. This version
rejects `slotNumber` even after Amsterdam. Include #711 before activating
Amsterdam on a network that requires block-height slots.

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
cargo test --locked --lib -- --test-threads=1
git clone https://github.com/bnb-chain/reth.git ../reth-bsc-bal-engine
git -C ../reth-bsc-bal-engine checkout --detach f415178643f071cdedb12736450f9e581f818a39
cd ../reth-bsc-bal-engine
cargo test --locked -p reth-engine-tree tree::payload_processor::bal -- --test-threads=1
```

The November 30 cross-client run used two Reth validators (parallel enabled
and disabled), a Go-BSC validator and a Reth observer. The reference was
Go-BSC `e5e6ff018771b6aada1744ae40a12274d812a074` with the startup override
patch in `testing/bal/go-reference.patch`. It predates this rebase.

The run directory retains genesis, commands, source snapshots, binary hashes,
workload receipts and node logs. See `amsterdam-bal-validation.md` for outcomes
and limitations. Functional agreement demonstrates correctness for the tested
workloads; it does not establish a performance improvement or production release
readiness.
