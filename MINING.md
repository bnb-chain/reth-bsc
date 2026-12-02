# BSC PoSA Mining Implementation

## Overview

This implementation adds Proof-of-Authority (PoSA) mining capability to reth-bsc, integrating with the existing Parlia consensus mechanism. The mining service automatically produces blocks when the node is configured as a validator.

## Architecture

### Key Components

1. **BscPoSAMiner** (`src/node/engine.rs`): Main mining service
   - Monitors validator authorization
   - Implements turn-based block production
   - Handles backoff timing for non-in-turn validators
   - Collects transactions from the mempool
   - Seals blocks using Parlia consensus

2. **SealBlock** (`src/consensus/parlia/seal.rs`): Block sealing logic
   - Integrates with Parlia consensus
   - Handles validator signatures
   - Implements vote attestation for governance

3. **SnapshotProvider** (`src/consensus/parlia/provider.rs`): Validator set management
   - Tracks current validator set
   - Manages validator rotation at epoch boundaries
   - Provides validator authorization checks

## Configuration

Use environment variables or CLI flags. Config files (TOML) are not supported.

### Environment Variables

Have your secret manager inject `BSC_PRIVATE_KEY` into the process environment. Do not paste the key into shell commands, source files, or shared configuration:

```bash
export BSC_MINING_ENABLED=true
: "${BSC_PRIVATE_KEY:?Inject BSC_PRIVATE_KEY through your secret manager}"
export BSC_PRIVATE_KEY
```

### Command Line Arguments

Enable mining with a CLI flag while supplying the key through the environment. Avoid passing private keys as CLI arguments, which can appear in shell history and process listings:

```bash
: "${BSC_PRIVATE_KEY:?Inject BSC_PRIVATE_KEY through your secret manager}"
export BSC_PRIVATE_KEY
reth-bsc node --chain bsc --mining.enabled
```

### Programmatic Configuration

For custom setups, create the config in code:

```rust
use reth_bsc::node::miner::MiningConfig;

let mining_config = MiningConfig {
    enabled: true,
    private_key_hex: Some(std::env::var("BSC_PRIVATE_KEY").expect("BSC_PRIVATE_KEY must be injected")),
    gas_limit: Some(30_000_000),
    ..Default::default()
};
```

## Security Considerations

### ⚠️ Private Key Management

**NEVER** embed private keys or keystore passwords in source files, examples, shared configuration, or logs. Use an encrypted keystore (`BSC_KEYSTORE_PATH`) with its password (`BSC_KEYSTORE_PASSWORD`) injected by your secret manager, or inject `BSC_PRIVATE_KEY` directly into a protected process environment. Restrict access to the process environment and keystore.

Automatically generated keys are ephemeral development identities. They are not printed or persisted; configure a securely stored key before starting if the validator identity must survive restarts.

### Key Validation

The system automatically derives the validator address from your private key:

```rust
// Derives address from private key and compares with configured address
let derived_address = keystore::get_validator_address(&signing_key);
// This derived address is used by the miner; no separate configuration required
```

## Mining Behavior

### Block Production Timing

1. **In-turn validators**: Mine immediately when scheduled (every ~3 seconds)
2. **Out-of-turn validators**: Wait for backoff time based on position in validator set
3. **Recently signed**: Skip turn to allow other validators to participate

### Validator Authorization

- Checks current validator set from snapshots
- Verifies node's validator address is authorized
- Implements recent signing restrictions to prevent spam

### Transaction Collection

- Fetches best transactions from the transaction pool
- Respects block gas limit constraints
- Currently simplified - full transaction processing to be implemented

## Current Limitations & TODOs

### 1. Transaction Processing
```rust
// TODO: Implement proper transaction cloning based on transaction type
// Current implementation skips actual transaction inclusion
```

### 2. Block Submission
```rust
// TODO: Implement block submission to engine API
// Currently just logs successful block creation
```

### 3. Chain State Integration
```rust
// TODO: Get current head block from chain state
// Currently uses mock block header
```

### 4. Configuration System
- Validator address configuration
- Private key management
- Database path configuration
- Mining parameters (block time, gas limits)

## Usage

### Starting Mining

The mining service automatically starts when the node launches with the PoSA payload service configured. It runs in a continuous loop:

1. Check if authorized to mine
2. Calculate optimal mining time based on turn
3. Collect transactions from pool
4. Build and seal block using Parlia consensus
5. Submit block (when implemented)

### Monitoring

Mining activity is logged with different levels:

```
INFO: Starting BSC PoSA mining service for validator: 0x...
INFO: Mining new block on top of block 12345
DEBUG: Mining attempt failed: Too early to mine, wait until 1640995200
```

### Development Testing

For development, you can:

1. Configure your private key for signing (address is derived automatically)
2. Ensure the database path is correct
3. Monitor logs for mining activity

## Integration Points

### With reth-bsc Components

- **Engine API**: Integrates with `BscPayloadServiceBuilder`
- **Consensus**: Uses existing Parlia consensus logic
- **Transaction Pool**: Pulls transactions for block building
- **Storage**: Accesses snapshots for validator authorization

### With BSC Network

- **Validator Set**: Respects BSC validator rotation
- **Block Time**: Maintains ~3 second block intervals
- **Governance**: Supports vote attestation mechanism

## Next Steps

1. **Complete Transaction Integration**: Implement proper transaction collection and processing
2. **Block Submission**: Connect to engine API or direct chain import
3. **Configuration System**: Add proper config file support
4. **Testing**: Add comprehensive tests for mining logic
5. **Monitoring**: Implement metrics and monitoring
6. **Error Handling**: Improve error recovery and retry logic

## Quick Start Guide

### Step 1: Generate Validator Keys

Generate and store a key with your key-management tooling. Supply it using the configuration above; do not print it to logs or copy it into this guide. Automatic key generation is only suitable for a disposable development identity.

### Start Mining

```bash
cargo build --release
./target/release/reth-bsc --chain bsc --datadir ./datadir
```

Monitor logs for mining activity:
- `INFO: Starting BSC PoSA mining service for validator: 0x...`
- `INFO: Mining new block on top of block 12345`

### Verify Mining

Check that blocks are being produced with your derived validator address as the beneficiary.

## Implementation Status

✅ **Complete**:
- Mining service architecture
- Validator authorization
- Turn-based mining with backoff
- Configuration system
- Security validation

🚧 **In Progress**:
- Configuration file loading
- Transaction processing
- Block submission to chain

🔄 **Todo**:
- Complete transaction integration
- Engine API connection
- Comprehensive testing
- Production hardening

This implementation provides the foundation for PoSA mining in reth-bsc. The modular design allows for gradual enhancement of each component while maintaining compatibility with the existing codebase.

### On-chain MEV builder registry

The validator can synchronize builder addresses and their issue-report URLs from a
BuilderKeyRegistry proxy on its own chain. Pass the registry proxy address to
the node when enabling synchronization.

```sh
reth-bsc node --mev.builder-registry.enabled \
  --mev.builder-registry.contract-address "$REGISTRY_PROXY_ADDRESS"
```

Synchronization is off by default. The first read runs immediately against finalized
state. Set `--mev.builder-registry.poll-interval` to change the default interval of 10 minutes. Failed reads retry with backoff
and preserve the current list.

`BSC_ALLOWED_BUILDERS` supplies the startup list. A successful
read replaces the entire list, including when the contract returns an empty list.
Manual `miner_addBuilder` and `miner_removeBuilder` are disabled while registry
synchronization is enabled. JSON-RPC and gRPC use the same builder policy.

By default, the validator checks each builder against its current allowlist and
sends simulation issue reports to the builder's HTTP(S) endpoint when available.

To delegate builder admission to a trusted sentry, pass
`--mev.sentry-url https://sentry.example.org`.

With this setting, the validator trusts the sentry's builder checks for all incoming
bids and sends simulation issue reports to that URL. Restrict access to the
validator's MEV JSON-RPC and gRPC endpoints to trusted sentries. The URL alone
does not authenticate inbound requests. Registry polling is independently controlled
by `--mev.builder-registry.enabled`. Legacy `mev_sendBid` reads `payBidTx` from
the incoming request in both modes.

The environment variables `BSC_BUILDER_REGISTRY_ENABLED`,
`BSC_BUILDER_REGISTRY_CONTRACT_ADDRESS`, `BSC_BUILDER_REGISTRY_POLL_INTERVAL` and `BSC_MEV_SENTRY_URL`
provide the same settings. Explicit CLI arguments take precedence.
