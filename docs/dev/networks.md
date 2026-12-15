# Custom EVM integrations

Foundry supports execution families whose transaction types, hardforks, precompiles, or state differ
from Ethereum. An integration crosses Foundry, Alloy, and evm2, so it must define ownership at each
layer and preserve that contract across Forge, Cast, Anvil, Chisel, scripts, cheatcodes, and traces.

## Mental model

Compile-time support and runtime selection are separate:

- Cargo features make optional network code available in a binary. Enabling a feature does not
  activate that network.
- [`NetworkConfigs`](../../crates/evm/networks/src/lib.rs) records the runtime execution profile.
  It is populated by `foundry.toml`, CLI flags, a namespaced hardfork, or fork endpoint discovery.
- [`FoundryEvmNetwork`](../../crates/evm/core/src/evm/mod.rs) associates an Alloy `Network` with a
  [`FoundryEvmFactory`](../../crates/evm/core/src/evm/mod.rs). Tool entry points dispatch to a
  concrete implementation only after runtime selection.

`NetworkConfigs` is discovery and selection state, not an execution-policy container. The target
architecture ends its lifetime when a tool selects its concrete `FoundryEvmNetwork`. After that
dispatch, the selected types, factory, context, and narrow resolved inputs are authoritative.
Existing backend fork-position and Celo inspector configuration are named migration exceptions;
they are not precedent for new post-dispatch family checks.

An optional RPC capability probe must not become a requirement for an otherwise valid endpoint.
Before an endpoint has positively identified a custom execution family, failed optional probes
should fall back to mandatory standard RPC discovery. Once the endpoint has been identified,
subsequent identity checks can remain strict.

## Single-dispatch invariant

Each tool must resolve configuration and select an execution family exactly once, at its outermost
execution boundary:

```text
CLI, config, and RPC discovery
              |
              v
       NetworkConfigs
              |
              v
   concrete FoundryEvmNetwork dispatch
```

New code below that boundary must not receive, store, or reconstruct `NetworkConfigs`. In
particular, executors, backends, inspectors, replay helpers, nested EVM construction, and typed
runner state must not add `is_monad()`, `is_tempo()`, or equivalent family checks after the concrete
FEN has been selected. The remaining backend fork-position and Celo inspector consumers should be
removed with their complete state-lifecycle owners rather than hidden behind another generic
policy layer.

Do not disguise downstream dispatch as:

- an associated capability boolean on `FoundryEvmNetwork` or `FoundryEvmFactory`;
- a generic policy trait whose ordinary implementations are no-ops;
- a callback table selected from runtime network configuration;
- an optional custom-family context whose presence selects an algorithm;
- an execution-family enum carried alongside an already concrete FEN.

When behavior belongs to only one execution family, prefer a concrete struct or implementation for
that family. Small concrete duplication is preferable to making every generic path understand a
foreign execution lifecycle. Family-neutral data may cross the dispatch boundary only in the
narrow form required by its owner, such as a chain ID, timestamp, address list, or resolved
precompile set.

Do not confuse an Alloy `Network` with an execution family. `AnyNetwork` is useful at permissive RPC
decoding boundaries, but decoding a foreign transaction does not give an Ethereum executor that
network's execution semantics.

## Ownership boundaries

| Layer | Owns |
| --- | --- |
| Alloy `Network` | RPC transaction requests, envelopes, receipts, and response types |
| `FoundryEvmNetwork` | Association of an Alloy network with a compatible execution factory; no behavior |
| `FoundryEvmFactory` and its evm2 type family | Spec, block and transaction environments, transaction registry, results, precompiles, and network extension state |
| `FoundryTxConversion` on the evm2 type family | Conversion from native Alloy requests, signed envelopes, and RPC transactions into execution transactions |
| `FoundryExecutionHooks` on the evm2 type family | Synchronization of derived running-transaction state around Foundry's out-of-band state changes, independently of factory configuration |
| evm2 `State` | Execution-time state mutation, journaling, warmth, checkpoints, commits, and reverts |
| `ExecutionLifecycle` | Accepted state of inactive forks, persistent accounts, snapshots, and nested transactions |
| `NetworkConfigs` and hardfork types | Pre-dispatch selection, chain and endpoint inference, feature configuration, and hardfork validation |
| Foundry tools | CLI/config plumbing, one authoritative dispatch per execution entry point, and tool-specific workflows and user-visible behavior |

After dispatch, `SpecFor<FEN>` owns hardfork resolution through `ExecutionSpec`: checked
namespaced conversion, native source-chain schedules, local-fork behavior, and metadata for direct
spec overrides. Script forks follow an Ethereum source chain that is ahead of `evm_version`,
because the script simulation sets broadcast gas limits. The shared resolver accepts one typed
explicit spec and derives its reported hardfork from that same value. Tracing carries the result,
including absent metadata for an Ethereum or Optimism version override, directly into decoding.
Keep the source chain ID separate from an overridden execution chain ID when supplying historical
context.

Do not encode protocol behavior only as a chain-ID branch in a tool. Put execution semantics in the
network factory or context, selection in the network configuration layer, and tool-specific workflow
behavior in the relevant tool.

Fork creation is the boundary between a request and selected remote state. `CreateFork` contains
only the request; `MultiFork` prepares the client, block, and identity and owns them with the remote
backend. Scripts, tests, Chisel, and tracing create a pristine `Backend<FEN>` before preflight and
clone it for execution. Nonce reads, CREATE2 checks, and environments use that backend's selected
block. They do not carry a separate resolved snapshot alongside it. `EvmOpts` retains the requested
selector, so preparing `latest` does not rewrite the request.

Changing a script RPC explicitly selects another backend through the same fork manager. Exact
identity governs remote-cache reuse; each runner retains its own mutable execution state. Mutation
testing dispatches once for the campaign and shares the pristine typed backend across its baseline
and workers. Each mutation run scopes its fork registry so cheatcode-created forks are released
when the run finishes. Endpoint checks still reject resets and execution-profile changes.

## Adding an execution family

Start by writing down which parts differ from Ethereum: RPC envelopes, transaction validation,
hardfork schedule, block environment, precompiles, system calls, fee accounting, or auxiliary
state. Then implement the integration in layers.

1. Add hardfork parsing and activation rules under `crates/evm/hardforks`.
2. Add the runtime family and its configuration to `crates/evm/networks`. Define explicit selection,
   known-chain inference, endpoint metadata, compatibility with fork sources, and legacy aliases if
   required.
3. Add the concrete `FoundryEvmNetwork` and `FoundryEvmFactory` adapter under
   `crates/evm/core/src/evm/`. Implement `FoundryTxConversion` and `FoundryExecutionHooks` on the
   evm2 type family. Build the opcode tables with `edgecov::with_instrumentation`, so that
   `EDGECOV` and `CMPLOG` work, and choose one with `edgecov::select_config`, so that campaign
   timeouts and interrupts can stop a running call. A network with the base opcode table uses
   `edgecov::execution_config` instead. Add the factory to the test
   `networks_add_only_instrumentation_to_their_opcode_tables`. Keep conversions between RPC types
   and execution types at this boundary; running-state hooks must use the supplied EVM, not a
   reconstructed factory.
4. Thread the associated spec, block, transaction, halt, context, and journal types through typed
   execution code. Keep custom-family state and algorithms in concrete implementations instead of
   adding optional custom state to the generic backend. Avoid converting back to Ethereum types in
   generic paths.
5. Identify the outermost execution boundary of every affected tool. Resolve `NetworkConfigs`
   there, dispatch once to a concrete FEN, and pass only typed or narrowly resolved inputs below the
   boundary. Search Forge, Cast, Anvil, Chisel, scripting, verification, tracing, and cheatcodes for
   entry points, then verify that shared runners, executors, inspectors, backends, and replay helpers
   do not dispatch again.
6. Feature-gate optional dependencies consistently through every crate and binary that reaches the
   integration. A default build, a build with the feature, and the published release build are three
   distinct configurations.

Large integrations should be split into reviewable layers when possible: hardfork and configuration,
core execution, individual tool surfaces, then CI and documentation. Each layer should retain working
non-custom execution paths.

## Compiler targets and execution hardforks

Keep the Solidity compiler target (`evm_version`), execution family (`network`), and protocol
revision (`hardfork`) distinct. A Tempo revision uses an Osaka instruction-set baseline with
Tempo's own gas schedule, precompiles, and transaction rules; an Ethereum version name does not
identify a Tempo revision.

`vm.setEvmVersion` selects execution rules using the active network's version mappings; it does
not change the Solidity compiler target. Existing Ethereum aliases and native Tempo revision names
remain accepted. Calls and creates started after a runtime change run with the selected version's
instructions, gas schedule and precompiles, while the running frame keeps its own; configure
`hardfork = "tempo:T7"` (or the required revision) to select a revision for whole transactions.

The runtime version, including its gas parameters, and the execution config come from the selected
`FoundryEvmFactory`. Tempo's factory supplies its own gas parameters instead of Ethereum prices
derived from its instruction-set baseline.

## State lifecycle

Custom execution state is often not fully represented by ordinary account storage. For every piece
of auxiliary state, document:

- where it is initialized for local execution and remote forks;
- whether it belongs to the database, chain context, block context, transaction context, or journal;
- how it is cloned for nested EVMs and isolation mode;
- when it is committed or discarded after success, revert, or halt;
- how snapshots, `revertToState`, state dumps, and Anvil rollback restore it;
- how fork creation, selection, rolling, reset, and RPC replacement reinitialize it;
- how `vm.transact`, script simulation, calls, estimates, access lists, traces, and historical replay
  obtain the correct block and transaction context;
- which caches derive from it and how those caches are invalidated;
- where contracts can read it outside of accounts. Such a read has to set `Cheatcodes::unrepeatable`,
  or invariant checks that depend on it are skipped after it changed.

If state must survive a nested execution, implement the transfer explicitly at the factory, context,
or journal boundary. Do not rely on cloning the ordinary account database to preserve state owned by
another component. Do not add optional custom-family state to a generic context or return generic
"context update" signals when only one concrete family can use them.

Account state can include a chain-specific extension (evm2's `AccountInfo::extension`), such as
the configuration commitment of a Tempo configurable account from T14. The fork source's account
fetch policy, chosen at fork creation, decides whether the fork cache fetches it with
`eth_getAccountInfo` and stores it; Anvil carries it through state dumps, historical states, and its
`eth_getAccount` and `eth_getAccountInfo` responses. A path that rebuilds accounts from balance,
nonce, and code alone drops it.

A network upgrade can also change accounts, such as the shared zone contracts that Tempo replaces at
some hardforks. A fork that executes at a later hardfork than its block's needs those changes, which
`FoundryEvmFactory::upgrade_fork` applies when the fork is seeded and when its spec changes. They go
into the fork's accepted state, not the journal, and an earlier spec does not undo them. Anvil
applies them when it sets up its fork.

Isolated calls, `vm.executeTransaction`, and `vm.transact` run as nested transactions on their own
EVM, with network extension state derived from the running EVM.
[`ExecutionLifecycle::nested_evm`](../../crates/evm/core/src/evm/lifecycle.rs) copies the running
transaction's state into it; for an isolated call, `ExecutionLifecycle::isolated_evm` reads that
state in place instead. Their transaction context remains distinct: an isolated call belongs to its
enclosing transaction and continues its derived state
(`FoundryEvmExt::set_preserve_transaction_state`), while `executeTransaction` runs a fresh one.

Historical replay retains the RPC envelope's system classification after transaction conversion.
Replay deliberately skips system envelopes unsupported by the selected execution family without
mutating state. A family that supports protocol system envelopes implements
`FoundryEvmExt::is_protocol_transaction` and `set_protocol_replay`; only trusted historical
execution (block prefix and target replay, Anvil forced and mined replays) enables the latter,
per transaction, and pool admission never does. Test canonical execution, foreign-envelope skips,
malformed envelopes, and rollback after failed protocol prestate.

### Arc transaction execution

The `arc` feature uses `arc-evm2` for native transfers, fees and precompiles. Keep both parts of
`ArcSpecId` when selecting a historical fork: testnet activated Osaka before Zero5, so
`arc:Zero4Osaka` and `arc:Zero4` use different Ethereum rules. The precompile provider decides
which addresses start warm. Standalone execution seeds the five precompile accounts with nonce 1
and the chain's stub code. Forks read those accounts from the source instead.

Use a fork for the deployed USDC contract and its supply. Standalone Anvil does not reproduce Arc's
block executor, including its accounting writes and base fee calculation. The current evm2 handlers
reject some first-frame transfers during validation where arc-node would charge gas and revert.
Nested transfer checks also precede inspector changes to the sender or created address. Do not rely
on prank or broadcast to reproduce blocklist checks for rewritten frames.

## Tool coverage

An integration is incomplete until the supported user workflows dispatch to the same execution
family and hardfork semantics. Audit at least:

- `forge test`, coverage, fuzz replay, gas reports, and inline configuration;
- `forge script`, simulation, broadcasting, resuming, and contract creation;
- `cast call`, `cast run`, transaction decoding, tracing, and gas estimation;
- Anvil startup, mining, RPC calls, fork startup/reset/roll, snapshots, dumps, and replay;
- Chisel startup, cached sessions, and forks;
- cheatcode execution, nested EVMs, isolation mode, and network-specific cheatcode addresses;
- trace decoding, labels, verification, and contract-size or fee rules.

Unsupported combinations should fail at the selection boundary with a specific error. Ordinary
Ethereum and other enabled families must continue to use their existing path. Once a workflow has
selected a concrete FEN, helpers used by that workflow must not accept a second runtime execution
profile.

### Script recovery

The script broadcaster meets these requirements for its supported networks, within the limitations
listed in the [Forge scripting recovery contract](./scripting.md#recovery-contract). A new network
integration must also meet them.

Custom transaction fields remain owned by the selected Alloy `Network` and concrete execution
family, but `forge script` must carry their final values through durable submission and resume. A
network integration that changes transaction preparation is incomplete until it identifies every
field that can change transaction identity or semantics, preserves those fields in script recovery
state, and tests interrupted submission with that network's real envelope type.

Do not reconstruct a custom transaction from family-neutral Ethereum fields during resume. Persist
the final typed or encoded payload at the transaction boundary, including fee assets, validity
windows, sponsorship, authorization, auxiliary calls, or signer metadata required by that family.
Locally signed payloads must be recoverable without the signer; delegated signing with an ambiguous
outcome must stop rather than silently request a second signature. See the
[Forge scripting recovery contract](./scripting.md#recovery-contract) for the shared lifecycle and
failure-injection requirements.

## Tests and CI

Use a layered test plan:

1. Unit-test hardfork parsing, network selection, transaction conversion, and factory behavior.
2. Add conformance-style tests for auxiliary state across commit, revert, nested execution,
   snapshots, fork operations, and historical replay.
3. Add hermetic CLI integration tests for each supported tool. Prefer in-process nodes and local RPC
   proxies over live providers.
4. Exercise explicit selection, inferred selection, an unknown chain, and a conflicting or disabled
   family. Test optional endpoint probes independently from mandatory RPC methods.
5. Exercise the same workflow through each supported dispatch branch and verify that enabling one
   family does not change another family's execution. Add a source-boundary check when practical to
   prevent `NetworkConfigs` from being introduced into post-dispatch modules.
6. Compile the workspace without optional features, with each feature independently, and with the
   release feature set. Verify that enabling one family does not change another family's execution.
7. Add the focused library and integration suites to normal pull-request CI. Do not rely only on a
   downstream repository or a nightly flaky-test job for release-critical behavior.

Keep feature propagation synchronized across workspace manifests. CI checks that release feature
lists match.

### Tempo certificate and storage proofs

The supported trust model is **application-level verification**. An application chooses a specific
Anvil development consensus public key and deploys the
[receiver fixture](../../testdata/fixtures/TempoProofVerifier.sol) with that key. The receiver fixes
its trust anchor at deployment; submitted evidence cannot replace it. The producer's
`anvil_tempoConsensusIdentity` response can supply the public key for this configuration, but an
untrusted RPC response or a key bundled with evidence does not establish trust by itself.

Here, **attach** means assembling an off-chain `TempoProofVerifier.Evidence` value from one retained,
sealed block and passing it to `TempoProofReceiver.submit` with the expected height, account, slot
and value:

1. Read `consensus_getFinalization` at a fixed height and decode its finalization subject, vote and
   seed signatures.
2. Read the full native header with `debug_getRawHeader` at that height. Its Keccak-256 digest must
   equal the certificate payload. The receiver verifies both signatures under its configured key,
   requires a finalization subject, and checks the signed header's height and consensus context.
3. Read `eth_getProof` for the account and slot at the same height. The receiver verifies the account
   proof against the signed header's state root, then the storage proof against that account's
   storage root, and checks the expected value.

The certificate and proofs accompany the unchanged raw header. Attachment does not insert a
certificate into the header, import a block, or change the canonical chain. There is no additional
attach RPC. Mixing artifacts with incompatible header digests or trie roots must fail verification
even when each artifact is valid separately. Anyone may relay the evidence; the receiver authenticates
the configured signing key and claim rather than the transaction sender.

On Unix, the [Forge test](../../crates/forge/tests/cli/tempo_proofs.rs) verifies fresh Anvil certificates,
key rotation and account/storage proofs in Solidity, including a local two-node fork pinned to a
fixed upstream height. It deploys and updates a contract on the fork, then checks that late upstream
reads and later writes preserve the earlier certified proofs. It also writes to an upstream account
and verifies its inclusion in a later sealed partial trie while preserving its earlier exclusion.
The application submission smoke test deploys the receiver on a separate local Tempo Anvil node,
sends evidence to `submit` over HTTP, and checks the mined transaction receipt and acceptance event.
Uncached runs download pinned sources and Solc.

The receiver reuses the [verifier fixture](../../testdata/fixtures/TempoProofVerifier.sol). Its `submit`
entry point reverts on invalid evidence or a mismatched value, and emits
`ProofAccepted(digest, height, account, slot, value)` only after verification succeeds. It has no
freshness requirement, replay protection, source-chain identity check or automatic key rotation.
Repeated valid submissions may emit the same event, and historical evidence remains acceptable
under the configured key. The verifier's separate authenticated key-handoff tests do not update the
receiver's trust anchor.

Development keys are predictable, and an operator can rewind or reset Anvil and sign conflicting
histories at the same height. A valid proof therefore authenticates a claim under the chosen
development key; it does not establish unique canonical history or production consensus safety.
Applications needing those policies must define them separately before using this fixture beyond
development tests.

Fork certificates authenticate the sealed trie of cached local state, not the complete upstream
state. An uncached upstream account remains absent from an earlier sealed trie even after a later
RPC read loads it. The fork uses an explicit local development consensus identity distinct from the
upstream identity; this test does not authenticate an upstream committee handoff to that local key.

These tests exercise Solidity application acceptance, including a local HTTP transaction. They do
not make a native Tempo validator accept the Anvil block or certificate. Native consensus acceptance
would require the actual validator, DKG, committee membership and quorum; this receiver and its
attachment semantics provide no such integration. From T15, once `ValidatorConfigV2` is initialized
in the parent state, Tempo's execution also checks each boundary block's DKG outcome against it.
Anvil does not update that registry, so its rotation boundaries, and boundaries on forks of real
validator sets, fail that check when the registry is initialized.

```sh
cargo nextest run -p forge --test cli tempo_proofs
```

The opt-in [native-source fork test](../../crates/forge/tests/cli/tempo_proofs/native.rs) reads a real
Tempo testnet RPC and records its anchor height and hash separately from a later locally mined
height. It collects the certificate, raw header and account/storage proofs at that local height.
The existing Solidity verifier binds the signatures to the header digest and state root, then to
the account, slot and expected value; a wrong value must fail. Real Tempo provides the fork anchor,
while Anvil's development committee certifies the local sealed partial trie.

The test uses the epoch length from the pinned Moderato chain specification and configures Anvil
explicitly. It checks the RPC chain ID and genesis hash, verifies the anchor's native epoch, then
checks native headers on both sides of the expected epoch boundary, including their parent hash
linkage. These source-header checks validate the epoch length independently of Anvil; the genesis
hash alone does not authenticate it. The public RPC rejects `debug_chainConfig`, so this test does
not exercise Anvil's automatic epoch metadata probe. It leaves the hardfork unset and checks Anvil's
selection against `tempo_forkSchedule` at the anchor timestamp.
It only reads the upstream chain and runs on nightly CI or manual testnet dispatches, using the
public Moderato RPC when no private endpoint is configured. Run it explicitly with a Moderato
endpoint:

```sh
TEMPO_TESTNET_RPC_URL=https://rpc.moderato.tempo.xyz \
  cargo test --locked -p forge --test cli \
  tempo_proofs::native::tempo_proofs_native_fork -- --ignored --exact --nocapture
```

## Documentation and releases

User-facing selection, configuration, and workflows belong in the
[Foundry Book](https://getfoundry.sh). CLI option text belongs in the Clap definitions and is
generated into the book. Trait, context, and state invariants belong in Rustdoc next to their
implementation. Cross-crate integration guidance belongs here.

### Anvil CIP-64 compatibility

Anvil in Celo mode accepts CIP-64 (`0x7b`) envelopes and preserves `feeCurrency` in
transaction and receipt RPC responses. `eth_fillTransaction` returns a CIP-64 envelope
when a fee currency is supplied. This is a compatibility mode for local payload execution
and client integration testing: it uses native EIP-1559 fee accounting, interpreting the
numeric fee fields as native currency amounts without exchange-rate conversion. Senders
need native funds. Fee tokens are not debited, and Celo fee-hook gas and logs are not
reproduced. Local receipts use the ordinary receipt payload with the CIP-64 type byte.

This mode does not initialize Celo core contracts or provide protocol-accurate fee-currency
simulation. A signed transaction priced for a live fee currency can fail native base-fee
or balance checks. Other Anvil execution profiles reject CIP-64 submission and imported
CIP-64 block history.
