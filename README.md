# Reth @ BSC

A BSC-compatible Reth client implementation. This project is **not** a fork of Reth, but rather an extension that leverages Reth's powerful `NodeBuilder` API to provide BSC compatibility.

## About

This project aims to bring Reth's high-performance Ethereum client capabilities to the BSC network. By utilizing Reth's modular architecture and NodeBuilder API, we're building a BSC-compatible client that maintains compatibility with Reth's ecosystem while adding BSC-specific features.

## Current Status

- Historical Sync ✅
- BSC Pectra Support ✅
- Live Sync ✅
- Run as validator ❌ (soon)

### Sync Status (as of September 1st, 2025)

- **BSC Mainnet**: Synced to the tip ✅ (10.6T disk required)
- **BSC Testnet**: Synced to the tip ✅ (800GB disk usage)

## Building

### Clone and Build

```bash
# Clone the repository
git clone https://github.com/bnb-chain/reth-bsc.git
cd reth-bsc

# use cargo
cargo build  # debug mode
cargo build --release  # release mode 

# use makefile
# release mode default. 
# cargo build --bin reth-bsc --features "jemalloc,asm-keccak" --profile "release"
make build

# build in max perf profile
# RUSTFLAGS="-C target-cpu=native" cargo build --bin reth-bsc --profile maxperf --features jemalloc,asm-keccak
make maxperf 
```

## Testing

### Ethereum Execution Spec Tests

Run the [Ethereum Execution Spec Tests](https://github.com/ethereum/execution-spec-tests) to validate BSC EVM compatibility:

```bash
# Download test fixtures (v5.4.0)
make download-eest

# Run tests
make ef-tests

# Or use nextest for faster parallel execution (requires cargo-nextest)
# Install with: cargo install cargo-nextest
make ef-tests-nextest

# Clean up test fixtures
make clean-eest
```

### Replay historical BSC blocks

Use `re-execute` to check stored canonical blocks against historical state. Use an offline
copy of the node data directory containing the static files, `parlia_snapshots`, and
enough state history to reconstruct the parent of the first block.

```bash
./target/release/reth-bsc re-execute --chain bsc --datadir ./data_dir \
  --from 1000000 --to 1000100 --num-tasks 1 --log.stdout.filter reth_cli_commands=info
```

The current Reth command excludes the upper bound. This example replays blocks
1,000,000 through 1,000,099 if the database head is at least 1,000,100.
For a local chain, use the same genesis and `BREATHE_BLOCK_INTERVAL` as the nodes
that produced the blocks. The default interval is 86,400 seconds.

Run `cargo test -p reth_bsc --test re_execute --test replay_snapshots` to exercise the
CLI and checkpoint reconstruction locally. The test generates a new validator,
genesis and three signed Kepler blocks in a temporary directory on each run.

## Running

### Full Node (Recommended)

A full node stores recent state and can serve RPC requests efficiently:

```bash
./target/${profile}/reth-bsc node --full --chain bsc --datadir ./data_dir
```

### Archive Node

An archive node stores the complete blockchain history and state:

```bash
./target/${profile}/reth-bsc node --chain bsc --datadir ./data_dir
```

### BSC Testnet

To run on BSC Testnet instead of Mainnet, simply replace `--chain bsc` with `--chain bsc-testnet` in any of the above commands:

```bash
# Example: Full node on BSC Testnet
./target/${profile}/reth-bsc node --full --chain bsc-testnet --datadir ./data_dir
```

### Validator vote journal

A node with a BLS signing key reads its complete vote journal before starting services.
Set `BSC_VOTE_JOURNAL_DIR` to the directory containing `votes.jsonl`. The fallback
is `$RETH_DATADIR/voteJournal`, or `./voteJournal` when that environment variable is unset.
For a new key that has never voted, provision an empty `votes.jsonl` before first start.
For an existing key, restore its vote history when moving or restarting the validator.
A missing file, unreadable record or incomplete last line stops startup and reports the path.

### RPC Configuration

To enable RPC services, add these parameters to your node command:

#### HTTP & Websocket
```bash
# Full node with HTTP and WebSocket RPC enabled
./target/${profile}/reth-bsc node --full \
  --chain bsc \
  --datadir ./data_dir \
  --http \
  --http.addr 0.0.0.0 \
  --http.port 8545 \
  --http.api eth,net,web3,txpool,debug \
  --ws \
  --ws.addr 0.0.0.0 \
  --ws.port 8546 \
  --ws.api eth,net,web3,txpool
```

### Available API Modules

- `eth`: Ethereum JSON-RPC API (block info, transactions, etc.)
- `net`: Network information (peer count, network ID)
- `web3`: Web3 standard APIs (client version, sha3)
- `txpool`: Transaction pool information
- `debug`: Debug APIs for development (tracing, profiling)
- `trace`: Transaction tracing (requires archive node)
- `admin`: Administrative APIs (peer management)


## Sync

### Recommended Hardware for Sync (BSC Mainnet)

Build with **`make maxperf`** for mainnet sync.

Place `--datadir` on a mounted **local NVMe SSD**. When using Docker, bind-mount
that directory into the container. On AWS, EBS volumes can also appear as
`/dev/nvme*` devices; verify that the data directory uses local instance storage.

> **These recommendations assume RPC services are disabled while the node is
> catching up to the chain tip. Serving RPC traffic during catch-up is outside
> the scope of this configuration.**

CPU and memory reference: [AWS i7ie.6xlarge](https://aws.amazon.com/ec2/instance-types/i7i/).

| Resource | Recommendation |
| --- | --- |
| CPU | 24 vCPU |
| Memory | 192 GiB |
| Storage type | Local NVMe SSDs |

| Node type | Free disk space |
| --- | --- |
| FastNode | 2 TB+ |
| FullNode | 8 TB+ |
| ArchiveNode | 20 TB+ |

Allow additional space for data growth, snapshot downloads, and extraction.

**FullNode and ArchiveNode storage reference, checked October 16, 2026:**
[`bnb-chain/bsc-snapshots` usage guide, `usage/reth-bsc-snapshot.md`](https://github.com/bnb-chain/bsc-snapshots/blob/main/usage/reth-bsc-snapshot.md#requirements).
Check the snapshot guide for current requirements and details.

### 1. Genesis Sync

Sync from block 0 (will take weeks):

```bash
./target/release/reth-bsc node --chain bsc --datadir=./data_dir
```

### 2. Snapshot Sync

For a BSC FastNode snapshot, start the node with both `--minimal` and
`--engine.skip-state-root-validation`. The first flag controls retention. The second
trusts each imported block's header state root and skips the hashing and Merkle
stages. FastNode RPC omits `eth_getProof`, `eth_getMultiProof`, and `eth_getAccount`,
which need trie data. Use a fully validated data directory for independent state-root verification.

- Download BSC Reth snapshots from [BSC Reth Snapshots](https://github.com/bnb-chain/bsc-snapshots#source-4-bsc-reth-snapshots)
- For usage instructions, refer to [Reth snapshot usage](https://github.com/bnb-chain/bsc-snapshots/blob/main/usage/reth-bsc-snapshot.md)

## Monitoring

### Check Sync Status

```bash
# Check current block
curl -X POST \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}' \
  http://localhost:8545

# Check sync status
curl -X POST \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","method":"eth_syncing","params":[],"id":1}' \
  http://localhost:8545
```

### Metrics

Enable metrics endpoint for monitoring:

```bash
--metrics 0.0.0.0:6060
```

Then access metrics at `http://localhost:6060/metrics`

### Logs

Enable detailed logging:

```bash
--log.file.verbosity debug \
--log.file.directory ./logs
```

### ETH protocol support

The node advertises only `eth/68`, `eth/70`, and `eth/71`, negotiating the highest
version shared with each peer. Peers offering only other ETH versions cannot connect.
The BSC `eth/70` and `eth/71` status handshake retains total difficulty and includes
the available block range; it does not exchange `UpgradeStatus`.

### EVN Support

For `eth/68` peers, this client implements the BSC upgrade-status handshake extension. When EVN is enabled, the node requests these peers to disable transaction broadcast towards it, mirroring the Enhanced Validator Network behavior used by validator/sentry nodes. This handshake signaling is unavailable on `eth/70` and `eth/71` connections.

- Enable via CLI: `--evn.enabled`
- Or via env var: `BSC_EVN_ENABLED=true`
- EVN activates only after the node is synced (based on head timestamp lag). Override lag threshold via `BSC_EVN_SYNC_LAG_SECS` (default 30s). Existing peers are refreshed once EVN is armed.

Note: This currently affects the outgoing handshake signaling. Further EVN behaviors (e.g., peer whitelists, conditional broadcast policies) can be added incrementally.

For validators fed by fullnodes in a controlled topology,
`--bsc.disable-proactive-tx-broadcast` suppresses outgoing transaction bodies and
hash announcements to all peers while preserving transaction ingress, fetching,
and explicit request responses under the existing policies. This is independent
of EVN handshake signaling and is disabled by default. See
[Validator transaction broadcast control](docs/validator-transaction-broadcast.md).

## Storage migration (v1 → v2)

Existing nodes on the legacy v1 storage layout can upgrade to the v2 layout
(static files + RocksDB) with a one-time migration:

```bash
./target/release/reth-bsc db migrate-v2 --chain bsc --datadir ./data_dir
```

See [MIGRATE_V2.md](MIGRATE_V2.md) for the full guide — what it does, requirements, verification, and troubleshooting.

## Contributing

We welcome community contributions! Please feel free to open issues or submit pull requests.

## Disclaimer

This project is experimental and under active development. Use at your own risk. Always backup your data and test on testnet first.

## Credits

This project is inspired by and builds upon the work of:

- [BNB Chain Reth](https://github.com/bnb-chain/reth) - The original BSC implementation of Reth
- The first contributor of community version [@loocapro](https://github.com/loocapro)
- The Reth team, especially [@mattsse](https://github.com/mattsse) for their invaluable contributions to the Reth ecosystem

## Acknowledgements from BNBChain team

This project based on the excellent community versions as foundation, We extend our sincere appreciation to the teams below:
- [Reth-bsc](https://github.com/loocapro/reth-bsc) - The BSC Reth implementation from community
- [Reth](https://github.com/paradigmxyz/reth) - The reth project
- Especially thanks to:
  - [@loocapro](https://github.com/loocapro)
  - [@mattsse](https://github.com/mattsse)
  - [@klkvr](https://github.com/klkvr)
  - All contributors on reth and reth-bsc
