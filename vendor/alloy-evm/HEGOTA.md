# Legacy REVM adapter on the Hegotá experiment

Reth-BSC still uses the REVM adapter for BSC-specific precompiles and execution helpers. The node uses EVM2 for block execution. The released adapter assumes every Ethereum envelope has a standard REVM transaction and receipt. The experimental Alloy types also include EIP-8141 frames.

## Source

The library, normalized Cargo manifest and README come from [alloy-evm 0.39.0](https://crates.io/crates/alloy-evm/0.39.0). The archive SHA-256 is `7b6bd5f7e5ce9858bac99275e3f548c3b63bb3e5806da0142dc0b2f518d3ec4a`. Both license files come from the [upstream commit](https://github.com/alloy-rs/alloy-evm/tree/ba6f83b80aba8cf005175f4d776d8b90796c72d9). The import trims trailing whitespace in the README.

## Compatibility changes

- In `src/rpc/transaction.rs`, reject both explicit and inferred frame requests before computing REVM transaction fields.
- In `src/tx.rs`, keep conversions for individual supported types. Remove the two infallible envelope conversions. BSC callers use `BscTxEnv::try_from_recovered_tx` to handle an unsupported envelope explicitly.
- In `src/eth/block.rs` and `src/eth/receipt_builder.rs`, require an explicit receipt builder. The old default builder has no frame receipt data. The BSC executor supplies its own receipt handling.

Keep this copy scoped to the node workspace. Once a compatible adapter is available, remove the local patch and workspace exclusion together, then rerun the locked workspace tests and verify that the legacy adapter still rejects frames.
