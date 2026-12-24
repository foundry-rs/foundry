# evm2 execution

Foundry executes every supported network family on [evm2](https://github.com/alloy-rs/evm2). The
execution contracts live in Rustdoc next to their owners:

- Network families: [`FoundryEvmNetwork` and `FoundryEvmFactory`](../../crates/evm/core/src/evm/mod.rs),
  with network-native conversion in [`FoundryTxConversion`](../../crates/evm/core/src/evm/tx.rs)
  and running-state synchronization in [`FoundryExecutionHooks`](../../crates/evm/core/src/evm/env.rs).
  Selection and dispatch follow [Custom EVM integrations](./networks.md).
- Backend and fork state: [`Backend`](../../crates/evm/core/src/backend/mod.rs) for the execution
  contract between the backend, the EVM and cheatcode inspectors, and
  [`ExecutionLifecycle`](../../crates/evm/core/src/evm/lifecycle.rs) for the accepted state of
  forks, persistent accounts, snapshots and nested transactions on top of evm2's `State`.
- Inspector stack and isolation: [`InspectorStack`](../../crates/evm/evm/src/inspectors/stack.rs),
  including the nested-transaction roots of isolated calls, `vm.executeTransaction` and
  `vm.transact`.
- Step sets: [`Cheatcodes::steps`](../../crates/cheatcodes/src/inspector.rs) decides which opcodes
  the cheatcodes step; the inspector stack's `inspector_config` combines it with the other
  inspectors' needs.
- Replaced instructions: [`with_instrumentation`](../../crates/evm/core/src/edgecov.rs) puts
  Foundry's versions of a few instructions into every network's opcode table: the coverage probes,
  a `KECCAK256` that remembers the hashes of short inputs, unless the network has its own as Monad
  does, and, for executions that can be cancelled, a `JUMPDEST` that polls the cancellation. Unlike
  a stepped opcode, they keep a frame on evm2's fast interpreter loop.

revm does not execute anything, and no Foundry crate depends on it. The
[block environment](../../crates/evm/core/src/fork/block_env.rs) that RPC fork caches and Anvil
state dumps serialize only keeps REVM's serde layout so existing files stay valid. The `base` feature, which release builds enable, still links
revm 43 and alloy-evm 0.39 through `base-evm2` and the Base crates it depends on.

## User-visible output changes

- **Step-trace JSON**: steps in `forge test --json` traces no longer carry `gas_used`. A `CREATE`
  or `CREATE2` step's `gas_cost` now excludes the gas forwarded to the new frame. Each call's
  `step_deltas` lists `gas_remaining_after` for call-like steps and for steps whose remaining gas
  differs from `gas_remaining - gas_cost`.
- **`SLOAD` values**: with `-vvvvv --opcodes SLOAD`, every `SLOAD` shows its slot and loaded value,
  including repeated reads of a slot that revm printed as a bare `SLOAD`. In `--json` step traces,
  those reads carry a `storage_change` with reason `SLOAD`.
- **Halted calls**: a call or create that halts, such as on `INVALID`, an invalid jump, an
  out-of-bounds `RETURNDATACOPY`, the memory limit or a runtime code starting with `0xEF`, reports
  all the gas forwarded to it as used, as the EVM charges it. This shows in `-vvvv` traces, `--json`
  traces, gas reports and the debugger. revm-inspectors reported only the gas spent before the
  halt, such as `[112]` instead of `[1056938743]`, and kept the output of a create rejected for
  its `0xEF` prefix. This changes every halting frame except the root of a transaction: with
  `isolate = true`, a non-static call or create made directly by the test is its own transaction
  and already reported all its gas. Nested frames, `view` calls from the test, and every call with
  `isolate = false` change.
- **`prestateTracer` diff mode**: Anvil leaves every account that was empty before the transaction
  out of `pre`, also when the transaction funds it, such as the coinbase at its first fee credit.
  This matches geth. revm-inspectors reported such an account with `"balance":"0x0"`.

## Known divergences from revm

These compatibility differences affect execution, gas reports and Anvil library integrations.

- **Recipient balance overflow**: evm2's `State::transfer` saturates the recipient's balance at
  `type(uint256).max` instead of halting with revm's `OverflowPayment`. Overflow alone does not
  fail the call: the sender loses the full value and the excess is burned if the transfer commits.
  A `SELFDESTRUCT` beneficiary saturates the same way where revm wrapped it. A `CREATE` or
  `CREATE2` endowment instead wraps the new account's existing balance modulo 2^256 where revm
  failed the creation. The symbolic engine models the same behavior. The fee reward credited to
  the block beneficiary also wraps modulo 2^256, where revm left the balance unchanged when the
  credit overflowed: a coinbase that holds `type(uint256).max - 1` and receives a 21,000-gas
  transaction's 1 gwei tip holds 20,999,999,999,998 wei on evm2 and stays at `max - 1` on revm.
- **Arbitrary storage warmth**: with `vm.setArbitraryStorage`, the revm inspector warmed slots
  before `SLOAD`. evm2 leaves otherwise-cold slots cold until the opcode accesses them, costing
  2,000 more gas per cold read on Berlin and later.
- **Fork warmth**: warmth resets between transactions instead of leaking from `setUp` through
  revm's retained fork journals. Within a transaction, forks retain their own warmth and persistent
  accounts carry warmth across switches. Isolated calls are separate transactions; an isolated
  call that switches forks can replace the outer transaction's warmth with its own. Transient
  storage follows the same lifetime, so it no longer leaks from `setUp` into a test through a fork.
  See [`ForkSwitch.t.sol`](../../testdata/default/cheats/ForkSwitch.t.sol).
- **`vm.expectRevert` on a halt**: evm2 consumes a halted frame's gas before the cheatcodes see
  it. When `vm.expectRevert` turns a halt on `INVALID` or `RETURNDATACOPY` in a static (`view`
  or `pure`) call into a success, the cheatcodes give back the gas the call had left, as
  revm-based Foundry did, so `invalid()`, pre-0.8 `assert` and out-of-bounds reads in such calls
  stay cheap. Other halts, such as bad jumps, undefined opcodes, stack errors and out-of-gas, and
  every halt in a non-static call or create, consume all the gas forwarded to the call.
- **Monad isolated calls**: under `--network monad` with `isolate = true`, a slot that the test
  transaction warmed, for example with `vm.store`, is cold again in an isolated call, as on
  Ethereum. revm-based Foundry carried that warmth into the isolated call, so its first `SLOAD`
  of the slot cost 8,000 gas less.
- **Fork environment on re-select**: switching back to a fork restores the whole block environment
  it last ran with, including `vm.fee`, `vm.coinbase` and `vm.prevrandao` changes. revm kept only
  the block number and timestamp and restored the rest from the fork block.
- **Invariant dictionary**: campaigns no longer step every opcode, so the dictionary no longer
  collects stack values seen around calls or types storage values by the mapping keys that produced
  them. Storage, call results, logs and bytecode literals are still collected.
- **`vm.transact` cheatcode access**: accounts granted `vm.allowCheatcodes` retain access inside
  `vm.transact`; revm's fresh replay backend did not preserve those permissions.
- **Amsterdam isolation**: isolated `CREATE`s use the creator's current nonce for EIP-8037
  account-creation gas, as non-isolated creates do. revm reused the outer transaction's nonce and
  could skip that charge after the first creation.
- **`vm.setEvmVersion`**: new calls, creates and executed transactions use the requested spec;
  running frames keep theirs, unlike revm's opcode-level changes. revm also reported 6,000 more
  gas per test after `vm.setEvmVersion("amsterdam")` in `setUp`, even after switching back, because
  its stipend computation kept the EIP-2780 flag set.
- **Anvil `PrecompileFactory`**: library users must enumerate custom precompiles as
  `(Address, PrecompileId, DynPrecompile)` entries. Anvil no longer exposes `install` for customizing
  the precompile map or adding dynamic address lookup; this is an Anvil API limitation, not a
  limitation of evm2's `PrecompileProvider`.
- **Tempo blob transactions**: Anvil on Tempo rejects EIP-4844 transactions with "EIP-4844 blob
  transactions are not supported on Tempo", because Tempo's EVM has no blob transaction type.
- **Anvil empty accounts**: Anvil removes an account that a transaction touches and leaves empty, as
  EIP-161 requires. revm-based Anvil kept it in state, for example an OP Stack fee vault after a
  zero fee credit or the target of a call to an address without code. For the same transactions,
  state roots and block hashes differ from revm-based Anvil.
- **Anvil state dumps**: ordinary dumps written by this version load on revm-based Anvil. Dumps
  written with `--preserve-historical-states` do not, because they store historical-state code as
  raw bytes, which older versions cannot deserialize. Dumps also leave out zero-valued storage
  slots.
- **Fork caches**: RPC fork caches written by revm-based Foundry are reused when their block
  environment metadata matches. Tempo caches, whose metadata revm wrote as Tempo's block
  environment, and caches of blocks without a `mixHash` that revm recorded with no `prevrandao` no
  longer match, so they are discarded and refetched. This version writes account code as raw bytes,
  so older versions discard the caches it writes.
