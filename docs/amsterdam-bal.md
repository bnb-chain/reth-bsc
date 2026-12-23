# Amsterdam block access lists

On a custom chain, set `config.amsterdamTime` in the genesis file to an unsigned
Unix timestamp in seconds. Amsterdam starts on the first block at or after
that timestamp with London active. Omitting the field or setting it to `null`
leaves Amsterdam disabled. No named network has an activation time.

Before activation, both `blockAccessListHash` and `slotNumber` must be absent.
After activation, the Parlia header must include the block access list (BAL)
hash in `blockAccessListHash` and the block number in `slotNumber`. The
Parlia signature covers both fields.

Validators build the activation block locally. Builder bids can compete again
on the following block.

## Parallel import

By default the engine can execute transactions in parallel using the attached
BAL. Start `reth-bsc node` with `--engine.disable-bal-parallel-execution` to
execute sequentially. Both modes rebuild the BAL and verify its hash against
the header.

A downloaded block body without a BAL uses sequential execution. A live
Amsterdam block announcement without the attachment is ignored so a peer
can retry with the complete packet. An invalid attachment is rejected.
