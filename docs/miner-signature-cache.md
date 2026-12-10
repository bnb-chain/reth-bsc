# Miner signature result cache

The miner's speculative execution and final packing can execute the same signature
precompile twice. This change shares the results of BLS verification (`0x66`) and
Tendermint secp256k1 recovery (`0x69`) between these executions and subsequent local
payload rebuilds. Transaction gas charges and execution results remain unchanged.

## Implementation and review entry points

- `src/evm/precompiles/miner_cache.rs` wraps only these two active, cacheable
  precompiles using the existing Reth `CachedPrecompile` implementation.
- `src/node/miner/bsc_miner.rs` keeps one `BscEvmConfig` on `MainWorkWorker`. Payload
  builders and prewarm workers receive clones that share the cache through `Arc`.
- `src/node/evm/config.rs` installs the wrappers when the miner creates an EVM.
  Its default constructor leaves caching disabled until explicitly enabled.
- `src/node/engine.rs` enables the miner cache unless
  `--engine.disable-precompile-cache` is set. Disabling state prewarming does not
  disable signature caching during packing or later payload rebuilds.

The cache uses the actual EVM `BscHardfork`. Entries from another fork never hit,
including when a rebuild moves back across a fork boundary. Reth checks the gas
limit before returning a cached result and preserves the caller's state-gas
reservoir. Reverts and halts are not cached. A validly encoded BLS signature that
fails verification returns a successful EVM result with empty data; that result
can be cached without turning it into a successful signature verification.

CAS20 and `milliTimestamp` are not wrapped. Their state-dependent behavior remains
live. Import/validation and inspector EVMs retain their existing paths. The miner
cache is separate from the engine import cache.

Each address uses Reth's weighted LRU cache with a 1 MiB input-plus-output budget
and a 2 KiB maximum input size. Object overhead is additional. These are inherited
Reth limits, not new CLI settings. Existing `sync.caching.precompile_cache_*`
metrics carry `source="miner"` and `address` labels; they aggregate miner prewarm
and packing activity rather than separating the two phases.

## Go-BSC comparison

The reference is Go-BSC commit `e5e6ff018771b6aada1744ae40a12274d812a074`:

- [Mining EVM cache attachment](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/miner/worker.go#L801)
- [Mining prefetch sharing the same storage](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/miner/worker.go#L930)
- [Address/fork cache isolation](https://github.com/bnb-chain/bsc/blob/e5e6ff018771b6aada1744ae40a12274d812a074/core/vm/precompile_cache.go#L86)

The BSC miner reuses the cache implementation from the Reth revision pinned by
the base branch. The miner feature requires no change to the Reth dependency.
The import pipeline uses the same implementation in
`crates/engine/execution-cache/src/precompile_cache.rs`.

Cache scope, limits, metrics and eligible addresses are implementation choices and
are not identical to Go-BSC. This first version only adds the two BSC signature
addresses to mining. No caller-visible execution or gas change is intended. The
packing tests below compare Reth cache-on/cache-off execution. A separate test runs
the same signature vectors as Go-BSC on both clients.

## Reproduce local validation

Run from the repository root. The harness uses process-wide test chain state, so
run its tests serially, as the repository CI does.

```sh
CARGO_PROFILE_RELEASE_LTO=false cargo test --locked --offline --release -p bsc-ef-tests --test bid_block_harness -- --test-threads=1 --nocapture
CARGO_PROFILE_RELEASE_LTO=false cargo test --locked --offline --release -p bsc-ef-tests --test bid_block_harness signature_cache::signature_cache_packing_times -- --ignored --exact --test-threads=1 --nocapture
RUSTFLAGS='-D warnings' cargo clippy --workspace --tests --all-features --locked --offline
git diff --check
```

`signature_cache_preserves_mined_block` compares zero, half and full prewarm hits,
plus a transfer-only control. It checks per-transaction output/status/gas, execution
results and receipts, hashed state and the assembled block, including its state
root. The boundary test checks low gas after warmup for both signature addresses,
malformed inputs, incorrect signatures, forward/backward fork transitions, CAS20
balance changes and changing block timestamps.

The local release build uses optimization level 3 with LTO disabled, matching the
original experiment. The ignored benchmark uses 64 user transactions: 16 BLS calls,
16 secp256k1 calls, and 32 transfers. Every signature input is distinct. For each scenario it discards
one warmup pair and alternates cache-on/cache-off order for nine measured pairs.
Packing includes transaction execution, Parlia finalization and MDBX state-root
calculation. It reports wall time, process CPU time and serial prewarm-plus-pack
wall time separately.

This is a fixed local workload with explicitly completed prewarming. It does not
measure live transaction-pool selection, concurrent worker scheduling, network
throughput or a production hit rate. In particular, a full-prewarm packing speedup
does not mean that signature computation disappeared: the prewarm phase already
performed it.

## Local verification on December 8, 2026

The isolated branch is based on `develop` at `18807fa7` and uses Rust 1.100.1
on aarch64 macOS. The release harness passed 10 tests. The timing test was
run separately and passed. Workspace Clippy passed with the CI flags above
on macOS. The assembled block, state root, receipts,
per-transaction results and gas matched with the cache enabled and disabled.

`go_bsc_signature_cache_vectors` uses the same bytes and gas budgets as
Go-BSC's `TestBSCPrecompileCache` at `e5e6ff01`. On Osaka and Jenner the BLS
vector returned `0x01` at 4,500 precompile gas, and the secp256k1 vector
returned `0xfa3b227adff8ea1706098928715076d76959ae6c` at 3,000 precompile
gas. The Reth test checks uncached execution and both cold and warm cached
calls. The Go reference test passed locally with Go 1.27.4.

```sh
# Run in a Go-BSC checkout at e5e6ff01.
go test ./core/vm -run '^TestBSCPrecompileCache$' -count=1
```

| Workload | Signature hits during packing | Cache off | Cache on | Block gas |
| --- | ---: | ---: | ---: | ---: |
| Mixed, no prewarming | 0 / 32 | 40.872 ms | 40.992 ms | 1,541,912 |
| Mixed, half prewarmed | 16 / 32 | 40.787 ms | 20.806 ms | 1,541,912 |
| Mixed, fully prewarmed | 32 / 32 | 40.662 ms | 0.658 ms | 1,541,912 |
| Transfers only | 0 calls | 0.529 ms | 0.529 ms | 1,344,000 |

Times are medians of nine paired measurements per mode. Including serial
prewarming, the fully warmed mixed workload took 80.895 ms with caching off
and 41.035 ms with caching on. The Go comparison covers the two precompile
fixtures. Block comparisons and timing use the Reth harness.

## Verification on the #678 base

On December 10, 2026, the debug packing harness passed all 10 regular tests on
base `4d9ebc6e`. The timing benchmark is opt-in. The Go-BSC reference test
passed on `e5e6ff01`. The Reth vector test also exercised Amsterdam on a
custom test chain, checking both signatures and their gas in uncached, cold
and warm calls. The timing table above reports the earlier release build.
