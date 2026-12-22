# RPC full node

Run without mining, a BLS signing key, EVN or a proxied validator. Keep state root validation enabled. Keep IPC local. For a single HTTP and WebSocket port, specify the same modules for both transports. On a shared host, select unused P2P, RPC, auth RPC and metrics ports.

## Optional flags

- `--bsc.tx-broadcast-full-peers` takes comma-separated 64-digit hexadecimal enode IDs without a prefix. Use the 32-byte NodeID from the peer, distinct from its 64-byte public key. This list neither dials nor trusts peers. Each online, eligible member gets ordinary full transaction broadcasts in addition to normal fanout. Overlaps count once. With a non-empty list, signed transactions over 4096 bytes and blob transactions are announced by hash. The default list is empty.
- `--bsc.rpc-account-deltas` enables an incremental nonce and balance index for `latest` on ordinary RPC full nodes only. It defaults to off. The index covers canonical changes since the database state anchor, including masked blocks. Deleted accounts return zero. On a miss the node reads the account directly from a verified database snapshot. If the head, ancestry or checkpoints cannot be matched, the node uses the standard provider.

For `eth_getTransactionCount` with `pending`, a provider pending block takes priority. When none exists, the flag lets the node use the index for the base nonce. The pool advances the nonce up to the first gap. Pending balance, historical and hash-selected reads keep the standard path.

The peer's ETH68 UpgradeStatus opt-out applies from the first pool announcement. This also suppresses forced pushes. Requested transactions remain subject to the existing permissions. Each connection negotiates its own preference. ETH70 and ETH71 omit this exchange.

## Example for a local trial

Append the following to the existing chain and peer configuration. Add the optional flags separately. These pool sizes are trial values. They do not change the capacity of a receiving validator.

```sh
--port 30311 \
--http --http.addr 127.0.0.1 --http.port 8545 --http.api eth,net,web3,txpool \
--ws --ws.addr 127.0.0.1 --ws.port 8545 --ws.api eth,net,web3,txpool \
--txpool.pending-max-count 50000 --txpool.pending-max-size 250 \
--txpool.queued-max-count 20000 --txpool.queued-max-size 100 \
--txpool.max-account-slots 400 --txpool.nolocals --txpool.pricebump 10 \
--txpool.minimum-priority-fee 1000000
```

A successful RPC submission only confirms local admission. Check validator pending nonces and canonical receipts during single-account bursts. A receiving Reth peer with the default 16 slots can reject additional transactions before the next block. The sender's history can then suppress another announcement.

## Operating limits

- Remote votes are queued once on verified insertion or successful promotion. Source and already-informed sessions are skipped. Each session keeps 4096 recent hashes and at most 128 pending relay messages. The shared worker queue holds 1024 votes. A saturated queue drops new relay work. The existing new-connection multi-vote sync still processes only its first vote.
- BSC/2 height requests use the canonical hash. Hash requests follow the selected branch. One connection can run one request at a time. Four workers serve the node. A response carries up to 64 blocks with an 8 MiB soft limit and a 10 MiB wire limit. A large first block can exceed the soft limit. Measured candidates, including discarded ones, consume the connection's 240 MiB budget per 30 seconds. Busy or exhausted sessions can retry. This service uses its separate 512-block body cache.
- Import [the dashboard](fullnode-dashboard.json) into Grafana and select the Prometheus data source. Compare ETH retention occupancy to 8192 entries and 4 GiB. Capacity evictions can shorten the 30-minute lifetime. Warning logs are limited to one per minute. Counters retain all events.
