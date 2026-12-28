# Local frame transaction benchmark

Run this from the repository root on macOS or Linux with Python 3.9+ and the project Rust toolchain.

```sh
python3 testing/bsc-ef-tests/frame_bench.py \
  --output /tmp/bsc-frame-run --batches 1 16 32 \
  --warmup 10 --samples 100 --threads 1 --fresh-pairs 20
```

Choose a new output directory each time. A quick smoke test uses `--batches 4 --warmup 2 --samples 4 --fresh-pairs 2`. Omit `--fresh-pairs` to skip fresh processes. The runner builds a locked, optimized integration test with LTO disabled. Set `CARGO_NET_OFFLINE=true` to use cached dependencies. No running node, external RPC or real account is needed.

## What is paired

Each pair executes one ECDSA block and one leanSPHINCS block. The order alternates each iteration. Every block at a given batch size starts from the same committed block 1 on synthetic Parlia chain 8141001. Block 1 initializes the system contracts and activates the local fork. No measured block changes the parent database.

Each sender starts at nonce 0 with 1,000,000,000 wei. Each transfer sends 12,345 wei to a distinct empty recipient at 3 wei per gas. Both schemes have identical proof and approval budgets of 30,000 and 70,000 execution gas. The fixtures use separate keyed accounts backed by one deterministic test key per scheme. Each claim signs a different transaction within a batch. The same signed batches are reused across samples. Key setup, signing user transactions, pool construction and block 1 are untimed.

## Timing boundaries

| Stage | Included work |
|---|---|
| `verify` | Public EVM2 native claim verifier with the message already resolved. Exactly one call per transfer. |
| `decode` | Decode each EIP-2718 transaction, recover the sender and construct the pool transaction. |
| `admission` | Submit the decoded batch to a new in-memory pool with the BSC validator, including canonical state lookup, prefix verification and insertion. Local origin, inline validation, no RPC or background worker queue. |
| `build` | Create the builder, run pre-execution, execute the admitted transactions in fixture order and finish with state and body roots. Selecting transactions from the pool is untimed. |
| `seal_encode` | Sign the Parlia header and encode the block as RLP. |
| `import` | In the same process, decode the sealed block, recover senders, apply the snapshot, execute on a fresh state view and compute transaction, state and receipt roots. |
| `fresh_import` | Optional first user-block import in a separate process per sample, using the saved RLP. Setup rebuilds block 1 and reads the file before the timer. The OS page cache is uncontrolled. |

The proof-only stage is a diagnostic. Admission, building and import already do their own proof work. Do not add the stages to estimate end-to-end latency. These measurements exclude networking, production queueing, persistence of the measured block and full consensus sync. The Rayon setting controls its worker pool and does not pin the process to one core.

## Results and checks

- `manifest.json` records the revision, local change flag, dependency pins, build settings, binary and lockfile hashes, machine and workload.
- `batch-N.json` retains warm-ups, paired raw wall nanoseconds, process CPU microseconds, process peak RSS in bytes, block commitments, gas and wire sizes. Peak RSS includes setup and both schemes. `batch-N.fresh.json` holds optional fresh imports. Signed RLP and genesis files are saved alongside them.
- `summary.csv` excludes warm-ups. Wall times are per batch in microseconds. The p50 is the median and p95 uses nearest rank. Throughput is batch size divided by the median duration. The paired ratio is the median of individual leanSPHINCS durations divided by the corresponding ECDSA durations. Ratios above one mean leanSPHINCS took longer. Use enough samples before interpreting tails.
- The run checks admission, signed bytes, every frame status, sender nonces, final balances, the system deposit, gas and block commitments. The importer independently recomputes roots. Fresh imports must match the original block hash. A missing sample, changed block or rejected transfer fails the run.

For comparisons, use a quiet host, repeat in reverse batch order and retain both outputs. Gas and encoded size describe protocol costs. Wall time and CPU use depend on the machine and build.
