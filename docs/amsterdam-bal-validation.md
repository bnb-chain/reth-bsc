# Amsterdam BAL local validation — 2026-11-30

Implementation branch: `feat/bsc-bal-parallel-execution`, based on reth-bsc
`57fc627f3eed844b9b148942343d80b0840e755c`.
The companion Reth base is `5e971cf5060a018824342755fd23ef2ccea89588`; the tested
engine changes are published at `0cc955dfafe965825c972c250296b5e563eb93e9` in
[bnb-chain/reth #263](https://github.com/bnb-chain/reth/pull/263).
The Go-BSC reference is `e5e6ff018771b6aada1744ae40a12274d812a074` plus the
Amsterdam startup-override patch included in `testing/bal/go-reference.patch`.
See [the implementation guide](amsterdam-bal.md) for rebuilding both changes.

## Review-stack revision

The implementation was split into five buildable layers on 2026-12-03. Before
rebasing, the combined tree was byte-for-byte identical to PR #658 at
`7d1cc7435a184baec5d4e6264958d3b4b63f582a`. The stack is now based on develop
`18807fa7ad122f494effd68dab741ddadc0f0b8f`, preserving its newer early legacy-bid
budget checks and live miner gas target. The cross-client evidence below belongs
to the original November 30 source snapshot; it has not been rerun on the rebased
stack. Fresh validation of the rebased stack: all five layers passed
`cargo +1.99.0 check --locked --workspace --all-targets`; the combined BSC library
suite passed 1,183 tests with zero failures and one existing ignored test, run
serially. Splitting the review does not resolve the retained release-validation gaps.

## Final run

Evidence directory on the development host:
`/Users/chee/Documents/repo/bal-parallel-cluster-r4-2026-11-30/results`.
The adjacent scripts, genesis and suite configuration reproduce the workloads
with the existing local validator fixtures. Wallet files are not part of this
branch or report.

The final Reth executable SHA-256 is
`64cf8ac9004f6100de9ed1dcaebd758eec4bc2256c2aeb531271d5f1c8130bcf`.
Build profile: development, Rust 1.99.0, debug info disabled; this is not a
performance benchmark. Exact source patches and the new gas module are retained
under `results/final-source/`.

Chain 714 has three validators: Reth with BAL parallel execution enabled, Reth
with `--engine.disable-bal-parallel-execution`, and Go-BSC. A fourth Reth node
observes/imports with parallel execution enabled. RPC endpoints are localhost
44460–44463; each Reth node uses a 64 MB cross-block cache. Amsterdam activates at
Unix timestamp `1796033098`.

| Check | Result | Evidence |
| --- | --- | --- |
| BSC library suite | 1,171 passed, 0 failed, 1 existing ignored | `bsc-unit-tests.log` |
| Upstream BAL engine tests | 26 passed | `engine-bal-tests.log` |
| BSC library Clippy | Passed; no BSC warnings, existing dependency warnings remain | `clippy.log` |
| External EF harness compilation | Passed; EF execution fixtures not run | `ef-check.log` |
| BNB, ERC20, CAS20, Uniswap V2 | 36 checks, 67 transactions passed | `functions-report.json`, `functions.log` |
| BEP-675 admission and invalid-BAL revocation | 15/15 passed | `bep675-tier1.log` |
| Valid bids, competing bids, underpriced-bid revocation | 3/3 passed; valid bids became canonical with builder tags | `bep675-tier2.log` |
| Dependent transfer burst | 24 transactions passed; receipts and final balances match all clients | `burst-report.json` |
| Actual parallel execution | Multiple worker records tied to burst-block parents; disabled node has none | `parallel-worker-evidence.json` |
| Peer corruption and missing attachment | Corrupt attachment rejected; same block imports without attachment | `negative-peer-report.json` |
| Controlled restart | All four nodes recovered and advanced on the existing databases | `restart-recovery-report.json` |
| Final canonical comparison | 677 consecutive blocks (0–676), 91 workload receipts and 3 canonical builder blocks agreed across all four nodes | `consensus-report.json`, `verified-blocks.json` |

The functional suite checks exact BNB debit/credit and fees, ERC20 allowance and
rollback, CAS20 asset/stablecoin creation and roles, and real Uniswap factory,
router and pairs including CAS20 pools. It checks quotes, balances, reserves,
liquidity removal and deliberate reverting transactions. Bid tests restore local
builder permission afterward.

## Failures found and corrected

- Contract deployment exposed beneficiary fee credit including unused Amsterdam
  state reservoir. Corrected fee accounting; added a regression covering a
  35-million-gas declaration; repeated the full functional workload.
- CAS20 needed Amsterdam execution/state gas accounting instead of Jenner-only
  prices. Native creation, storage allocation, refund and rollback checks now
  pass alongside cross-client token/swap execution.
- A missing BAL account during payment-lane classification was incorrectly
  classified as a local database fault. It now invalidates the builder's block
  and triggers revocation, while genuine database failures remain local faults.
  The live admission suite reproduced and then verified this fix.

## Retained limitations and unsuccessful attempts

The earlier `bal-parallel-cluster-r3-2026-11-30` run agreed on 1,692 consecutive
canonical blocks and 91 workload receipts before later restart experiments.
It subsequently stopped at height 2261: both Reth and Go-BSC failed the next
system-contract call to `0x1000` with an invalid opcode after the 10:00 UTC
boundary, with the test's breathe interval set to 1,200 seconds. The root cause
is not established. This is a shared failure, not demonstrated client divergence;
long-duration/breathe-boundary validation remains incomplete. See its
`results/shared-boundary-failure.json` and node logs. Read-only diagnostic calls
with empty elected-validator arguments on the fresh run succeeded and do not
explain that failure.

The optional blob extension in R3 included the valid blob transaction but failed
sidecar RPC visibility (`[]`); malformed KZG proof rejection passed. This is the
separate blob RPC issue covered by draft PR
[reth-bsc #655](https://github.com/bnb-chain/reth-bsc/pull/655), whose fix is not
included here. Do not report the blob extension as fully passed.

Harness failures are retained separately: an observer without a signer could
not build candidate bids; an initial test peer omitted the BSC upgrade handshake;
a cache flag mistakenly supplied bytes where MB were required and caused an
oversized allocation on restart; and a rerun attempted to deactivate an already
inactive CAS20 feature. These were corrected in the final harness without
changing consensus rules or disabling parallel execution.

There is no performance claim, sustained malformed-peer/DoS campaign, or mainnet
activation. High-gas legacy builder payment reservation is covered by unit
accounting tests; the live builder tests exercise BEP-675 zero-simulation bids.
Before merging, integrate the pinned companion engine PR and resolve the
remaining release-validation issues above.
