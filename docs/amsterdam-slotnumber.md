# Amsterdam SlotNumber / BAL preparation

## Scope

This change prepares BSC's Amsterdam execution and header plumbing without scheduling
activation on mainnet, Chapel, Rialto, or the built-in local chain. It is independent
of the miner signature-cache change, which is not included in this patch.

A custom genesis can opt in with `config.amsterdamTime`, an unsigned Unix timestamp
in **seconds**. Omission or JSON `null` leaves Amsterdam disabled; zero enables it
from the start, provided London is active. The activation comparison is inclusive:
`block.timestamp >= amsterdamTime`. No production activation timestamp is supplied.

## Behavior

- Before Amsterdam, both `SlotNumber` and `BlockAccessListHash` must be absent.
- After activation, both are required and BSC's slot equals the current block number,
  not wall-clock slots, the parent's slot, or an externally supplied builder slot.
- Header execution preserves the supplied slot so malformed input is not silently
  repaired. Mining/pending/simulation derive the next slot from the next block number.
  The engine payload accessor exposes the header's slot.
- The EVM selects Amsterdam instructions, including `SLOTNUM`. RPC overrides that
  move execution back across the fork also disable Amsterdam gas flags.
- Parlia signing appends BAL hash and slot, in that order. These fields are covered
  even when the parent beacon root is absent; changing either changes the seal hash.
- Both assembly paths propagate the computed BAL hash and reject BAL presence that
  disagrees with activation. Import compares the reconstructed hash with the header.
- The activation block is built locally: cached legacy bids and BidBlocks cannot
  replace it, matching Go-BSC's activation-block rule.

## BAL execution

The concrete-state hooks in `BscEvmConfig` connect BSC's executor to revm's existing
BAL builder without changing the pinned Reth dependency. Pre-execution uses index 0;
user transactions use indices 1..N. Deferred Parlia system transactions use their
actual receipt positions, not the outer import loop's already-advanced index.
Remaining protocol writes use the following index.

Protocol mutations and the following system transaction share a scope. Their original
account/storage values are retained across intermediate commits so a net-zero balance
round trip does not become a spurious BAL write. State commits still reach the normal
state-root hooks. Failed or rejected user candidates do not contribute a committed BAL.

The standalone BSC binary disables the upstream Ethereum BAL parallel-execution path:
that path commits independent worker outputs and does not model deferred Parlia
finalization. BAL reconstruction/validation remains sequential. Embedders using a
custom launcher must also disable BAL parallel execution.

This change does not add a BSC-specific BAL sidecar transport or serving API. Blocks
can be imported by reconstructing the BAL from execution; the builder also returns
the constructed BAL through the existing outcome interface.

## Gas compatibility

Selecting Amsterdam also selects revm's EIP-8037/EIP-2780 behavior. Consequently this
patch separates receipt gas from block execution/state gas, applies both block and
payment-lane budgets, retains Parlia's scalar system-gas contribution, excludes unused
state-gas reservoir from fees, uses Amsterdam authorization processing while preserving
the BSC blacklist, and checks the uint32 total transaction gas cap. System transactions
retain their uncapped execution budget and zero intrinsic gas.

## Reference

Compared against Go-BSC commit
[`e5e6ff018771b6aada1744ae40a12274d812a074`](https://github.com/bnb-chain/bsc/commit/e5e6ff018771b6aada1744ae40a12274d812a074):

- [configuration and activation](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/params/config.go)
- [Parlia header validation and system finalization](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/consensus/parlia/parlia.go)
- [seal encoding](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/core/types/block.go)
- [miner slot derivation and activation-block selection](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/miner/worker.go)
- [BAL scopes](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/core/state_processor.go)
- [gas and authorization rules](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/core/state_transition.go)
- [payment-lane dimensions](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/core/payment_lane.go)

## Local verification

Focused tests cover absent/null/zero/timestamp activation, the London prerequisite,
built-in networks remaining disabled, premature/missing/wrong header fields, actual
SLOTNUM execution, next-block slot derivation, backward overrides, signature RLP
ordering, and protocol/system BAL net-change normalization.

Eight seal hashes are independent Go-generated fixtures: the reference
`EncodeSigHeader` function was compiled with Go's RLP/Keccak implementation for
slots 0, 7, 128, and uint64 max, with and without a beacon root.
The resulting expected hashes are embedded in `src/node/evm/amsterdam_tests.rs`.

The four-block integration fixture crosses activation and exercises real BSC
mining/finalization, system transactions, payment-lane admission, import reconstruction,
state-root comparison, matching BAL hashes, and rejection of missing/wrong execution
BAL commitments. This is a local fixture, **not** a Go-BSC/reth multi-node replay or
production-chain replay.

Commands:

```sh
CARGO_PROFILE_RELEASE_LTO=false cargo test --locked --offline --release -p reth_bsc --lib -- --test-threads=1
CARGO_PROFILE_RELEASE_LTO=false cargo test --locked --offline --release -p bsc-ef-tests --test bid_block_harness -- --test-threads=1
RUSTFLAGS='-D warnings' cargo clippy --workspace --tests --all-features --locked --offline
```

Results on the isolated PR branch based on `develop` at `ec781ca`, with Rust 1.98.1:
1,165 library tests passed (one ignored); all eight harness tests passed;
workspace/test/all-feature Clippy passed with warnings denied. The library suite
ran outside the sandbox to permit the TCP/IPC tests. These counts exclude the
separate miner signature-cache work.
Go vectors were generated with Go 1.27.1. The `nightly-2026-05-11` workspace format
check reports only pre-existing differences in `src/evm/precompiles/bls.rs`, an
untouched section of `src/node/consensus.rs`, and `src/rpc/block_overrides_tests.rs`;
those unrelated lines were not rewritten. `git diff --check` passed.

Production activation still requires an agreed network schedule and cross-client
activation/reorg, contract-heavy, authorization, system-transaction, and gas-boundary
validation. Passing these local fixtures is not a claim that the complete upstream
Amsterdam conformance suite has been run.
