# BSC Mining Quick Start Guide

This guide shows how to test mining with reth-bsc using an ephemeral development identity. Use a securely stored, explicitly configured key for a persistent validator identity.

## 🚀 Super Quick Start (Auto-Generated Keys)

Set `REGISTRY_PROXY_ADDRESS` to the deployed builder registry proxy on your network, then start mining:

```bash
export BSC_BUILDER_REGISTRY_CONTRACT_ADDRESS="${REGISTRY_PROXY_ADDRESS:?Set the registry proxy address}"
export BSC_MINING_ENABLED=true
cargo run -- --chain bsc --datadir ./test-datadir
```

The commands below use the same registry setting. If a trusted Sentry handles builder admission,
see the [delegation settings](MINING.md#on-chain-mev-builder-registry).

**That's it!** The system will:
1. ✅ Automatically generate a validator private key
2. ✅ Derive the validator address from the key
3. ✅ Start mining with proper Parlia consensus
4. ✅ Log the public validator address without exposing the private key

## 📋 What You'll See

When you start mining, you'll see logs like this:

```text
INFO Mining enabled but no keys provided - generating development keys
WARN Using an ephemeral development key; it is not persisted and the validator identity changes on restart. Do not use in production. validator_address=<PUBLIC_VALIDATOR_ADDRESS>
```

**The generated private key is not logged or persisted.** Restarting without an explicitly configured key creates a new identity. To reuse an identity, provision a key securely before starting the node.

## 🔧 Configuration Options

### Environment Variables

```bash
# Enable/disable mining
export BSC_MINING_ENABLED=true

# For a persistent identity, inject the key before running this shell
: "${BSC_PRIVATE_KEY:?Inject BSC_PRIVATE_KEY through your secret manager}"
export BSC_PRIVATE_KEY

# Mining parameters (optional)
export BSC_GAS_LIMIT=30000000
export BSC_MINING_INTERVAL_MS=500
```

### Using Your Own Keys

If you have existing validator keys, have your secret manager inject `BSC_PRIVATE_KEY` into the process environment. Never paste the value into shell commands or source files. Alternatively, use an encrypted keystore via `BSC_KEYSTORE_PATH` and securely inject `BSC_KEYSTORE_PASSWORD`. For the private-key environment option:

```bash
export BSC_MINING_ENABLED=true
: "${BSC_PRIVATE_KEY:?Inject BSC_PRIVATE_KEY through your secret manager}"
export BSC_PRIVATE_KEY
cargo run
```

### One-Line Mining

```bash
BSC_MINING_ENABLED=true cargo run -- --chain bsc --datadir ./datadir
```

## 🛡️ Security Notes

### Development vs Production

**Development (Current Setup)**:
- ✅ Auto-generates keys for easy testing
- ✅ Only the public validator address is logged; the private key is not persisted
- ⚠️ Not secure for real BSC network

**Production Setup**:
- 🔒 Use an encrypted keystore or a key injected by your secret manager
- 🔒 Never log private keys or passwords
- 🔒 Restrict access to the process environment and keystore

### Key Security

Generate and store keys with your key-management tooling. Keep private keys and passwords out of source control, shell history, and logs. Register the corresponding public validator address on the intended network; an automatically generated development identity is not a registered validator.

## 🔍 Monitoring

Monitor your mining activity:

```bash
# Watch for mining logs
tail -f logs/reth.log | grep -i mining

# Key log messages:
# - "Starting BSC mining service"
# - "Mining new block on top of block"
# - "Successfully mined block"
```

## 🔄 Different Mining Modes

### 1. Development Mode (Auto Keys)
```bash
BSC_MINING_ENABLED=true cargo run
```

### 2. Test Mode (Specific Keys)  
```bash
: "${BSC_PRIVATE_KEY:?Inject BSC_PRIVATE_KEY through your secret manager}"
export BSC_PRIVATE_KEY
BSC_MINING_ENABLED=true cargo run
```

### 3. Configuration File Mode
Config files are not supported. Use env vars or CLI.

## ❓ Troubleshooting

### Mining Not Starting
```
INFO Mining is disabled in configuration
```
**Solution**: Set `BSC_MINING_ENABLED=true`

### Key Generation Failed
```
ERROR Failed to create mining service: No signing key configured
```
**Solution**: Check that `BSC_MINING_ENABLED=true` and restart

### Database Issues
```
WARN Failed to open database for mining: ..., mining disabled
```
**Solution**: Make sure the `--datadir` path exists and is writable

### Not Authorized to Mine
```
DEBUG Mining attempt failed: Not authorized validator: 0x...
```
**Solution**: Your validator isn't in the current validator set. This is normal for development - you're testing the mining logic even if blocks won't be accepted by the real network.

## 🎯 Next Steps

1. **Test Basic Mining**: Start with auto-generated keys
2. **Provision a Persistent Identity**: Configure a securely stored key if you need to reuse the identity
3. **Monitor Logs**: Watch for successful block creation
4. **Customize Config**: Set gas limits, intervals, etc.
5. **Production Setup**: Implement proper key management

## ⚡ Advanced Usage

### Custom Gas Limit
```bash
BSC_MINING_ENABLED=true BSC_GAS_LIMIT=25000000 cargo run
```

### Faster Mining Interval
```bash
BSC_MINING_ENABLED=true BSC_MINING_INTERVAL_MS=200 cargo run
```

### BEP-675 BidBlock over gRPC

The optional gRPC listener exposes the same BidBlock admission path as
`mev_sendBidBlock`. Enable both BidBlock admission and the listener:

```bash
./target/release/reth-bsc node \
  --chain bsc \
  --mining.enabled \
  --mining.bid-block-enabled \
  --mining.mev-grpc-port 8553
```

Equivalent environment settings:

```bash
export BSC_MINING_BID_BLOCK_ENABLED=true
export BSC_MEV_GRPC_PORT=8553
export BSC_MEV_GRPC_CONCURRENCY=32
export BSC_MEV_GRPC_REQUEST_TIMEOUT_MS=10000
```

The protobuf service is `mev.v1.BidBlockService`, with unary method
`SendBidBlock`. `bid_block_rlp` is the geth RLP encoding of
`[header, transactions, sidecars]`; `signature` is the builder's 65-byte ECDSA
signature. See [`proto/mev.proto`](proto/mev.proto) for the complete schema.

The listener binds to the configured HTTP host and is plaintext, matching the
go-bsc endpoint. Keep it on a private validator/sentry network or protect it
with a trusted proxy, network ACL, or mTLS termination.

### Programmatic Configuration
```rust
use reth_bsc::node::miner::MiningConfig;

// Quick development setup
let config = MiningConfig::development();

// Or from environment
let config = MiningConfig::from_env();
```

## 🚨 Important Notes

- **Auto-generated keys are for DEVELOPMENT only**
- **Generated keys are not persisted; configure a securely stored key to reuse a validator identity**
- **Mining will work but blocks may not be accepted without proper validator registration**
- **This is perfect for testing mining logic and development**

Start mining now with just one command:
```bash
BSC_MINING_ENABLED=true cargo run -- --chain bsc --datadir ./test-mining
```
