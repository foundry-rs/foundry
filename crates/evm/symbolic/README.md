# foundry-evm-symbolic

`foundry-evm-symbolic` is Foundry's native symbolic EVM executor. It powers
`forge test --symbolic` and is intended to make symbolic tests feel like normal
Forge tests: write Solidity, run Forge, get either a proof result or a concrete
counterexample that is replayed through the normal Foundry executor before it is
reported.

Most users should interact with this crate through Forge. The Rust crate is the
engine that Forge calls after it has compiled contracts, run `setUp`, selected
tests, and prepared the concrete executor backend.

## Quick Start

Symbolic tests are Solidity functions named `check*` or `prove*` in `.t.sol`
files or under the configured test directory.

```solidity
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract MathSymbolicTest is Test {
    function check_average(uint256 a, uint256 b) external pure {
        uint256 average;
        unchecked {
            average = (a + b) / 2;
        }

        // Forge should find an overflow counterexample.
        assertGe(average, a <= b ? a : b);
    }
}
```

Run it with:

```sh
forge test --symbolic --match-test check_average
```

Requirements:

- The configured solver must be available. The default solver command is `z3`.
  Install it locally with your package manager, for example `brew install z3`
  on macOS or `sudo apt-get install z3` on Ubuntu. Foundry avoids launching it
  when bounded local model search can validate a satisfiable path directly.
- `check*` and `prove*` tests are only selected when `--symbolic` is enabled
  and the contract is in a `.t.sol` file or under the configured test
  directory, so production contracts with functions such as `checkOwner` are
  not run as tests. A contract-level `symbolic.enabled = true` inline config
  selects them in any project source file.
- A reported counterexample must replay concretely before Forge prints it as a
  failure.

`--match-test` filters function names or signatures. To filter by contract, use
`--match-contract`:

```sh
forge test --symbolic --match-test check_average
forge test --symbolic --match-contract MathSymbolicTest
```

## Result Semantics

Native symbolic testing is a preview feature. Results are scoped to the
executor's current EVM model and the configured exploration bounds.

Symbolic testing works best for Solidity-level properties that fit the modeled
EVM surface: arithmetic, storage, calldata, common call/reentrancy flows,
selected cheatcodes, and bounded stateful sequences. It finds and replays
concrete witnesses when it can. When a test depends on unsupported or unmodeled
behavior, Forge reports the run as incomplete instead of treating the property
as proven. It does not model full revm behavior, arbitrary unknown fork
accounts, or cryptographic preimage/collision search.

Forge reports symbolic test outcomes as:

- `PASS`: every explored path finished without a feasible failure under the
  currently modeled semantics and configured bounds.
- `FAIL` with a counterexample: the solver found a failing model and Forge
  replayed that concrete input or invariant sequence through the normal
  executor.
- `FAIL: incomplete symbolic execution (...)`: Forge could not complete the
  search or validate a counterexample for this run. Treat this outcome as "not
  established".
- `PASS` with the warning `... is not proven: ...`: the symbolic run of an
  invariant was incomplete, and the invariant fuzz campaign, which then decides
  the status, found no failure. Treat this outcome as "not established" too.

When `--json` is enabled, each symbolic test result includes a stable
`symbolic` object in addition to the legacy test fields. The schema lives at
`crates/evm/symbolic/assets/symbolic-result.schema.json` and records the
normalized status (`pass`, `fail_counterexample`, or `incomplete`), whether
strict unbounded proof mode (`unbounded`) was active when enabled, incomplete
reason kind, effective bounds, solver identity and counters, explicit
assumptions (classified as `semantic_assumption` vs. `soundness_gap` when
unbounded or inductive mode is enabled), call-trace location metadata,
replay status, and counterexample payload when one exists. The payload holds a
single call, so it is `null` for a failing invariant, whose call sequence is in
`invariant_failures`, or in `invariant_handler_failures` if a handler assertion
failed, and in the artifact.

### Unbounded Proof Mode (`--symbolic-unbounded`)

By default, `forge test --symbolic` can report `PASS` within configured scope
bounds such as `symbolic.loop`, fixed dynamic ABI input lengths,
`symbolic.invariant_depth`, or `symbolic.symbolic_call_targets = true`
empty-account fallbacks. Pass `--symbolic-unbounded` (or set
`symbolic.unbounded = true` / `FOUNDRY_SYMBOLIC_UNBOUNDED=true` / inline
`forge-config: default.symbolic.unbounded = true`) to fail closed instead:

- Any feasible loop back-edge that exceeds `symbolic.loop` defers `Incomplete`
  instead of silently pruning the path.
- Any dynamic ABI parameter (`bytes`, `string`, `T[]`) or unsized
  `svm.createBytes` / `svm.createString` / `svm.createCalldata` helper whose
  length is eagerly bounded to fixed sizes defers `Incomplete`.
- Any symbolic external `CALL` or code query (`EXTCODESIZE`, `EXTCODEHASH`,
  `EXTCODECOPY`) that can reach an unknown target outside known deployed
  contracts and active precompiles defers `Incomplete` instead of modeling the
  unknown target as an empty no-code account (even when
  `symbolic_call_targets = true`, for an unsplit prank target, or after
  `vm.deal` / `vm.setNonce` aliases a symbolic address without installing code
  via `CREATE`/`CREATE2`/`vm.deployCode`/`vm.etch`).
- Bounded `invariant_depth` stateful runs report `Incomplete` instead of `PASS`
  when no counterexample is found within the configured sequence depth.
- Fork-backed `storage_layout = "zero_init"` reads and symbolic account queries
  report `Incomplete` instead of assuming unloaded on-chain state is empty.

Counterexamples found on explored paths still replay concretely and fail
normally. In JSON output, `symbolic.unbounded` and `symbolic.bounds.unbounded`
are `true`, and `symbolic.assumptions`
lists only the active semantic assumptions (Keccak/hash collision and preimage
resistance, `< 2^64` storage-offset non-aliasing, unmodeled gas, the
`fixed_block_env` assumption when `--symbolic-inductive-k` is at least `2`, the
explicit `memory_limit` assumption when `--symbolic-unbounded-abi` is also active —
checking all memory-limit halts reachable while every unbounded dynamic ABI
input stays within `L = memory_limit / 16` bytes, or `(memory_limit / 16) / 32`
elements for word-indexed arrays, and excluding only memory-limit halts that
require an unbounded dynamic input longer than `L` bytes — and explicit
`zero_init` when configured on non-fork state) without bounded-exploration
soundness gaps.

When Forge materializes a replay candidate, `symbolic.artifact` points to a
durable replay artifact written under the configured cache path. The artifact
schema lives at
`crates/evm/symbolic/assets/symbolic-counterexample.schema.json` and records
the replay status, bounds, assumptions, solver metadata, optional trace
reference, and concrete call data needed by downstream minimizers and exporters.

Symbolic execution can also seed coverage-guided fuzzing by concretizing
fuzz-test inputs into the configured `fuzz.corpus_dir`:

```sh
forge test --symbolic-seed-corpus --fuzz-corpus-dir fuzz_corpus
```

Forge symbolically executes matching fuzz tests, reuses their normal corpus
layout, and writes a concrete input as a seed for this and later fuzz runs. The
input is one that fails the test if there is one. The fuzz run then starts with
it and reports the failure.

Symbolic execution can import the same Foundry fuzz corpus as path-priority
hints for fuzz tests:

```sh
forge test --symbolic-use-fuzz-corpus --fuzz-corpus-dir fuzz_corpus
```

Imported corpus entries are bounded by `symbolic.corpus_seed_limit` and only
guide branch order; they do not prune feasible symbolic paths. JSON output
records the per-test corpus directory, import counts, and seed files that
matched a symbolic calldata variant under `symbolic.corpus_seeds.used`.

Fuzzing can also record branch frontier artifacts for later targeted symbolic
follow-up:

```sh
forge test --match-test test_hard_branch --fuzz-frontier-dir fuzz_frontiers
```

Invariant campaigns can capture the same EVM-level comparisons together with
the concrete transaction prefix that reached each stateful site:

```sh
forge fuzz run --match-test invariant_ \
  --runs 1000 \
  --depth 500 \
  --frontier-dir fuzz_frontiers
```

For example, a fuzz run may pass after reaching `feeMultiplier == 100` at a
`feeMultiplier < 100` guard; the frontier gives symbolic execution the replay
calldata and comparison site needed to solve the adjacent missed branch.

Forge writes one bounded artifact per stateless fuzz test at
`<fuzz_frontier_dir>/<contract>/<test>/branch-frontiers.json`. Stateful artifacts
use a collision-free v2 namespace under
`<fuzz_frontier_dir>/v2/<contract>-<artifact-hash>/<execution-profile>/<execution-pass>`;
merged boolean campaigns add `shared/branch-frontiers.json`, while isolated
boolean and optimization campaigns add `isolated/<test>/branch-frontiers.json`.
Stateless artifacts use schema `foundry:fuzz.branch-frontiers@v1`. Invariant
artifacts use `foundry:fuzz.branch-frontiers@v2`, storing concrete sequences
once in a top-level `sequences` array and referencing them by `sequence_index`
to avoid repeating long transaction prefixes. Both record the test signature,
configured record limit, and a `frontiers` array. Each frontier contains:

- a stable record index (`id`) within the artifact
- the concrete call sequence, directly or by `sequence_index`, and the index of
  the call whose prefix reached the site
- the EVM comparison site (`address`, `pc`, `opcode`, `opcode_name`)
- concrete operands (`lhs`, `rhs`), the comparison result, and an
  `operand_delta` priority score interpreted according to opcode signedness

Stateless records additionally contain fuzz replay metadata (`seed`, `run`,
`worker`) when available and `new_coverage` when edge coverage is collected.

Frontier capture is opt-in and bounded by `fuzz.frontier_limit` or
`invariant.frontier_limit` (both default to 256). It reuses the fuzzer's
comparison-operand inspector and does not store traces. Parallel invariant
campaigns capture on worker 0 only. The recorder keeps the first distinct
site/result pairs up to the record limit, replaces them with closer operands,
and prefers the shorter sequence when distances tie. The limit bounds records,
not bytes; retained sequence storage can scale with the limit and campaign
depth. Campaigns using `invariant.call_override` do not write frontier artifacts
because the artifact does not encode randomized inner calls.

Symbolic execution can consume those artifacts to solve the opposite side of
captured comparisons and write replay-confirmed inputs into the fuzz corpus:

```sh
forge test --match-test test_hard_branch \
  --fuzz-frontier-dir fuzz_frontiers \
  --fuzz-corpus-dir fuzz_corpus \
  --symbolic-use-fuzz-frontiers
```

Forge imports up to `symbolic.frontier_limit` records (default 256), replays the
recorded one-call seed as a path-priority hint, constrains symbolic execution to
flip the captured comparison result, and persists only candidates that replay
with the expected concrete outcome. The test fails with the first of them that
fails it.
For an invariant campaign, point the follow-up run at both the captured
frontiers and an invariant corpus directory:

```sh
forge test --match-test invariant_ \
  --invariant-frontier-dir fuzz_frontiers \
  --invariant-corpus-dir fuzz_corpus \
  --symbolic-use-fuzz-frontiers \
  --symbolic-timeout 1
```

Forge replays each recorded prefix into a fresh EVM, symbolically solves only
the call that reached the retained comparison, and writes a branch candidate
only when concrete replay observes the opposite result at that exact comparison
site. Every accepted input produced by that solve is also replayed against each
remaining invariant predicate and the suite hook, and exact failures are
reported only at checkpoints where the concrete campaign would evaluate them;
other candidates remain corpus seeds. `afterInvariant` failures are reported
only at a terminal depth allowed by the configured depth mode. This uses the
existing solver results; it does not issue additional symbolic queries.
Reverting candidates are retained only when they contain an assertion failure
or the invariant suite enables `fail_on_revert`. Target calls carrying nonzero
value are currently skipped because symbolic root calls do not yet apply the
corresponding balance transfer. Replay the resulting corpus to check every
persisted sequence deterministically:

```sh
forge fuzz replay --match-test invariant_ --corpus-dir fuzz_corpus
```

Pass `--symbolic-check-invariant-frontiers` to enable invariant frontier seeding
and first check whether one symbolic invocation of each selected target can
break a suite predicate from its replayed
concrete prefix. Without `afterInvariant`, each invariant function is checked
independently from the same post-call symbolic state. Forge uses the concrete
campaign semantics: assertions and reverts indicate failure, while a Solidity
`bool` return value is ignored. With `afterInvariant`, the property attempt uses
the current campaign anchor and its hook.

Property checking catches correlated inputs that violate an invariant even when
flipping the recorded comparison is harmless. Forge persists only a one-call
symbolic suffix with no symbolic initial-storage assignments that replays
concretely through the full prefix and fails the exact predicate. Unsupported or
bounded predicates do not discard candidates already found, but an empty search
does not prove the suite safe. Forge performs comparison flipping after the
property search regardless of whether that search found a candidate, and does
not symbolize or repair earlier calls in the recorded prefix.
Configured symbolic limits apply separately to the property attempt and
comparison-flipping pass for each imported frontier.

This is an explicit follow-up to a concrete campaign, not automatic symbolic
work in every fuzz run. A short solver timeout keeps iteration bounded; increase
it for frontiers that report incomplete. Use frontier IDs, PCs, selectors, or a
lower `symbolic.frontier_limit` when only selected sites should consume solver
time. Frontier capture currently covers direct EVM comparison opcodes; branch
conditions compiled into arithmetic followed by `JUMPI` are not targeted yet.

To focus solver time on specific captured sites, pass frontier artifact IDs,
comparison PCs, or calldata selectors:

```sh
forge test --match-test test_hard_branch \
  --fuzz-frontier-dir fuzz_frontiers \
  --fuzz-corpus-dir fuzz_corpus \
  --symbolic-use-fuzz-frontiers \
  --symbolic-frontier-ids 3,7 \
  --symbolic-frontier-pcs 128,412 \
  --symbolic-frontier-selectors 0x12345678
```

`symbolic.frontier_ids`, `symbolic.frontier_pcs`, and
`symbolic.frontier_selectors` default to `[]`, meaning any value for that
dimension. Non-empty filters compose conjunctively, so the example imports only
records matching one of the requested IDs, one of the requested PCs, and one of
the requested selectors. Stateless imports keep artifact order. Automatic
stateful imports represent distinct recorded sequence/call contexts within each
priority tier before revisiting other comparisons from the same contexts, while
sampling across call depths. Records at sites whose two outcomes are both
retained in the bounded artifact remain lower priority rather than being
discarded; one deep such record is reserved when possible, and they fill
otherwise unused solver budget. Explicit frontier filters use the matching
records directly. Forge imports up to `symbolic.frontier_limit` matching records
and warns if a requested stateless target cannot be imported.

> **Hash-model caveat:** `PASS` also assumes collision and preimage resistance
> for symbolic `KECCAK256` and hash-like precompile terms. The executor may use
> equal symbolic hashes to infer equal symbolic preimages or lengths in modeled
> cases, and it does not search for Keccak collisions or adversarial preimages.
> Only symbolic SHA256 and RIPEMD160 outputs imply equal inputs when equal;
> other precompile outputs, such as modexp, BLAKE2f, and ecrecover, may collide.
> Concrete counterexamples are still replayed before they are reported.

Symbolic exploration is bounded by configuration, including
`symbolic.max_depth`, `symbolic.max_paths`, `symbolic.max_solver_queries`,
dynamic calldata length settings, and `symbolic.invariant_depth`. These bounds
also limit memory use: expressions can grow with every opcode of a path, so a
run with a much larger `symbolic.max_depth` can take several gigabytes, most of
them in the solver.

`Incomplete` can occur when exploration reaches a configured bound, the solver
times out or returns `unknown`, a test uses unsupported EVM or cheatcode
semantics, a backend error occurs, or a solver model does not replay concretely.
Once the solver leaves a branch undecided, the test can only fail or end
incomplete, so the rest of its search for counterexamples, including other
queries of that branch check, is bounded by one more `symbolic.timeout`. The
same holds once a path reaches `symbolic.max_depth` or needs something that is
not modeled: only that path is dropped.
When a solver candidate does not replay, it can still be shown as a diagnostic
legacy top-level `counterexample`; treat it as confirmed only when
`symbolic.status` is `fail_counterexample` and `symbolic.replay.status` is
`confirmed`.

Current modeling notes:

- Unsupported opcodes, world-state behavior, or cheatcode forms are reported as
  incomplete results with an explanatory reason.
- Symbolic `KECCAK256` supports common Solidity storage patterns; arbitrary
  symbolic hashing may require heuristics and can make a run incomplete.
- From Amsterdam onward each ether transfer between two accounts emits a
  `Transfer` log (EIP-7708), which `forge equivalence`, `vm.expectEmit`, and
  `vm.recordLogs`, unless its filter excludes the log, observe. A transfer of no
  ether emits none, so where a test observes the log, a call, create, or
  self-destruct that may move no ether forks. As in Forge, a mocked call moves
  ether without a log.
- `SELFDESTRUCT` follows the active fork. Before Cancun it deletes the account;
  from Cancun onward it only deletes contracts created in the same top-level
  symbolic transaction, which from Amsterdam onward keep the ether that they
  still hold (EIP-8246), otherwise it transfers balance and halts while
  preserving code and storage. Cancun beneficiaries must resolve to concrete
  addresses; unresolved symbolic beneficiaries report incomplete, except in
  `forge equivalence`.
- With call isolation (`isolate`, on by default), a `CALL`, `CREATE` (not
  `CREATE2`), or `vm.deployCode` made by the test, a handler, or an invariant
  predicate runs as its own transaction, as in concrete Forge: it starts with
  empty transient storage, the caller's transient storage and block hashes are
  restored after it (the hashes unless the call restored a snapshot), and a
  `CALL` increments the nonce of the caller (the
  pranked sender under a prank) even when it fails. Its base fee is zero unless
  `vm.fee` set one. Cheatcode, console, and `vm.mockCall` calls are not isolated.
  A hash that `vm.setBlockhash` sets anywhere else outlives handler calls, and
  reverts of calls that restored no snapshot.
- As in concrete Forge, a new contract starts with empty storage, except for
  slots that the transaction creating it wrote before. With isolation, a value
  the test sets with `vm.store` is therefore gone once a `CREATE`,
  `vm.deployCode`, or call of the test creates the contract at that address, but
  stays after a `CREATE2` by the test itself. Forge also keeps older slots that
  the creating transaction loaded before, with `vm.load`, a `vm.store` that was
  reverted, or code that was at the address; the creation then reports
  incomplete. So does a `CREATE2` whose symbolic address may equal one with
  storage that the contract would keep, a creation at an address whose arbitrary
  storage an earlier transaction read, and an isolated call that creates a
  contract again at an address with storage where the transaction of its caller
  had created one.
- Counterexamples are shown only after successful concrete replay.

### Checked XOR specialization

Before launching an SMT solver, the executor can solve affine systems of 256-bit
EVM `XOR` and `NOT` equalities using Gaussian elimination. It also detects when
those equalities contradict an asserted disequality. Other word expressions,
including masked values, are treated as opaque terms without assuming they are
independent.
The recognizer recovers equality boundaries compiled through constant addition
or subtraction using wrapping EVM arithmetic; addition inside an XOR remains
opaque because of carries.

Every specialist answer is checked against the original query. A candidate model
must satisfy all original constraints, including predicates outside the affine
system, and counterexamples still require concrete replay. An unsatisfiable
answer carries a selection of asserted equalities; a separate checker XORs their
original terms to verify a contradiction or an equality forbidden by an asserted
disequality. The checker does not trust the elimination rows. These checks are
implemented in Rust; they are not a formally verified proof-checking toolchain.

The specialist handles at most 256 relations and 256 opaque terms, with bounded
expression traversal. Exceeding a limit, an unsupported query, or a failed check
falls through to the existing solver pipeline. This applies the workload-specific,
checked-result approach from
[The Case for Automated Hyperspecialization: Evidence from SAT](https://arxiv.org/abs/2609.14836v1)
to one EVM query family; it does not change the configured exploration bounds or
the meaning of `PASS`.

### Full-precision `mulDiv`

The 512-bit `mulDiv` of Uniswap `FullMath`, OpenZeppelin `Math`, and solady
`FixedPointMathLib` divides through a Newton inverse that SMT solvers cannot
decide. Before querying the solver, the normalizer recognizes three exact shapes:

- the high word `mulmod(a, b, not(0)) - a * b - lt(mulmod(..), a * b)`, in both
  the v4/OpenZeppelin and solady arrangements, becomes the high word of the
  512-bit product `a * b`;
- the full quotient, built from `mulmod(a, b, d)`, the lowest set bit of `d`,
  and at least six Newton steps over the `(3 * d) ^ 2` seed, becomes
  `floor(a * b / d)` computed over 512 bits and truncated to a word, once the
  library's `d > high(a * b)` check or the range of `d` shows `d != 0`. For a
  constant `d` other than a power of two, the same value is recognized in the
  form the Newton steps fold to;
- the shift quotient `(high(a * b) << (256 - n)) | ((a * b) >> n)`, the form
  the steps fold to for `d = 2**n`, becomes `floor(a * b / 2**n)` for a
  constant `n` below 256.

Recognition is structural: every operand must bind the same `a`, `b`, and `d`
or `n`, where a product by a constant power of two may be written as a shift,
and any other shape, such as fewer Newton steps, is left unchanged. For any
nonzero `d` the algorithm computes `floor(a * b / d)` modulo `2**256`, and the
library's check states that the quotient fits a word.
The rounding-up variants, such as `mulDivRoundingUp` and `fullMulDivUp`, add one
on a nonzero `mulmod(a, b, d)`, which construction folds to zero when `d` is
`a` or `b`. Two guards around these libraries are also rewritten exactly:
solady's fast-path check `iszero(mul(or(iszero(x), eq(div(x * y, x), y)), d))`
becomes `high(x * y) != 0 || d == 0`, or `high(x * y) != 0` for a power-of-two
`d`, which construction writes as a shift, and an overflow check that a quotient
plus a constant is zero becomes a comparison of the quotient itself, where
`n / d == MAX` holds only for `d == 1` and `n == MAX`. The high word of a
product that another constraint keeps from wrapping, such as solc's checked
multiplication or Solmate's `y == 0 || x <= MAX / y`, is zero. The replacement
terms are emitted to SMT as 512-bit bit-vector arithmetic. Local order rules
prove that the quotient is monotone in its factors when the larger quotient fits
a word, that `floor(a * b / d) * d <= a * b`, and that full products ordered
this way order their high words, and their low words when the high words are
equal or the products are equal. A quotient fits a word when the path states
the library's check, or when `a * b` cannot wrap by the ranges of its factors
or by a guard on the path such as solc's checked multiplication or
`x <= n / y`. They also use the Euclidean relation
`a * b == q * d + mulmod(a, b, d)` with `mulmod(a, b, d) < d`. When the path
asserts a zero remainder, a quotient `q` that fits a word is also the ceiling;
when it asserts a nonzero one, `q + 1` is at most the ceiling. A `q + 1` that
fits and does not wrap is at least the ceiling, so `a * b <= (q + 1) * d` for
`d != 0`. This makes the rounding-up variants monotone and bounds
`ceil(a * b / d) * d` below by `a * b`. A path where `q + 1` wraps is
infeasible when a product at least as large, with the same divisor, has a zero
remainder and a quotient that fits a word. A quotient whose path shows
`high(a * b) < d` is not truncated, so a zero check of it is decided as
`high(a * b) == 0 && a * b < d`. Models are still validated against the
original bytecode terms and counterexamples are still replayed. Other
properties of these terms go to the solver and can time out.

### Loop-exit merging

A loop whose condition depends on a symbolic value forks once per feasible
iteration count, and a few such loops in a row, such as the digit loops of a
decimal conversion, can exceed `symbolic.max_paths`. When a stateless test or
equivalence check exceeds the path limit after reaching a symbolic `JUMPI` that
controls a pure loop, it runs once more with the exits of such loops merged. A
loop is pure when every instruction that can reach its `JUMPI` again only
computes on the stack (arithmetic, comparisons, bitwise and shift operations,
`DUP`, `SWAP`, `POP`, and constant environment reads) or jumps to a pushed
destination.

The second pass explores a pure loop as one region. It runs each branch under
its condition, gives the paths that leave the loop elsewhere, such as a revert
inside the body, back to the worklist as ordinary paths charged to the path
budget, and joins the paths that reach the loop exit into one path. Each stack
word of the joined path selects the word of each joined path by its branch
conditions, and the path is constrained to the disjunction of those conditions,
so every model of the joined path is a model of exactly one of the forked paths
with the same stack. Within a region, a word that a step adds a constant to,
subtracts a constant from, or divides by a constant is folded into the constant
of its operand, `(a - c1) - c2` into `a - (c1 + c2)` and `(a / c1) / c2` into
`a / (c1 * c2)`, or into zero when the product does not fit a word, so the words
of a joined path do not nest once per iteration. A region gives up when a step
would add a constraint, create a symbol, fork, or touch memory, storage, or
another account, when it exceeds its step or path count or the total size of
the paths its branch checks take, or when only the solver could decide one of
its branches; that loop then forks as usual. The last bound keeps a region to
seconds, since each check takes the whole path, which grows with every
iteration.

The second pass is skipped when `symbolic.loop` is set and for invariant runs.
In stateless tests, like the search that remains after the solver leaves a
branch undecided, it is bounded by one more `symbolic.timeout`, or by what is
left of that timeout when the first pass already started it; in equivalence
checks, both passes share the configured timeout. Its result replaces the first
one only when it proves the property or finds a counterexample candidate (which
is replayed as usual, so an unreplayable equivalence candidate reports its
replay failure); otherwise, including when it times out, the path-limit result
is reported. Both passes share `symbolic.max_solver_queries`, and the metrics
count the paths and solver work of both. Properties over the merged values
themselves can still be hard for the solver.

### Unbounded loop verification

Loops with symbolic trip counts can be proven for arbitrary iteration counts
without setting `symbolic.loop` in two ways:

1. **Inductive loop invariants (`vm.loopInvariant(bool)` / `svm.loopInvariant(bool)`):**
   Place `vm.loopInvariant(cond)` (or `svm.loopInvariant(cond)` at the
   compatibility address) at the loop header or top of the loop body:

   ```solidity
   function check_sum(uint256 n) external pure {
       uint256 x = 0;
       for (uint256 i = 0; i < n; i++) {
           vm.loopInvariant(i <= n && x == 2 * i);
           x += 2;
       }
       assert(x == 2 * n);
   }
   ```

   In concrete `forge test` execution (and counterexample replay),
   `vm.loopInvariant(cond)` asserts that `cond` holds. In symbolic execution,
   hitting `loopInvariant(cond)` inside a statically analyzable loop runs a
   sound base-case and inductive-step proof:
   - **Base case:** checks that `cond` holds on entry; a violation produces a
     counterexample candidate.
   - **Mod-set analysis and fixpoint havoc:** analyzes the enclosing loop CFG
     to find all modified stack slots, concrete memory ranges, concrete storage
     slots, and transient storage slots. Symbolic-key storage writes
     conservatively havoc the entire storage overlay of the written account
     while preserving functional consistency across reads. Unsupported effects
     such as external `CALL`, `CREATE`, `LOG`, `SELFDESTRUCT`, dynamic jump
     targets, or symbolic-offset memory writes fail closed as `Incomplete`.
   - **Inductive step:** starting from the havoc'd header state with unmodified
     state and pre-loop path constraints preserved, assumes `cond` holds,
     steps one full iteration, checks that every back-edge to `loopInvariant`
     entails `cond` (reporting `Incomplete` if the invariant is not inductive),
     checks assertions in the loop body (including non-fatal assertions when
     `assertions_revert = false`), and pushes every loop-exit state onto
     the worklist to verify the rest of the function. Note: loops compiled with
     `via-IR` + optimizer currently fail closed as `Incomplete` for
     `loopInvariant` when the optimized control-flow or stack layout does not
     fit the static abstract-stack loop CFG analysis.

2. **Automatic CHC proving for simple unbounded loops (Z3 Spacer):**
   When a stateless test without `symbolic.loop` exhausts `max_paths` or
   `max_depth` on a pure-stack arithmetic loop and loop-exit merging does not
   decide it, the executor runs a Constrained Horn Clause (`(set-logic HORN)`)
   pass via Z3 Spacer. It extracts the loop's initial state, single-iteration
   transition relation, and in-loop/post-loop failure conditions over exact
   256-bit integer semantics (eliding `mod 2^256` only where explicit guards in
   the same clause prove no wraparound), and accepts the proof only when Spacer
   synthesizes an inductive invariant (`sat`) and a non-reverting path exists.
   Unsupported operations, timeouts, or `unsat` responses fail closed and keep
   the original result.

## Writing Symbolic Tests

Stateless symbolic tests use ordinary ABI parameters. The executor creates
symbolic calldata from the function ABI and explores feasible EVM paths.

Storage hooks can maintain revert-aware ghost state for raw storage accesses.
Register a callback during `setUp` for each target and access kind:

```solidity
function setUp() public {
    vm.registerSloadHook(address(vault), this.onLoad.selector);
    vm.registerSstoreHook(address(vault), this.onStore.selector);
}

function onLoad(address account, bytes32 slot, bytes32 value) external {
    require(msg.sender == address(vm), "only storage hook");
    // Update ghost state from the observed load.
}

function onStore(
    address account,
    bytes32 slot,
    bytes32 oldValue,
    bytes32 newValue
) external {
    require(msg.sender == address(vm), "only storage hook");
    // Update ghost state from the observed write.
}
```

Concrete and symbolic execution use the same callback contract. Re-registering
an access kind replaces its callback for that target. A callback that fails
reverts the frame that made the access with the callback's return data, so a
failed assertion in it counts as it does in any other nested call. If it fails
with a cheatcode error whose message depends on symbolic data, such as that of a
`vm.expectRevert` that symbolic revert data does not match, the run reports
incomplete unless it finds a counterexample. Registration and other cheatcode
effects, such as `vm.warp`, survive EVM reverts, while
callback state follows the enclosing EVM context and rolls back with it. Hooks
use the effective storage account, so a `delegatecall` is attributed to the
caller's storage context. Hooks are suppressed throughout the callback's call
subtree. Callback execution is hidden from mocks, expectations, recorded logs,
and storage-access recording, while its EVM state writes and hook registrations
are retained. Callbacks do not inherit staticness, so they can update ghost state
for storage reads beneath `STATICCALL`; the observed target remains subject to
normal static-call restrictions. The slot is the computed effective slot;
mapping roots and decoded keys are not included. Callbacks are ordinary external
functions, so they must authenticate `msg.sender` as `address(vm)` before
updating ghost state. Registered callback selectors are excluded from default
invariant targets, but explicit selector configuration can still target them.
The callback runs as an ordinary call frame, so it consumes one of the 1024
protocol call-depth slots; a storage access at the maximum legal call depth
that would otherwise succeed can have its callback rejected as too deep, which
propagates as a failure of the storage operation. Invariant functions and
`afterInvariant` commit nothing, so hooks that they register end with them.

Aggregate ghosts such as `ghost = ghost - oldValue + newValue` require an
initialization model consistent with the ghost's starting value. Use
`symbolic.storage_layout = "zero_init"` when the ghost starts from zero and
unwritten symbolic mapping entries should be zero. With the default `solidity`
layout, a previously unwritten symbolic key has an unknown base value, so the
ghost must already account for that value. Known nonzero setup state must
likewise be included in the initial ghost. These raw hooks cannot distinguish
one mapping family from another without mapping-root provenance.

### Mapping SSTORE hooks and ERC20 accounting

`registerMappingSstoreHook` can maintain a ghost aggregate for one mapping root without reacting
to unrelated storage. For an ERC20 whose `balances` mapping is at slot zero:

```solidity
function setUp() public {
    token = new Token();
    vm.registerMappingSstoreHook(address(token), bytes32(0), this.onBalanceWrite.selector);
}

function onBalanceWrite(
    address account,
    bytes32,
    bytes32 root,
    bytes32[] calldata keys,
    bytes32 oldValue,
    bytes32 newValue
) external {
    require(msg.sender == address(vm) && account == address(token));
    require(root == bytes32(0) && keys.length == 1);
    ghostSupply = ghostSupply - uint256(oldValue) + uint256(newValue);
}
```

With `symbolic.storage_layout = "zero_init"`, initialize `ghostSupply` to zero and assert it equals
`totalSupply` after symbolic mint, transfer, and burn operations. Allowance writes use a different
root and do not affect the ghost. Both target writes and callback ghost updates roll back when the
enclosing operation reverts. Mapping hooks require complete, exact 64-byte Keccak chains computed
after the latest mapping-hook registration for that target in the current top-level execution.
Resolution follows the complete chain to its terminal root instead of stopping at a registered
intermediate hash; offsets, incomplete provenance, hashes computed before registration, and hashes
from earlier top-level executions do not match by themselves. A slot of another form, such as a
constant that the optimizer folded, an unchecked index that starts at another entry, or an entry of a
parent slot that the caller passes, matches an entry with such a chain where storage treats both as
the same slot. Hashes computed after registration remain usable by later calls in the same top-level
execution. The contract that calls `registerMappingSstoreHook` receives the callback.

```solidity
contract RiddleTest is Test {
    function check_riddle(uint256 x) external pure {
        uint256 sender = uint160(0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38);

        unchecked {
            require(x * x < sender);
        }

        require(x > sender);
        require(x & 0x800 != 0);
        require(x & 0x10000 == 0);

        assert(false);
    }
}
```

In this style:

- `require(...)` prunes paths when the condition is false.
- `vm.assume(...)` also prunes paths. If assumptions reject every path, Forge
  reports an incomplete result instead of a proof.
- `vm.skip(true)` prunes the path too. If no path succeeds or reverts and a
  feasible path skips, Forge reports the test as skipped, which is not a proof.
- `assert`, forge-std assertions, and DSTest failure signals are treated as
  properties to disprove.
- With `legacy_assertions = true`, a path also fails if the test contract's
  `failed()` returns true. Like Forge, the call sees the initial block environment
  and only the test contract and cheatcode account. Unchanged slots read as zero.
  Reverts and short returns do not signal failure.
  Symbolic execution reports `Incomplete` for invariants, active storage hooks,
  and expected reverts of the test itself. It also reports `Incomplete` if
  `failed()` writes storage, reads other accounts or block hashes, reads a
  potentially overridden fork environment value, or makes calls other than
  `vm.load`, `vm.assume`, `vm.skip`, `vm.bound`, and assertion cheatcodes.
- User reverts terminate the current path. If every path reverts, Forge reports
  a revert-all result instead of a proof.
- Exceptional halts, such as `INVALID`, memory accesses beyond `memory_limit`,
  or `RETURNDATACOPY` past the return data, fail the test as in concrete
  execution.
- Solidity panics other than `assert` failures (Panic 0x01), such as arithmetic
  overflow or underflow (0x11), division or modulo by zero (0x12), and
  out-of-bounds array access (0x32), are reverts too. They prune the path
  instead of failing the test. To check for overflow, compute in an `unchecked`
  block and assert the property explicitly; `unchecked` does not disable the
  division-by-zero or bounds checks.

Dynamic ABI inputs are bounded. Use `forge-config:` inline annotations or
`foundry.toml` to choose lengths.

```solidity
contract BytesSymbolicTest is Test {
    /// forge-config: default.symbolic.array_lengths = [3]
    function check_bytes(bytes memory data) external pure {
        require(data.length == 3);
        if (data[0] == 0xaa && data[1] == 0xbb && data[2] == 0xcc) {
            assert(false);
        }
    }
}
```

Dynamic leaves are traversed in deterministic ABI pre-order. Lengths resolve in
this order:

1. `symbolic.dynamic_lengths`, keyed by ABI argument name, an array element or
   struct member of it such as `values[1]` or `order.data`, or generated symbolic
   name such as `calldata_0`.
2. `symbolic.default_array_lengths` for arrays, or
   `symbolic.default_bytes_lengths` for `bytes` and `string`.
3. The legacy positional `symbolic.array_lengths`, applied to the next dynamic
   leaf that was not matched by a named or type-specific default.
4. `symbolic.default_dynamic_length`.

A pass covers only these lengths. While `symbolic.default_dynamic_length` keeps its
default of 2, Forge warns about tests whose symbolic run passed with a value that no
other setting covers. That includes `svm.createBytes(string)` and `svm.createString(string)`, which
always use this length; `svm.createBytes(uint256,string)` and
`svm.createString(uint256,string)` take another one.

Length-set config fields accept Halmos-style arrays and expand into separate
symbolic calldata shapes. For nested dynamic values, Foundry explores the cross
product implied by the selected outer lengths. Eager calldata expansion is capped
by the effective symbolic path width (`symbolic.width` / `symbolic.max_paths`).
Extra positional `array_lengths` entries are rejected as config errors.
A passing test warns about each `dynamic_lengths` key of its own annotation that
set no length, such as a misspelled parameter name.

Pending symbolic paths are explored in breadth-first order by default. Set
`symbolic.exploration_order = "dfs"` to use depth-first ordering instead. This
only changes which queued path is explored next; it does not change path limits,
solver query limits, or solver portfolio scheduling.

A symbolic `JUMPI` forks the path, except for the forward branches compilers
emit for short-circuit operators and ternaries such as `a != 0 && a <= b` or
`c ? x : y`. When both arms of such a branch only compute stack words and reach
a common `JUMPDEST` within 32 instructions each, the path continues there once,
and each of up to 8 stack words the arms disagree on selects the taken arm's
value when the branch condition holds and the fall-through arm's value
otherwise. The merge is exact, so it neither adds nor drops behaviors, but
`paths:` counts and solver statistics drop, and code that repeats such checks,
such as role lookups, stays within `max_paths`.

The arms may follow jumps to constant destinations and branches on constant
conditions, but not backward jumps while `symbolic.loop` is set. Arms that
touch memory, storage, calldata, or gas, divide, call, or branch on a symbolic
condition still fork. So does a branch whose condition is already fixed by the
path constraints, including by an earlier unsigned comparison of the same two
words or of their low bits when both fit, as `a > b` is under `a < b`; one whose
arms leave different concrete words in a stack slot, also `0` or `1`, such as a
return address or an allocation size; one whose
condition or differing words multiply two symbolic words, divide, read the
remaining gas, or pin a symbolic input to a nonzero constant, which the solver
passes decide best on separate paths; and one whose merged word would grow
beyond the size a branchless rewrite may produce, which bounds words that a loop
merges on every iteration. When a merged word later reaches an operand that
needs or benefits from a concrete value — such as a jump destination, `BLOBHASH`
index, storage key, memory offset or size, or concrete cheatcode argument — and
path constraints reduce its `Ite` arms to concrete values, the executor forks on
the selection condition so each branch executes with the concrete operand.
Before a query reaches the SMT solver, it is also normalized under each value of
the condition of its first `Ite`; one that is false under both, such as a
mismatch of words built from both arms of one merged branch, is unsatisfiable
without an SMT call.
Branches are also not merged while a branch-target search has not yet reached
its target.

`symbolic.loop` bounds loops in which a path keeps forking. A path repeats each
loop at most that many times, counting only iterations in which it forked, such
as at a `JUMPI` both of whose arms can run or at a call that may fail. A loop
with a constant number of iterations therefore runs to its end, even when it
decodes symbolic values or checks additions that cannot overflow, unless its
body branches. A recursive call counts as an iteration. A call of another
internal function does not, because a loop condition that calls one runs once
more than the loop body. Paths that would iterate further are dropped. Each of
them makes the run incomplete unless paths that parted from it after the loop's
first iteration end their call, at least one of them without reverting, and take
both arms of every branch that it ran in the loop, except those that only
revert. So a branch such as `if (i >= 2)` needs a bound that lets a path leave
the loop after it took this arm. The same holds for a branch with a constant
condition, like this one, directly behind a `for` or `while` loop if only stack
operations come before it; there, a path that skipped the loop counts too. A
branch of an internal function counts once for each place that calls it, and all
calls of a recursion that starts in the loop, or that is the loop, count for the
place that starts it. Of a merged branch, a path counts as having taken the arms
that the solver finds feasible when its call ends. Branches of contracts that
the loop calls, and those that no dropped path reaches, are not compared. So a
`PASS` says nothing about other branches behind the loop that only more
iterations take, such as one on a value in storage or one in the caller of the
function with the loop. A search that returns from a loop over a longer fixed
array is incomplete, because no path reaches the code behind the loop. A path
that goes past the bound of the same loop in iterations that do not count is not
enough either, such as one that found its element and runs through the rest of
the array.

Supported ABI shapes include:

- integers, booleans, addresses, fixed bytes, and dynamic bytes
- strings, constrained to well-formed UTF-8, as Forge generates them
- fixed and dynamic arrays
- tuples and structs, represented through ABI tuples

## Stateful Symbolic Invariants

When `--symbolic` is enabled, `invariant*` and `statefulFuzz*` functions first run
a bounded symbolic call sequence. A replayed counterexample fails the test.
Otherwise the normal invariant fuzz campaign follows and decides the status, also
when the symbolic run was incomplete.
Symbolic handler calls send no value, while the campaign sends some to payable
functions. A symbolic run with a payable target that finds no failure therefore
reports the invariant as not proven, unless `invariant.payable_value_weight` is 0 or
the function is left out with `excludeSelector`.
Compatible boolean symbolic invariants with matching symbolic configuration
(without `live`, frontier seeding, corpus/frontier directories, or `beforeTestSetup`)
share one bounded symbolic handler exploration while checking predicates in parallel
across a bounded worker pool with independent per-predicate solver and timeout budgets.
Each selected symbolic invariant still reports its own result, counterexample replay,
and concrete fallback campaign.

```solidity
contract CounterInvariant is Test {
    Counter counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    /// forge-config: default.symbolic.invariant_depth = 4
    function invariant_counterNeverFive() public view {
        assertTrue(counter.value() != 5);
    }
}
```

The checks at the end of a run are `afterInvariant` and, unless
`invariant.check_interval` is 1, the invariant itself. They apply to sequences of
`symbolic.invariant_depth` calls. With `invariant.depth_mode = "random"`, where a
run can end earlier, they also apply to shorter sequences of at least
`invariant.min_depth` calls. In the default `"fixed"` mode, shorter sequences do
not get these checks, even when `invariant.depth` is below
`symbolic.invariant_depth`.

Forge reuses its invariant target discovery for target contracts, selectors, and
senders. The symbolic executor chooses a bounded sequence from that discovered
set, generates symbolic arguments with the same ABI model used for stateless
tests, preserves symbolic world state between calls, and replays a concrete
sequence before reporting a counterexample. Forge does not call an address named
with `targetContract` whose functions it does not know, such as a proxy that only
forwards calls, a clone, or code placed with `vm.etch`. The run is then incomplete,
and `targetInterface` has to name the functions. A proxy that has a state-changing
function of its own is called only through its own functions, without a notice.
Without `targetContract`, Forge also
targets project contracts that a sequence creates or touches, so a sequence that
reaches a contract with project code that the artifact filters target and
`setUp` did not deploy makes the run
incomplete instead of passing if another call can follow. A contract that
`setUp` placed with `vm.etch` is
reached too when it sends a handler call, which any account may do without
`targetSender`, when it is the beneficiary of the block, when a handler pranks
it, or when a target that holds no ether destroys itself in its favor.
`excludeContract` keeps Forge from targeting it.

Symbolic sequences do not advance the block time or number between calls. A
property that fails only later needs a handler that calls `vm.warp` or `vm.roll`.
With `invariant.max_time_delay` or `invariant.max_block_delay`, a symbolic run
that finds no failure reports the invariant as not proven.

Without `targetSender`, Forge draws a random sender for each handler call, while
symbolic sequences use only the default sender. They then prove an invariant only
if no explored call depends on its sender. Otherwise the run is incomplete, and
`setUp` has to name the senders with `targetSender`. A handler call depends on
its sender once any of its frames reads it through `msg.sender`, `tx.origin`, or
`vm.readCallers`, or makes a `DELEGATECALL` as the sender that an active prank
may change. The use of the storage of an account without code through `vm.load`,
`vm.etch`, or `vm.mockFunction` also counts, since Forge deletes an empty account
that sends a call.
An invariant predicate or `afterInvariant` that reads `tx.origin` or calls
`vm.readCallers` counts too, since Forge can give it the origin of an earlier
handler call that left a prank active.

A call to an account with an EIP-7702 delegation runs the code of the delegate
with the address and storage of the account, as a nested call does. A delegate
that the path does not fix makes the run incomplete.

Mocks and `vm.expectCall` also apply to the call of a handler, a predicate, or
`afterInvariant` itself, and to that of a stateless test. If a precompile runs
for such a call, that path ends, and the run is incomplete unless another path
has a counterexample.

A `vm.expectRevert` that is still pending when a call of the sequence ends is
settled as in Forge. A revert or halt that meets it counts as a success without
effects, and a repeat count that is left stays pending for the next call.
Otherwise the expectation ends with the call, unless `vm.assumeNoRevert` handled
the revert. Unmet `vm.expectCall`, `vm.expectCreate`, and `vm.expectEmit`
expectations stay pending for the next call. A handler call that returns with an
unmet expectation counts as reverted, but its writes stay. One that itself ends
in `INVALID`, the failed `assert` of Solidity before 0.8, fails an assertion
unless an expectation is still pending. An unmet expectation fails the next
check of an invariant, which Forge makes after a reverted call only with
`afterInvariant` or a `check_interval` other than 1.

Within an invariant predicate or `afterInvariant`, including nested calls,
`vm.assume` is supported only when the current path constraints imply its
condition. If the assumption could reject a reachable state, symbolic execution
reports incomplete instead of restricting the property to the accepted states.
Assumptions in target handler calls continue to discard inputs normally, while a
`vm.skip(true)` there reverts the call, as in Forge's invariant campaign.

Forge drops what a check of the invariant changes, so later handler calls and
`afterInvariant` start from the state that was checked, also where
`symbolic.loop` dropped paths of the check.

A run is incomplete instead of passing when assumptions or `symbolic.loop` drop
every path of the first handler call, or every path of a check on a reached
state. It is also incomplete when they drop every path of all handler calls after
a sequence that is too short for the checks at the end of a run and still needs
them: for an `afterInvariant` hook, or because `check_interval` did not check the
invariant after its last call. Reverted handler calls count as completed.

With a `check_interval` of 1 and no `afterInvariant` hook, a handler call that
reverts or writes nothing, and leaves no cheatcode effect behind, such as a mock,
a prank, or a new timestamp, ends its sequence: every state that can follow it
also follows the same sequence without this call. With call isolation, a call of
a handler to a function of another contract that is not `view` or `pure` raises
the nonce of the handler, which counts as a write.

A target handler call that fails an assertion breaks the invariant whatever
`fail_on_revert` says, as in that campaign. This includes a call whose own frame
ends in `INVALID`, the failed `assert` of Solidity before 0.8, unless it leaves
an expectation such as `vm.expectEmit` unmet. An `INVALID` in a nested call and
any other exceptional halt are ordinary reverts, which break the invariant only
with `fail_on_revert`.

Some invariant harnesses deploy dependency contracts in `setUp`, then rely on
those dependencies having satisfiable environment state during the campaign. For
example, a lending invariant may call an ERC20 mock for balances and allowances,
or an oracle mock for a price, without exposing target functions that write
those values first. In that case the dependency storage remains the concrete
state produced by `setUp`, and symbolic execution can only explore paths
reachable from that concrete dependency state.

Use Foundry's existing `vm.setArbitraryStorage(address)` cheatcode to mark those
environment dependency contracts as symbolic storage targets:

```solidity
function setUp() public {
    loanToken = new ERC20Mock();
    collateralToken = new ERC20Mock();
    oracle = new OracleMock();

    vm.setArbitraryStorage(address(loanToken));
    vm.setArbitraryStorage(address(collateralToken));
    vm.setArbitraryStorage(address(oracle));

    targetContract(address(this));
}
```

If the harness imports a smaller Hevm interface that does not expose this
cheatcode, declare a local interface with `setArbitraryStorage(address)` and
cast it to `address(vm)`.

Keep this scoped to external dependencies that model the environment, such as
token balances, token allowances, and oracle prices. Do not blanket-mark the
invariant harness or protocol state as arbitrary; that can create unreachable
states and counterexamples that concrete replay rejects.

A test may also call the cheatcode itself. As in Forge, slots that the test wrote
before keep their values without `overwrite`, and the storage stays arbitrary
when the call that marked it reverts. Where a write left a slot at zero, a read in
a later transaction, such as the next handler call or, with `isolate`, the next
call that is not static, draws a value again. Only a `vm.store` after the cheatcode
fixes a slot at zero. Marking storage that is already arbitrary
or that the test read at a symbolic key before, or marking any storage after
`vm.cool` or `vm.coolSlot`, reports incomplete, and so does the cheatcode with
`symbolic.storage_layout = "generic"`. Forge draws no value for a slot that the
test only read before, so its later reads return an unknown value, or report
incomplete with `overwrite`.
Counterexamples that depend on `svm.enableSymbolicStorage` do not replay, so
prefer `vm.setArbitraryStorage`.

### Unbounded Inductive Invariants (`--symbolic-inductive`)

Bounded symbolic invariant proving checks sequences up to
`symbolic.invariant_depth` from concrete `setUp()`. Pass `--symbolic-inductive`
(or set `symbolic.inductive = true`) to prove stateful invariants unboundedly
over all transaction counts via 2-phase `k`-induction, with `--symbolic-inductive-k`
(or `symbolic.inductive_k`, default `1`):

```sh
forge test --symbolic --symbolic-inductive --match-test invariant_solvency
forge test --symbolic --symbolic-inductive --symbolic-inductive-k 2
```

- **Phase 1 (Base Case):** verifies `invariant` (and `afterInvariant`, when
  present) on the concrete `setUp()` state and every bounded sequence of length
  `1..k - 1`. Failures report a normal replay-confirmed `base_case`
  counterexample.
- **Phase 2 (Inductive Step):** rejects forked state (reporting `Incomplete`
  rather than assuming unloaded fork state), symbolizes mutable storage on
  discovered targets and setup-deployed contracts (including the invariant test
  contract, while preserving setup-deployed contract pointers and
  `StdInvariant`/`Test` bookkeeping slots and refining any preserved slot
  invalidated by a Phase 2 `SSTORE` or loop-invariant storage havoc),
  symbolizes non-system account ETH balances and nonces, and symbolizes mutable
  block and transaction environment fields (`block.timestamp`, `block.number`,
  `block.basefee`, `block.prevrandao`, `block.gaslimit`, `block.coinbase`,
  `block.blobbasefee`, `block.chainid`, and `tx.gasprice`). It executes the
  invariant in pre-state assumption mode (reporting `Incomplete` if no feasible
  pre-state satisfies the invariant), runs `k` symbolic transition steps across
  every discovered `(target, selector, sender)` (assuming the invariant holds at
  intermediate steps `1..k - 1`, keeping reverted transitions whose surviving
  block/env/inspector state (`vm.warp`, `vm.roll`, mocks, pranks, snapshots)
  changed while dropping top-level reverted `vm.deal`/`vm.setNonce` writes as
  concrete Forge's `replay_persistent_writes` does for failed root frames, and
  re-checking `invariant` and `afterInvariant` after step `k`). A general
  fail-closed state-delta guard
  compares every Phase 2 post-state (including reverted ones) against its
  pre-state and reports `Incomplete` whenever any un-symbolized state changed
  (such as contract creation or code modification via `CREATE`/`CREATE2`/
  `vm.deployCode`/`vm.etch`, `SELFDESTRUCT`, storage writes to accounts outside
  the inductive storage set, `block.blobhashes`, block hashes, `vm.mockCall`/
  `vm.mockFunction`, `vm.prank`/`vm.startPrank`, `vm.makePersistent`, storage
  hooks, labels, or snapshots).
- **Fixed block environment (`k >= 2`):** block environment fields are symbolic
  in the inductive pre-state, so every starting timestamp and number is covered,
  but they stay fixed across the `k` steps unless a call changes them with a
  cheatcode such as `vm.warp` or `vm.roll`. This matches concrete Forge
  invariant campaigns without `invariant.max_time_delay` or
  `invariant.max_block_delay`; a campaign that sets either one reports
  `Incomplete`. A `k >= 2` proof therefore does not cover sequences whose block
  advances between calls. JSON results list this as the `fixed_block_env`
  semantic assumption, which is not a soundness gap and does not make the result
  `Incomplete`. Expose a handler that calls `vm.warp` or `vm.roll` to cover time
  passing between calls.
- **Counterexamples & Replay:** inductive-step failures extract concrete
  pre-state storage assignments, balance/nonce/environment overrides
  (`inductive_prestate`), and transition calls, initialize those overrides in
  revm, verify that `invariant()` passes on the concrete pre-state (and any
  intermediate states for `k > 1`), run the transition calls, and confirm
  `invariant()` fails afterward. Inductive-step counterexamples are labeled
  explicitly in CLI output and via `symbolic.inductive_phase = "inductive_step"`
  in JSON and durable artifacts so users can distinguish reachable base-case
  bugs from inductive-step witnesses that either reveal a real bug or indicate
  the invariant needs strengthening (or a larger `inductive_k`).

Replay uses the storage values of the solver model at the slots observed during
symbolic execution, for single-call tests and invariant sequences alike. On
arbitrary-storage accounts, a value is used only where concrete arbitrary storage
would draw a random one, so slots fixed in `setUp` by `vm.store` or a read keep
their values. Slots keyed by symbolic calldata are replayed the same way, with or
without `overwrite`, so a slot that `setUp` fixed keeps its value there too. A
counterexample whose model needs a different value than concrete execution
provides replay-filters to `Incomplete` or `mismatch` instead of a confirmed
counterexample.

Arbitrary storage draws one value per slot and keeps it across reverts, so
symbolic reads that draw at keys resolving to the same slot read the same value.
A read only takes that value where Forge would draw it. A slot that `vm.store`
wrote stays explicit, as in Forge, even after a revert or `vm.revertToState`
drops the write, so later reads return what the restored state holds there: the
value a read that still stands saved, or else the value from before the run. A
slot with `overwrite` whose draw a revert dropped reads its value from before
the run again unless that value is zero, and a write does not keep a slot with
`overwrite` from drawing where no value is cached for it. `vm.load` draws only
for a cold zero slot, also with `overwrite`. A copy from `vm.copyStorage` draws
unless its own slot is explicit, also where its source's slot is, and saves the
draw in its source only where the source has no value cached for the slot.
Concrete runs can find a slot of a copy that an earlier call wrote to zero cold
again and draw for it, so a copy read that may find such a zero reports
incomplete unless the slot is explicit. Slots that `vm.warmSlot` warmed, and
storage that the SVM helpers make symbolic again after the run read it, read
values the model leaves free, or report incomplete for copies and storage with
`overwrite`, whose draws depend on them.
`vm.cool`, `vm.coolSlot`, and `vm.accessList` report incomplete while any
storage is arbitrary.

## Equivalence Checking

`forge equivalence` checks whether two runtime bytecodes behave the same for
every input, like `hevm equivalence`. Both codes run at one account from the
same pre-state, on shared symbolic calldata and a shared symbolic environment.
On every pair of feasible paths it compares:

- whether the call succeeded or reverted,
- the return or revert data,
- when both succeed, the emitted logs (emitter, topics and data, in order), the
  effects of their calls into unknown code, before each log and at the end, and
  the storage, balance, nonce and code of every account either code changed,
  after the transaction ends and deletes the accounts it self-destructed under
  the configured `evm_version` or `hardfork`.

```sh
forge equivalence --code-a "$(forge inspect A deployedBytecode)" \
  --code-b "$(forge inspect B deployedBytecode)"
forge equivalence --code-a-file a.hex --code-b-file b.hex --sig "transfer(address,uint256)"
```

`deployedBytecode` has zero in the place of every immutable, so these commands
compare the contracts for that one deployment. To compare them with other
immutables, pass code that has their values, such as `cast code` prints for a
deployed contract.

Empty code, which `forge inspect` prints for an interface or an abstract contract,
is rejected, and so is code that starts with `0xef01`, the prefix of an EIP-7702
delegation designator.

The model matches hevm's:

- Calldata has a symbolic length of at most `--max-calldata` bytes (default
  1024), and reads past its end are zero. `--sig` limits it to ABI-encoded calls
  of one function, and `--calldata-lengths` to fixed lengths. The `symbolic`
  settings give the lengths of `bytes`, `string` and array arguments of that
  function, as for a test. `Equivalent` comes with a warning where such an
  argument only had the default length of 2.
- Storage starts arbitrary; `--empty-storage` starts it empty, as for a freshly
  deployed contract.
- The sender, the origin, the call value (unless `--value` fixes it), the
  block number, timestamp, prevrandao, gas limit, base fee, chain ID and
  coinbase, the gas price, the balances of all accounts, and the code sizes and
  code hashes of accounts without known code are symbolic. Every account starts
  below 2^128 wei, so a larger `--value` is rejected, and one that a code creates
  may already hold ether, since anyone can pay an address in advance. The block
  number, timestamp, gas limit, base fee and chain ID are below 2^64, and the gas
  price is below 2^128. Unknown external account code sizes are bounded by the
  active fork's contract-size limit from Spurious Dragon onward (unbounded before
  Spurious Dragon). The sender and origin exclude the
  contracts' own account and precompiles: those of the hardfork and the
  configured network, and `0x100`, which is `P256VERIFY` on BSC before Osaka, as
  the chain ID is symbolic. `tx.origin` also excludes accounts with invalid
  deployed code under EIP-3607 (empty code before Prague; empty or a 23-byte
  EIP-7702 delegation designator from Prague onward).
  Foundry's harness addresses (`vm`, `svm` and Hardhat `console`) are ordinary
  unknown accounts rather than intercepted, and top-frame reverts carrying
  Foundry's `assume`/`skip` magic bytes are compared as ordinary reverts. The
  contracts run at one fixed address, so an address read from calldata can be
  their own, where each sees its own code. Their nonce starts at 1, as after a
  deployment since Spurious Dragon, and at 0 before.
- The slot number, which `SLOTNUM` reads from Amsterdam on, is symbolic too.
- Each code reads its own unconstrained `GAS`.
- `BLOCKHASH` reads an unknown hash for each of the 256 most recent complete
  blocks, the same for both codes, and zero for other block numbers. A replay
  has its own hashes, so a difference that needs certain ones makes the check
  incomplete.
- Unlike in hevm, the blob hashes and what earlier calls of the transaction left
  in transient storage are arbitrary, also with `--empty-storage`, but the same
  for both codes. Accounts that a code creates start with empty transient
  storage. A replay has no blobs and starts with empty transient storage, so a
  difference that only shows with other values is looked for last and makes the
  check incomplete. What a code leaves in transient storage is not compared,
  because the comparison ends the transaction.
- Calls into unknown code answer with fresh success flags and return data (at
  most `--max-returndata` bytes), as one fixed unknown function of the call's
  inputs: the n-th call of either code with the same target, value, calldata,
  explicit gas limit and state of all accounts gets the same answer. A
  `STATICCALL` is always abstracted. A state-changing `CALL` may re-enter, so it
  stops the check unless `--promise-no-reent` promises that it doesn't; the
  callee then gets the value if it succeeds and may send ether back. It may also
  deploy code and move ether elsewhere, so `EXTCODESIZE`, `EXTCODEHASH` and
  `BALANCE` of another account may change after the call, except that code
  present before it stays the same, that accounts the codes created lose no
  ether, and that `msg.sender` and `tx.origin` get no code, since their nonces
  are non-zero from Spurious Dragon on. A call that fails changes nothing, and
  one to an account whose `EXTCODESIZE` is zero only moves its value, unless the
  configured network has a precompile there. If the account is none of those
  precompiles, the call also succeeds with empty return data. `DELEGATECALL` and
  `CALLCODE` into unknown code stop the check.
- Stack overflow and underflow, invalid jumps and undefined opcodes end the call
  as exceptional halts, and `PUSH` data past the end of code reads as zero.
- A `CREATE` or `CREATE2` fails at an address that already has code or a nonce,
  as after an earlier deployment there. This is stricter than hevm: an account
  without known code, which hevm takes as free, may have them from the start or
  after a call into unknown code, so what each code does when its creation fails
  is compared too. The new address is a hash, so it is assumed not to be the
  contracts' own.
- `keccak256` of a region whose size may exceed the modeled bound is a symbol
  named by the whole memory, the offset and the size.

Gas is not priced, so balances only move by value transfers and
self-destructs, and code that spends more gas to do the same thing is
equivalent. Addresses that may be equal, such as two arguments, share one
balance where they are. Running out of memory gas is modeled, so a code that
runs out of gas where the other doesn't is not equivalent;
`--ignore-out-of-gas` leaves those inputs out, which compares the codes modulo
gas as hevm and the Solidity optimizer do. It also leaves out inputs on which
only a call or creation inside a code runs out of memory gas. The check admits
more memory than the gas of the replay below can pay for, so with the flag a
counterexample that runs out of gas there reports incomplete.

With that flag, inputs on which an opcode halts for another reason before memory
expands, such as a `RETURNDATACOPY` beyond the return data or a `CALL` that
sends value in a static frame, are still compared.

A callee may do less with an explicit gas limit, such as the 2300 gas of
Solidity's `transfer`, than with all of the gas left. Two calls into unknown code
that differ in it therefore get unrelated answers, and a call with such a limit
into known code, which is that of the contracts themselves, of accounts they
created and of precompiles, reports incomplete, unless the callee halts or
reverts without data as when it runs out of gas. With `--ignore-out-of-gas`, every
callee gets the gas it needs instead. A limit that a code computes from `GAS`
counts as all of the gas left, which reports incomplete before Tangerine Whistle,
where such a call may halt its caller.

A counterexample is replayed through the concrete executor with the model's
environment and pre-state—including zero-filled placeholder bytecode (or a
23-byte EIP-7702 delegation designator for `tx.origin` on Prague+) and
pre-state nonces for external accounts—and printed with both results and every
storage slot, balance, nonce and code that differs; the command then exits with
a non-zero status. Calldata, environment values and storage that the model
leaves open replay as zero. The replayed call may use more gas than the block
gas limit of the model. A model that plain execution does not reproduce, such as
one that answers calls into unknown code, depends on `GAS`, constrains
`EXTCODEHASH` of unknown non-empty code (which placeholder bytecode cannot
match), or needs `tx.origin` to differ from the sender on a path that reads
`ORIGIN`, is reported as an incomplete check, never as a counterexample.
`--json` prints the same result as JSON. `Equivalent` is scoped to the modeled
EVM surface and the configured bounds (calldata and return-data sizes, loop
iterations, depth and paths); a check that cannot finish reports an incomplete
result instead.

## Configuration

The primary configuration path is native Foundry config.

```toml
[profile.default.symbolic]
solver = "z3"
# Optional exact command. When set, this overrides `solver`.
# solver_command = "z3 -in -smt2"
# Optional solver names or commands to race in parallel. Ignored when
# `solver_command` is set. Entries with spaces/quotes/backslashes are parsed as
# argv strings, not shell snippets.
# solver_portfolio = ["yices", "z3"]
# Per SMT query and, for stateless tests, the deferred hard-arithmetic phase, all
# checks for `loop`, and the rest of a test after a query the solver left
# undecided.
# This is the overall wall-clock bound for symbolic invariant exploration.
timeout = 30
max_depth = 100000
max_paths = 1024
exploration_order = "bfs"
max_solver_queries = 10000
default_dynamic_length = 2
max_dynamic_length = 256
array_lengths = []
dynamic_lengths = {}
default_array_lengths = []
default_bytes_lengths = []
unbounded_dynamic_lengths = false
max_calldata_bytes = 4096
invariant_depth = 10
inductive = false
inductive_k = 1
use_fuzz_frontiers = false
check_invariant_frontiers = false
frontier_limit = 256
frontier_ids = []
frontier_pcs = []
frontier_selectors = []
symbolic_call_targets = false
dump_smt = false
storage_layout = "solidity"
unbounded = false
cse = false
```

The same values can be set inline with NatSpec:

```solidity
/// forge-config: default.symbolic.timeout = 120
/// forge-config: default.symbolic.array_lengths = [2]
/// forge-config: default.symbolic.dynamic_lengths = { data = [3] }
/// forge-config: default.symbolic.default_bytes_lengths = [8]
/// forge-config: default.symbolic.exploration_order = "dfs"
/// forge-config: default.symbolic.invariant_depth = 6
/// forge-config: default.symbolic.inductive = true
/// forge-config: default.symbolic.inductive_k = 2
function check_with_bounds(bytes memory data, uint256[] memory b) external {
    // ...
}
```

Common CLI and environment overrides:

```sh
forge test --symbolic
forge test --symbolic --symbolic-solver yices
forge test --symbolic --symbolic-solver cvc5
forge test --symbolic --symbolic-solver bitwuzla
forge test --symbolic --symbolic-solver-command "z3 -in -smt2"
forge test --symbolic --symbolic-solver-portfolio yices,z3
forge test --symbolic --symbolic-timeout 120
forge test --symbolic --symbolic-array-lengths 2,4
forge test --symbolic --symbolic-unbounded-abi
forge test --symbolic --symbolic-invariant-depth 6
forge test --symbolic --symbolic-inductive
forge test --symbolic --symbolic-inductive --symbolic-inductive-k 2
forge test --symbolic --symbolic-call-targets
forge test --symbolic --symbolic-dump-smt
forge test --symbolic --symbolic-unbounded
forge test --symbolic --symbolic-cse

FOUNDRY_SYMBOLIC=true forge test
FOUNDRY_SYMBOLIC_UNBOUNDED=true forge test --symbolic
FOUNDRY_SYMBOLIC_SOLVER=z3 forge test --symbolic
FOUNDRY_SYMBOLIC_SOLVER_COMMAND="z3 -in -smt2" forge test --symbolic
FOUNDRY_SYMBOLIC_SOLVER_PORTFOLIO="yices,z3" forge test --symbolic
FOUNDRY_SYMBOLIC_TIMEOUT=120 forge test --symbolic
FOUNDRY_SYMBOLIC_UNBOUNDED_ABI=true forge test --symbolic
FOUNDRY_SYMBOLIC_INDUCTIVE=true forge test --symbolic
FOUNDRY_SYMBOLIC_INDUCTIVE_K=2 forge test --symbolic-inductive
FOUNDRY_SYMBOLIC_CSE=true forge test --symbolic
```

Pass `--symbolic-unbounded-abi` (or set `symbolic.unbounded_dynamic_lengths = true`
in `foundry.toml` / inline `forge-config:`) to model top-level dynamic `bytes`,
`string`, and 1D dynamic primitive arrays (`uint256[]`, `address[]`, `bytes32[]`,
etc.) as a single symbolic-length calldata shape backed by SMT arrays (`QF_ABV`),
instead of eagerly expanding fixed concrete lengths from
`default_dynamic_length` or `array_lengths`. `symbolic.max_calldata_bytes` caps
the calldata size unless `--symbolic-unbounded` is also set, which leaves only
the 64-bit range of ABI lengths and offsets as a limit. As in the EVM, reads past
the end of calldata return zero, including reads whose offset passes `2^256`.
Explicit per-argument `dynamic_lengths`, `default_array_lengths`,
`default_bytes_lengths`, and `array_lengths` overrides still take precedence when configured. Unsupported
operations over unbounded symbolic-length slices (such as unbounded symbolic-length
`KECCAK256`) fail closed as `Incomplete` rather than truncating. When combined
with `--symbolic-unbounded`, memory-limit halts are fully checked whenever all
unbounded dynamic ABI inputs stay within `L = memory_limit / 16` bytes
(`(memory_limit / 16) / 32` elements for word-indexed arrays); only
memory-limit halts requiring an unbounded dynamic input longer than `L` bytes
are pruned under the explicit `memory_limit` semantic assumption. Counterexample
extraction prefers short witnesses when feasible and replays the materialized
ABI-encoded calldata concretely before reporting a failure. Long values shrink by
bisection.

With `--symbolic-unbounded`, `--symbolic-unbounded-abi`, or `--symbolic-cse`,
`symbolic.timeout` bounds the whole wall-clock run of a stateless test, and
counterexample minimization uses at most five seconds of what remains of it.
Without them, `symbolic.timeout` bounds single solver queries, and minimization
takes at most one more timeout.

Known solver names are `z3`, `yices`, `cvc5`, `cvc5-int`, `bitwuzla`, and
`bitwuzla-abs`. Unknown `symbolic.solver` values are
treated as z3-compatible executables and are invoked with `-in -smt2` to
preserve the old `symbolic.solver = "/path/to/z3"` behavior. Use
`symbolic.solver_command` for non-z3-compatible command lines or wrapper tools.

`symbolic.cse` (or `--symbolic-cse` / `FOUNDRY_SYMBOLIC_CSE=true`) enables
compositional symbolic execution with function summaries. When enabled, calls
(`CALL`, `STATICCALL`, `DELEGATECALL`, and `CALLCODE`) to a known concrete
contract with a concrete 4-byte selector and concrete calldata length run inline
on their first invocation and are lazily summarized on their second invocation
(within a bounded extraction timeout) from fresh formal parameters and
symbolic pre-state storage, cached by `(code_hash, selector, calldata_len,
is_static)` for the run, and instantiated at every subsequent matching call site
by substituting arguments, environment values, and call-site storage reads
(preserving storage aliasing, revert rollbacks, static-call checks, delegatecall
storage context, and registered storage hooks). Callees that are not cleanly
summarizable—such as functions that use cheatcodes, `CREATE`/`CREATE2`,
`SELFDESTRUCT`, `GAS`, external account inspection, un-summarized external
calls, or exceed summary exploration bounds—fall back cleanly to inline
symbolic execution. Because summaries represent exact bytecode transition
relations, counterexamples discovered through summaries still replay concretely
before they are reported. When summaries fire, `--json` records
`summaries_built` and `summary_hits` under `symbolic.solver.stats`.

`symbolic.integer_encoding = "auto"`, the default, races z3 on an integer
(`QF_NIA`) encoding of each query. Each word becomes an integer in `[0, 2^256)`;
wrapping operators reduce modulo `2^256`, division and remainder by zero keep
the bit-vector results, and signed operators reinterpret words. The encoding is
exact, so both queries have the same answer and models, but it covers bitwise
operators only against a constant mask or a `0`/`1` word or between words that
share no bit, and shifts only by a constant; other queries stay bit-vector.
Integer solvers decide many products and quotients that bit-blasting times out
on, and lose on most other queries.
So for a query that multiplies, divides, or takes a remainder between symbolic
words, divides or takes a remainder by a constant that is no power of two, or
uses `addmod` or `mulmod`, the integer query starts first and the
configured solver's bit-vector query shortly after; for any other query, the
integer query starts only once the bit-vector query has run for a short time
without an answer, which rescues linear queries that bit-blasting is slow on,
such as comparisons of differences of 256-bit words. The first `sat` or `unsat`
wins and cancels the other, after validating any model it returns, and an
`unsat` after an invalid integer model fails the query. The race uses `z3` from `PATH`, is skipped when `z3` is
not installed, and is ignored with `symbolic.solver_command` or
`symbolic.solver_portfolio`, which keep their own policy. The
`int_encoding_races` and `int_encoding_unsat` solver stats count raced queries
and `unsat` answers that came from the integer encoding.

`symbolic.solver_portfolio` runs solvers in configured order with staged starts:
the first entry starts immediately, the second starts shortly after if the query
is still unresolved, and later entries are treated as rescue solvers. If a solver
finishes without a decisive result and no other solver is running, the next
pending entry starts immediately. The first `sat` response wins after its model
is validated for model-producing queries. By default, `unsat` responses are used
only after all configured solvers that were needed to rule out `sat` have
finished; setting `symbolic.solver_portfolio_first_unsat = true` opts into
letting the first `unsat` win immediately, canceling any in-flight solvers and
skipping pending ones (while still failing closed if an earlier solver already
returned an invalid `sat` model). `unknown` results only win if no configured
solver returns a decisive response.
A nonempty `symbolic.solver_command` overrides both
`symbolic.solver_portfolio` and `symbolic.solver`; otherwise a nonempty
portfolio overrides `symbolic.solver`. Portfolio entries without whitespace,
quotes, or backslashes are resolved like `symbolic.solver` values. Entries with
whitespace, quotes, or backslashes are split into argv parts like
`symbolic.solver_command`; they are not executed through a shell.
For latency-sensitive local runs, start with a small portfolio such as
`["yices", "z3"]`. Broader portfolios can help on solver-diverse workloads but
can still use more CPU and be slower when one fast solver already handles most
queries. `--symbolic-dump-smt` prints each solver's configured order and launch
delay with the per-query portfolio outcomes so solver mixes can be compared
without changing execution semantics.

Security note: `symbolic.solver_command`, custom `symbolic.solver` values, and
custom or command-like `symbolic.solver_portfolio` entries execute local programs
when symbolic tests run. This also applies when these values come from inline
`forge-config:` or translated legacy `@custom:halmos` annotations. Review solver
settings before running symbolic tests from untrusted projects.
Timeouts and portfolio cancellation kill only the direct solver child process,
with a signal that it cannot catch. A wrapper command should therefore replace
itself with the solver, as in `exec z3 -in -smt2`, or tie the solver to its own
life, for example with `setpriv --pdeathsig KILL` on Linux, so that no solver
outlives the cancelled query.

Halmos-style annotations are accepted as compatibility input and translated into
the same internal config:

```solidity
/// @custom:halmos --array-lengths 2,4 --width 32
function check_legacy(bytes memory a, bytes memory b) external {
    // ...
}
```

Supported compatibility flags are:

- `--array-lengths`
- `--default-array-lengths`
- `--default-bytes-lengths`
- `--loop`
- `--width`, where, like Halmos, `0` means unlimited
- `--depth`, where, like Halmos, `0` means unlimited
- `--invariant-depth`
- `--solver-timeout`, a Foundry alias for `timeout` in seconds
- `--solver-timeout-assertion`, read as Halmos reads it: milliseconds unless it ends in `ms`,
  `s`, `m`, or `h`, rounded up to whole seconds. Like Halmos, `0` means no timeout.
- `--solver`
- `--solver-command`

Other flags, such as `--solver-timeout-branching`, are ignored. As in Halmos, the last of
repeated compatibility flags wins, also across flags that set the same option. Native
`forge-config:` values win when both native and compatibility annotations set the same symbolic
option.

An annotation ends at the next `@` tag. Until then, each comment line that starts with a flag
belongs to it:

```solidity
/// @custom:halmos --array-lengths 2,4
///                --loop 3
function check_continued(bytes memory a, bytes memory b) external {
    // ...
}
```

Unlike an unsupported flag, an unknown `symbolic` key in a `forge-config:` annotation prints a
warning.

## SVM Compatibility Helpers

The executor recognizes a Halmos-style symbolic VM helper address:

```solidity
address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

interface Svm {
    function createUint256(string calldata name) external returns (uint256);
    function createInt256(string calldata name) external returns (int256);
    function createBytes32(string calldata name) external returns (bytes32);
    function createAddress(string calldata name) external returns (address);
    function createBool(string calldata name) external returns (bool);
    function createBytes(string calldata name) external returns (bytes memory);
    function createBytes(uint256 length, string calldata name) external returns (bytes memory);
    function createString(string calldata name) external returns (string memory);
    function createString(uint256 length, string calldata name) external returns (string memory);
    function createBytes4(string calldata name) external returns (bytes4);
    function createCalldata(string calldata name) external returns (bytes memory);
    function createCalldata(string calldata name, bool includeViewAndPureFunctions) external returns (bytes memory);
    function createCalldata(string calldata filename, string calldata name) external returns (bytes memory);
    function createCalldata(string calldata filename, string calldata name, bool includeViewAndPureFunctions) external returns (bytes memory);
    function createCalldata(address target) external returns (bytes memory);
    function createCalldata(address target, bool includeViewAndPureFunctions) external returns (bytes memory);
    function enableSymbolicStorage(address target) external;
    function setArbitraryStorage(address target) external;
    function snapshotStorage(address target) external returns (uint256);
    function snapshotState() external returns (uint256);
}
```

Only a call that names the helper address concretely reaches these helpers, and
`EXTCODESIZE` of that address reports one byte so Solidity's code-size check
passes. Forge itself leaves the address empty, so a symbolic address that may
denote it sees an ordinary account, and a symbolic call that may reach a helper
selector there reports incomplete. A call that names the helper address with any
other selector also reports incomplete, unless the test put code there.

`createCalldata` looks up the ABI of a project contract or interface by name, by
source file and name, or by the deployed code at a concrete address. Like Halmos,
it forks one path for each calldata shape: empty calldata, a selector outside the
ABI followed by 1024 arbitrary bytes for `fallback`, and each function with
symbolic arguments. View and pure functions are left out unless
`includeViewAndPureFunctions` is true. Dynamic arguments use the same named and
default lengths as test parameters. The fallback bytes are cut to fit
`symbolic.max_calldata_bytes`. An unknown or ambiguous name, a function whose
calldata does not fit, or an ABI type that symbolic calldata does not support
makes the result incomplete.

`snapshotStorage` returns an id that names the storage of an account: two ids of the
same account are equal exactly when every slot holds the same value at both calls.
The ids of two accounts always differ. The result is incomplete for a symbolic
target, unless the test created the contract there. It is also incomplete if
arbitrary storage was written between two snapshots or was marked with `overwrite`,
if the account was created between them, and if a contract at a symbolic address is
compared after a cheatcode write through another symbolic address.

`snapshotState` returns an id that names the balances, code, and storage of all
accounts in the same way. If the run cannot tell whether they are the same at two
calls, for example after a write through a symbolic address, the result is
incomplete.

Concrete replay answers each helper call with the return data that the solver
model gives it, in call order. As in the symbolic run, a helper call then counts as
a cheatcode call, which leaves a pending `vm.prank` or expectation to the next
call. The counterexample records this data as `svm_returns` in the JSON result and
the replay artifact. If a replay makes more helper calls than the failing path did,
or its storage does not fit the recorded `snapshotStorage` ids, Forge does not
confirm the counterexample. Replay answers helper calls by position and does not
check which helper a call names.
Symbolic invariant replay does not answer helper calls yet, so an invariant
counterexample that uses them reports incomplete. The invariant campaign, which
decides the status, does not answer them either: an invariant that calls a helper
fails there with an explanation. Use the `vm.random*` cheatcodes in invariants.

Forge also treats the `vm.random*` cheatcodes as symbolic value creators when
running symbolically. In `setUp` and constructors, which run concretely, they draw
one concrete value instead, so a `PASS` covers only that value.
Dynamic byte and string creators use the same dynamic ABI
bounds as function arguments. Replay of a single-call counterexample answers these
calls too, from `random_returns`, and rejects a value that the call could not draw.

`--emit-regression` skips counterexamples with helper or `vm.random*` values and prints
a warning, since a Solidity test cannot answer these calls without other effects. It
also skips tests in a file whose path a Solidity import cannot name, such as one with a
letter outside ASCII. The artifacts of both replay with `--replay-symbolic-artifact`.

## How It Works

Forge drives the symbolic executor in these stages:

1. Compile and deploy contracts with the normal Foundry flow.
2. Execute `setUp` concretely, including fork-backed setup when the Forge
   executor is forked.
3. Classify `check*` and `prove*` functions as stateless symbolic tests, and
   `invariant*` or `statefulFuzz*` functions as symbolic invariant tests when
   `--symbolic` is enabled.
4. Build symbolic calldata from the Alloy ABI type model.
5. Execute bytecode in a standalone symbolic EVM, reading concrete code and
   setup state from the Foundry executor backend.
6. Store mutations in a symbolic world overlay instead of mutating the concrete
   executor.
7. Query the solver for branch feasibility and model extraction.
8. Replay any candidate counterexample through the concrete Foundry executor
   before reporting it.

The symbolic EVM is intentionally separate from revm's concrete interpreter. It
uses Foundry and revm data structures for bytecode, accounts, environment, and
backend reads, but symbolic execution needs its own expression values, memory,
storage, call frames, path constraints, and solver integration.

Important internal pieces:

- `SymbolicExecutor` owns configuration and the solver backend.
- `SymbolicRunInput` describes one deployed test contract function to explore.
- `SymbolicInvariantRunInput` describes one bounded invariant sequence run.
- `SymbolicRunResult` and `SymbolicInvariantRunResult` return safe,
  counterexample, or incomplete outcomes.
- `SymbolicWorld` overlays balances, nonce, code, persistent storage, transient
  storage, logs, returndata, snapshots, and account lifecycle changes.
- `CallFrame` tracks address, code address, storage address, caller, call value,
  static context, calldata, stack, memory, and returndata.
- `SmtLibSubprocessSolver` resolves named solvers (z3, cvc5, yices, bitwuzla,
  etc.) into solver-specific argv via `solver_commands_for_config`.

## EVM And World Semantics

The executor models byte-precise calldata, memory, returndata, logs, storage,
and symbolic storage keys. Supported behavior includes:

- arithmetic and bitwise operations, including symbolic-safe `EXP`,
  `SIGNEXTEND`, `BYTE`, `CLZ`, shifts, and checked wrapping behavior
- `CALLDATALOAD`, `CALLDATACOPY`, `CODECOPY`, `EXTCODECOPY`,
  `RETURNDATACOPY`, `MCOPY`, `MLOAD`, `MSTORE`, and `MSTORE8`
- `CALL`, `STATICCALL`, `DELEGATECALL`, `CALLCODE`, `CREATE`, and `CREATE2`,
  including the 1024 call depth limit
- undefined opcodes and stack underflow and overflow as exceptional halts of the
  current frame
- concrete call targets, and symbolic call targets over known deployed contracts
  and accounts without code
- symbolic calldata and returndata across call frames
- `SLOAD`, `SSTORE`, `TLOAD`, and `TSTORE` with concrete or symbolic keys
- symbolic `KECCAK256` terms for Solidity mapping and dynamic-array storage
  patterns
- concrete code and storage read from the normal Foundry setup backend,
  including fork-backed setup state
- balances, value transfer, nonce lifecycle, code hash, account existence, and
  pre-Cancun `SELFDESTRUCT`
- common concrete-input precompile cases
- block and transaction environment reads and supported environment cheatcodes

Unsupported symbolic constructs return an incomplete result with a `Stuck`
reason instead of silently proving the property.

## Live invariant assistance

`forge test --symbolic-live` (or `[profile.default.symbolic] live = true`) adds
one solver thread to each concrete invariant campaign. It consumes branch
comparisons from the first fuzz worker, replays their concrete prefixes, and
tries to flip the target comparison. Returned sequences execute unmutated from
setup through the normal campaign: predicate intervals, handler failures,
shrinking, corpus persistence, and merged suites keep their usual behavior.
A successful candidate can expose another frontier in the same campaign.

This is opt-in assistance, independent of `--symbolic`, and does not establish
symbolic safety. `--json` reports work in `symbolic_live` separately from
verification results. `scheduled` counts candidate sequences handed to the
campaign, not confirmed coverage gains or proofs.

The worker keeps a backlog of up to 32 frontiers, with one queued request and one
queued response in addition to active work. Each reached comparison outcome whose
other side has not been reached is offered once, with the shortest prefix from the
first run that has room. Outcomes that do not fit are offered again when a later run
reaches them, and queued first attempts are dropped once fuzzing reaches the other
side. An outcome the worker has flipped is offered again once from each new storage
state that a run reaches before it, including the state a run resumes from, since its
other side may need different arguments there. Outcomes whose attempts all failed are
not retried.
Its campaign-wide budgets are `symbolic.timeout` (30 seconds when unset; zero
disables work), `symbolic.max_solver_queries`, and `symbolic.frontier_limit`.
Each search has a one-second timeout; shutdown cancels concrete prefix replay and
joins the worker. An active search or solver availability probe may take its timeout to
finish after admission stops. At most 1024 calls and 64 KiB of aggregate calldata
are retained for live assistance per sequence, within `invariant.depth`. Live-only
recording stops at these bounds or when the worker can no longer accept work;
independently requested corpus and offline-frontier instrumentation is unaffected.
Short campaigns may finish before a solver response arrives.

The initial implementation assists ordinary invariant campaigns, excluding
optimization and `call_override`. It uses setup-known targets and fixed
senders; it does not symbolize transaction value, sender, warp, or roll. A
call's warp and roll delays are applied concretely before the search. Calls
with nonzero value are not solved. Unsupported symbolic operations
produce no candidate, and concrete fuzzing continues when the worker exhausts
its budget. Imported-frontier selectors and IDs apply only to the offline
frontier workflow.

## Known limitations

Unsupported constructs report `Incomplete` rather than a proof. Some supported
semantics are bounded or approximate; in those cases, `PASS` only applies to the
modeled semantics and configured bounds.

Known incomplete, bounded, or approximate surfaces include:

| Area | Current behavior |
|---|---|
| Call depth limit | Calls and creates beyond the 1024 call depth limit fail, as on a node. As in concrete `forge test`, the depth counts from the first frame of the current transaction: under isolation, a `CALL` or `CREATE` from the test, handler, or invariant frame starts a new one, while any other call or create stays in the current transaction. A `vm.deployCode` constructor always starts a fresh depth budget. Reaching the limit nests 1024 frames, which needs a larger `--symbolic-max-depth` than the default. Concrete replay with the default gas limit runs out of gas first, so a counterexample that depends on reaching the limit can fail replay and report incomplete. |
| Gas-dependent behavior | The engine does not use gas to prove properties, except precompile costs as described under Precompiles. A raw `GAS` / `gasleft()` value is tolerated only as the direct gas operand to a CALL-family opcode, from Tangerine Whistle on, and is not used to model gas availability. Explicit or computed CALL-family gas caps, including the caps emitted by Solidity `send` and `transfer`, report incomplete if the call runs code or a precompile, or is one to `vm.deployCode`. A mocked call and a call to an account without code use no gas, so a cap does not change them. Every explicit cap still reports incomplete before EIP-150, where a cap above the gas that is left halts the caller, and while a `vm.expectCall` names a gas limit. `forge equivalence` compares caps as described under [Equivalence Checking](#equivalence-checking). Branches on observed gas may be explored through local solver witnesses, but they never produce counterexamples: arithmetic, call targets/values, calldata/returndata, memory/log offsets or sizes, `expectCall` gas matching, or counterexample models derived from observed gas report incomplete. Non-observable gas metering helpers are accepted as no-ops; observable gas read/snapshot helpers such as `lastCallGas`, `lastFrameGas`, `snapshotGasLastCall`, `snapshotGasLastFrame`, and `stopSnapshotGas` report incomplete and should not be used as symbolic properties. A counterexample whose concrete replay runs out of gas, including at the `SSTORE` stipend check or while paying for memory, did not replay the modeled failure and reports incomplete, unless a soft assertion failed first or the modeled failure is a memory access beyond `memory_limit` that the replay runs out of gas paying for at the same instruction. |
| Ether transfer logs | From Amsterdam onward, where its log is observed, an ether transfer reports incomplete if its pranked sender may be a target that the run has not seen yet, if `vm.deployCode` sends a symbolic value that may be zero, or if `vm.expectEmit` forbids the log or matches it only for some inputs. |
| EIP-2935 history | On Prague and later, `vm.roll` and `vm.setBlockhash` write the history contract's storage as Forge does, and reverts undo the writes. A local `vm.etch` that replaces the history contract clears its ring as Forge does. Reads of that storage after a `vm.roll` whose old or new block number the path does not fix, or after such a `vm.etch` with symbolic code or over a ring slot written at a symbolic key, report incomplete. |
| `SELFDESTRUCT` | Pre-Cancun deletion is modeled. Cancun/EIP-6780 is modeled for concrete beneficiaries: contracts created in the current top-level symbolic transaction are deleted, while existing contracts transfer balance and halt without deleting code or storage. Unresolved symbolic Cancun beneficiaries report incomplete, except in `forge equivalence`. |
| Symbolic account/code queries | `BALANCE`, `EXTCODESIZE`, `EXTCODEHASH`, `EXTCODECOPY`, and `vm.getNonce` on symbolic addresses are scoped to the engine's known symbolic/overlay/code-cache candidates plus the documented empty-account fallback. They do not prove quantified properties over every possible fork/backend account; under `symbolic.unbounded = true` (`--symbolic-unbounded`), symbolic code queries that can reach an unknown external address fail closed as incomplete instead of assuming empty code. On a fork, an account of the chain is a candidate only once the run used it, so a test that uses it between two reads through a symbolic address may report incomplete. The engine keeps the state of a symbolic address at an address of its own that starts with `0xfe8d3ac5`, so a contract that calls, pays, or queries such an address itself, or passes it to a cheatcode, reports incomplete. In `forge equivalence`, each state-changing call into unknown code may change an unknown account's code, unless it already has some or is `msg.sender` or `tx.origin`, and its balance. |
| Cheatcode writes through symbolic addresses | `vm.deal` and `vm.store` through an address that the path does not fix also write each account the run knows, such as the test contract, `setUp` deployments, the cheatcode address, and precompiles something already touched, under the condition that the address names it, so they do not add paths. Later balance, storage, code, and nonce reads through that address see the account it names. A call to the address, or another cheatcode that takes it as an argument, such as `vm.prank`, or as an integer equal to it, first forks once per known account the address may name. `vm.etch`, `vm.setNonce`, and `vm.setNonceUnsafe` need concrete code and nonces, so they fork the same way, up to 32 accounts besides the precompiles, where `vm.etch` reverts, and `vm.store` forks over the precompiles, where it reverts. `vm.resetNonce`, `vm.makePersistent`, and `vm.revokePersistent` fork the same way. Under `vm.prank` or `vm.startPrank`, a sender or origin that the path does not fix stays lazy across zero-value non-isolated `CALL`, `STATICCALL`, and `DELEGATECALL` frames (and `origin` also stays lazy across value calls, isolated calls, `CREATE`, and `vm.deployCode`) unless `expectCall` or `mockFunction` hooks are active, settling only prior guarded cheatcode writes on the pranked word; when a call, `CREATE`, or `vm.deployCode` writes the pranked caller's account state (value-bearing or isolated calls, contract creation), active `expectCall`/`mockFunction` hooks require concrete resolution, or a concrete-address consumer (`SELFDESTRUCT`, `vm.coinbase`, `svm.createCalldata`, `svm.enableSymbolicStorage`, `svm.snapshotStorage`) takes the pranked word, it forks over the known accounts other than the precompiles then, so it also covers accounts the run learned after the prank, such as one `vm.etch` gave code, even after another cheatcode took the address. A call to such an address forks over the precompiles, the only place where an untouched precompile differs from an empty account, over Forge's console, and over the accounts the run learned since it last forked the address. Each of these forks reports incomplete when the run knows more than 32 accounts besides the precompiles, and on the remaining path the address is modeled as an empty account. Once the path fixes the address, for example with `vm.assume`, the state written through it, such as a balance, nonce, code, storage, or persistent flag, moves onto the account it names. An account the run came to know only after that state was written, such as a contract deployed after `vm.deal`, shows that state where the address names it. A step that uses its code, nonce, or storage, such as `EXTCODESIZE`, `vm.load`, a call to it, or a contract creation there, first forks on whether the address names it, since only its balance can depend on that without a fork. A step that uses them through the address itself or through another free one forks the same way for each such account, and for each known account that has code, a nonce, or storage of its own. A call that runs the code of such an account through an EIP-7702 delegation or `vm.mockFunction` reports incomplete. If the run already gave the account other state of its own, a path that fixes the address to it reports incomplete. So does a path that fixes an address with code written through it inside a call, a failed call that uses `vm.deal` through an address that may name an account which gets a balance of its own later in that call, and, in most cases, a failed call that restores a snapshot from before such an address was first used. A contract created at a symbolic CREATE2 address stays at its symbolic address, where cheatcodes and pranks that take this address reach it, also once the path fixes the address. A write through another free address, or a prank that writes the state of such a sender, first forks on whether it names the contract. Each fork can multiply the path count, so tests that use such an address in several of these ways may need a larger `--symbolic-max-paths`. `vm.isPersistent` only reads a free address, so it compares it with each persistent account and leaves later reads through it seeing the account it names. Accounts the run has not seen yet are not candidates. |
| Symbolic CALL targets | Concrete targets and symbolic targets constrained to known deployed contracts or precompiles active on the current hardfork are supported (and value-sending `CALL`s or active `expectCall`/`mockFunction` hooks also include known codeless accounts as candidates where the target may name none of the other candidates; above 32 such accounts, only those the target can equal count, beyond which the path must fix the target, so each such call can multiply paths by up to 32, and accounts the run first touches after the call are not candidates). A feasible symbolic target outside the known candidate set is modeled as an empty-account/no-code successful call, and reports incomplete if an active `expectCall`, `mockCall`, or `mockFunction` may match it. By default, it also reports incomplete where a concrete run can differ: with an active fork, on an Arbitrum chain, whose ArbSys the target may name, and when the call sends value. With `symbolic_call_targets = true`, or for an unsplit prank word (such as a callback or refund to `msg.sender` or `tx.origin` after a stateless prank), it is modeled there as well, including value transfer for `CALL`; this does not model arbitrary unknown external code or custom/future precompiles, so under `symbolic.unbounded = true` (`--symbolic-unbounded`) any feasible symbolic call target outside the known candidates fails closed as incomplete. A symbolic `CALL` or `STATICCALL` target may also name Forge's console, `0x000000000000000000636F6e736F6c652e6c6f67`, which reverts a call it cannot decode as a `console.log`, as in a fuzz run; forge-std's `assumeNotForgeAddress` excludes it, and a target derived from a hash is assumed not to name it. Symbolic cheatcode addresses/selectors still report incomplete. |
| Symbolic CREATE / CREATE2 inputs | Concrete initcode and common bounded symbolic CREATE2 address expressions are supported. A CREATE2 address over initcode of concrete size, such as initcode with symbolic constructor arguments, hashes its actual preimage, so its address word equals one the test computes with `keccak256`. Such a CREATE2 fails as a collision on the path where its preimage equals that of an account the run created earlier, or a CREATE2 while the test contract was set up, in its constructor, `setUp`, or `beforeTestSetup`. A creation at a symbolic address first forks on whether that is the address of an earlier symbolic one the run gave state, or of an account whose address the run or that setup computed as a hash, also with `vm.computeCreateAddress` or `vm.computeCreate2Address`. A step that uses such a hashed address first forks on whether a contract created at a symbolic address is there. Other accounts that already hold state when the run starts, such as ones `setUp` gave code, a nonce, or a balance at a literal address, are not candidates, so a CREATE2 with a symbolic salt or constructor arguments is assumed not to collide with them, and a use of a literal address of more than 64 bits not to reach a contract created at a symbolic one. The run does find a contract there if zeros for the unknown values of its creation give that address and, after it started over, if it computes the hash behind the address or a path fixes the salt that gives it, also through bounds or in the arms of merged branches. It misses any other salt, such as one that the path only compares after a branch that this assumption decided, or one that only some of the merged branches fix together. On a fork, a step that uses a symbolic hashed address also forks on whether it names an account of the chain whose address the run computed as a hash, and the run starts over if it computes that hash only later. Any other hashed address reads as an account without balance, nonce, and code there, even if the chain holds one, and its storage is unknown. A symbolic CREATE2 address that may equal an account the run itself gave state without creating it, as through `vm.etch`, `vm.deal`, a nonce cheatcode, or a pranked sender, reports incomplete unless the run computed that account's address as a hash, as `vm.addr` does. Initcode of a symbolic size reads that size as its `CODESIZE`. Symbolic runtime sizes, symbolic initcode sizes that may exceed the EIP-3860 initcode size limit, and unsupported symbolic initcode shapes report incomplete. With `always_use_create_2_factory`, Forge sends a CREATE2 from the test, a handler, or an invariant predicate, or from a frame with an active prank at its own depth, including one that an earlier call at that depth left, to the CREATE2 factory, so such a CREATE2 reports incomplete; a CREATE2 from another contract runs as usual. `vm.deployCode` takes symbolic constructor arguments of concrete length and a symbolic value, which the creator may not be able to pay; on the paths where it cannot, the cheatcode reverts with no data and no nonce bump. A pending `vm.expectRevert` settles against that failure, an address collision, or a `u64::MAX` nonce with Forge's depth error, as for a native CREATE; once a frame below the one that set the expectation ran, or in internal `expectRevert` mode, Forge matches either failure like a revert, which reports incomplete. Its salt overloads report incomplete. |
| ABI and calldata shape limits | Primitive ABI types, arrays, tuples, structs, bytes, and strings are supported within configured dynamic length and calldata byte limits, or with symbolic lengths under `symbolic.unbounded_dynamic_lengths = true` (`--symbolic-unbounded-abi`). Under `symbolic.unbounded = true` (`--symbolic-unbounded`), bounded dynamic ABI lengths and bounded raw calldata fail closed as incomplete unless modeled unboundedly. Unsupported ABI types, invalid ABI shapes, or calldata exceeding configured budgets report incomplete or config errors. |
| Contracts at symbolic addresses | A contract at an address that the path does not fix, such as one that `vm.etch` gave code or that was created with a symbolic salt, emits logs, reverts, and creates contracts as that address. `vm.expectEmit` and `vm.getRecordedLogs` see its logs, `vm.expectRevert` and `vm.assumeNoRevert` its reverts, `vm.expectCreate` and `vm.expectCreate2` its creations, and `vm.accesses` its storage accesses where the two addresses are equal. A contract that it creates with CREATE is at the address that `vm.computeCreateAddress` returns for it and collides with other accounts as one created with a symbolic salt does. The address of a created contract compares by its preimage, for a CREATE by creator and nonce, also with contracts that `setUp` created at one of the first 1,000 nonces of an account. Where it may equal an address whose preimage the run does not know, such as a literal of more than 64 bits, the comparison reports incomplete. `vm.getRecordedLogsJson` and a reverter mismatch that a caller can catch, which would print the address, report incomplete, and so do `vm.deployCode`, a CREATE2 from an account that `vm.etch` gave code, and a storage access where its address may be the target of a storage hook. |
| Dynamic memory and copy bounds | Many symbolic memory, calldata, returndata, and `MCOPY`/`RETURNDATACOPY` sizes are supported when bounded by configuration or solver-proved limits. Accesses beyond the configured `memory_limit`, and `RETURNDATACOPY` ranges beyond the return data, halt exceptionally as in concrete execution. Symbolic sizes that stay within memory but exceed the configured copy bounds report incomplete, except past-end `CALLDATACOPY` and `CODECOPY` (`offset` at or past `CALLDATASIZE`/`CODESIZE`), which zero-fill directly within `memory_limit`. |
| Opcode activation | Implemented opcodes follow the active EVM version: the configured one, unless the test contract's constructor, `setUp`, or `beforeTestSetup` requests another with `vm.setEvmVersion`. An opcode used before its activation fork causes an exceptional halt, matching concrete execution. |
| Concrete-required operands and bytecode | Symbolic data can flow through calldata, memory, storage, logs, and returndata, but some control/metadata values must resolve to concrete or solver-constrained values: unconstrained `JUMP`/`JUMPI` destinations (bounded affine `JUMP` tables `base + index * stride` of up to 256 concrete entries fork over their feasible targets), `BLOBHASH` indices outside `forge equivalence`, cheatcode selectors, many cheatcode ABI decodes, fork IDs/block numbers, nonces, and created runtime bytecode opcodes. Symbolic bytecode opcodes, symbolic runtime sizes, or unconstrained control operands report incomplete. |
| Symbolic hashing and `KECCAK256` | Concrete hashes are computed exactly. Symbolic `KECCAK256` is represented by deterministic opaque terms plus Solidity-storage-layout heuristics for common mapping and dynamic-array keys. For storage keys `keccak(...) + offset`, offsets below `2^64` are assumed not to alias other hash bases, fixed slots, or slots at an index below `2^64` from a fixed slot, such as the elements of a fixed-size array; larger offsets and indices are compared exactly, so an index bounded only by an abstract array length may report incomplete. A key that a condition selects follows this for each choice, unless one of them is a constant that may be an entry of the same mapping whose key the run does not know. A constant slot only counts as `keccak(...) + offset` when the run, or the test contract's setup (its constructor, `setUp` and `beforeTestSetup`), computed that hash concretely, which covers the entries of mappings and the arrays setup wrote at any nesting, but not slots written with `vm.store`, when it is the hash of a source string or hex literal, or of a constant slot the run accesses, when the code that accesses it left the hashed key and slot in its scratch space, or when it is the entry, for a source literal, a backend account address, or a bytecode constant as key, of a mapping that a deployed contract's storage layout declares, also in the first 16 elements of a fixed-size array, or that a symbolic key of the run goes through, such as one in diamond or transient storage. This covers slots the optimizer folds for constant keys (one nested level, including the root of a three-level mapping entry such as `values[7][9][id]` when compared with a write two levels deeper). Where none of these explains a constant slot that the bytecode of the project holds, and no storage layout declares it and no source spells it as a number or as a hashed label, the numbers and labels of all sources, including the dependencies, the numbers up to 255, such as the values of enums, and the function and error selectors and interface ids of all contracts are tried as keys of one mapping level, and then the mappings within 32 slots of one that a symbolic key goes through are searched, such as other members of a diamond storage struct. If none of them fits, the slot was folded for a key that the search does not know, such as a computed one, and reports incomplete once a symbolic key of the same storage may name it. So does a slot whose search exceeds its budget, which depends on how many numbers the sources hold. With `zero_init`, such a slot is missed if assembly chooses it with bit operations or a load from memory instead of a branch. With `zero_init`, an entry that setup wrote stays a possible alias of a symbolic key if its mapping is at such a slot. Other constants are fixed slots that no symbolic key names, so a `PASS` does not cover a write through one to an entry whose slot a source spells as a number, or that no bytecode of the project holds. `forge equivalence` knows neither layouts nor source literals, so there numbers up to 255 and the constants of both codes are the candidate keys, and any other constant slot may be an entry of a symbolic key, so a difference that needs it reports incomplete. A symbolic `KECCAK256` or SHA256 hash of constant input length compared with a hash of the same function computed concretely during the run or, for `KECCAK256`, one that setup computed over at most 49152 bytes, for up to 4 MiB of inputs in all, or the hash of a source string or hex literal, which solc folds into a constant, or a symbolic `KECCAK256`, SHA256 or RIPEMD160 hash compared with one of the same function over a different constant input length, is decided by comparing inputs, assuming no collisions. So are the low 160 bits of two such Keccak hashes, as in CREATE2 addresses, and those bits are assumed never to form an address below `2^64`. A whole symbolic `KECCAK256` hash is assumed never to be below `2^64` either, so it differs from zero and from small slot numbers. Outside such direct comparisons, the solver relates a symbolic `KECCAK256` hash of symbolic input length to another one, or to one of constant input length, by equal lengths and equal bytes in range. It does so for inputs bounded to 128 bytes and for four pairs per query. When real hashes refute the solver's model of a failing path, the pairs with equal inputs and different hashes in that model are added, up to 16 per test, and a stateless test runs again if the path then has no model, while an invariant run goes on with other sequences. For other hashes, the solver is asked again with the hash inputs of that model and their real hashes, from the innermost hashes outwards, so a test that takes a Merkle root and its proof as arguments can get a counterexample whose root is the real one. A property that needs more, such as an input for a given hash, may report incomplete. For SHA256 compared with a hash computed concretely, a path that needs the two to differ is not refuted when their inputs are equal and may report incomplete. Source literals are those in the project's `src` and `test` directories, up to the `max_fuzz_dictionary_literals` cap, so a literal only in `lib/` or `script/`, such as a library's EIP-712 typehash, is not a known hash. Proof obligations that depend on other cryptographic facts, such as non-zero SHA256 hashes or preimage resistance, are not proof-grade and may report incomplete or produce replay-filtered candidates. |
| Symbolic storage base values | Writes and later reads through symbolic keys are modeled, with Solidity-layout heuristics for common mapping/dynamic-array keys. Reads of previously-unwritten symbolic keys select among the backend's cached slots of the account, such as the slots `setUp` wrote, and read an abstract storage variable elsewhere by default, or zero under the zero-init storage layout. Where such a key names a slot that the path also reads at a key it fixes, such as `balanceOf[user]` after a branch on `user == alice`, both reads return the backend's value. They may still differ under zero-init, through an address that the path does not fix, and on a path with more than 1,024 such pairs. Counterexamples prefer zero for those abstract variables, as replay reads unwritten slots, and only fall back to a nonzero value when no violation exists without one, which replay then reports as not reproduced, naming the zero-init layout unless a fork is active. A cached mapping entry is only matched when its slot hash is known as described for `KECCAK256`; other cached slots read the fallback value, except under zero-init, where a symbolic key may still name them and counterexamples prefer keys that do not. Constant slots whose top 128 bits are all zeros or all ones or whose low 128 bits are all zeros, EIP-1967 proxy slots, the slot of OpenZeppelin's `ReentrancyGuard`, and registered ERC-7201 namespace members are never named by a symbolic mapping or array key with an offset below `2^64`. Storage the backend has not loaded reads the fallback value. Proofs involving unknown existing storage are scoped to the selected `symbolic.storage_layout`. |
| Precompiles | Ethereum's precompiles are recognized where the configured network, hardfork, and chain have them, including the Prague BLS12-381 precompiles `0x0b`-`0x11` and Osaka P256VERIFY `0x100`, which Optimism and Base have from Fjord on and BSC from Haber on; an address that is not a precompile there, such as KZG `0x0a` before Cancun, falls back to normal empty-account behavior. Precompile addresses use normal account emptiness checks for `EXTCODEHASH`. Concrete inputs for every one of them execute the network's implementation with the most gas a `gasleft()` call can forward under the test gas limit, plus the stipend when it may send value. A precompile that costs more fails as out of gas; costs below that bound are assumed to fit the gas the caller has left. Symbolic modexp and BLAKE2f inputs are checked against the same gas, with each symbolic byte of a length header or round count taken over its full range; other symbolic precompile costs are assumed to fit. Symbolic identity is byte-precise; symbolic hash/modexp outputs are deterministic opaque terms or fixed-length symbolic outputs, not full cryptographic/algebraic models; a symbolic SHA256 output compared with one the run computed from concrete input is compared as described for `KECCAK256`. Symbolic ecrecover returns empty data for invalid recovery IDs and models both empty and 32-byte returndata when recovery is uncertain; the recovered address remains an opaque term. Symbolic BN254 and P256VERIFY calls likewise explore valid and invalid input. Which of them an input is, and the BN254 output, are opaque functions of the input, except that a BN254 coordinate outside the base field always fails. A counterexample that needs a valid P256 signature or an exact BN254 output does not replay and reports incomplete. Symbolic modexp and BLAKE2f inputs whose cost may or may not exceed that bound and symbolic BLAKE2f final flags report incomplete because precompile success depends on validity checks the symbolic model does not prove. KZG `0x0a` concrete inputs execute the revm KZG precompile exactly. Symbolic KZG calls model broad exact failures such as invalid input length and version/hash mismatches where known, plus selected replayable success/failure witnesses. Any remaining feasible symbolic KZG space reports incomplete rather than being treated as proved safe. A BLS12-381 call always fails for an input length that the precompile does not accept; symbolic inputs of any other length report incomplete. Other symbolic length headers, symbolic modexp output lengths, and out-of-bounds symbolic inputs are not fully modeled. Other precompiles of the configured network, such as Celo's transfer precompile `0xfd` and the tokens of Tempo and Base, are not modeled: a call that may run one, including through a symbolic address, reports incomplete, and so does a call to `0x100` after `vm.chainId` or `vm.warp` may have changed BSC's rules for it. As in Forge, `arbBlockNumber()` of ArbSys `0x64` returns the block number on Arbitrum chains, or that of the forked block on a fork. On a HyperEVM fork, a call to a read precompile, `0x0800` to `0x08ff`, reports incomplete, since Forge asks the endpoint for its result, unless the test put code there or mocked the call. |
| Hard arithmetic | Bit-vector arithmetic is modeled through SMT. Forge canonicalizes small polynomial equalities over the exact 256-bit EVM word ring, including identities that wrap, and proves unsigned monotonic product and same-divisor quotient comparisons when path bounds, or a successful overflow check such as solc's checked multiplication or Solmate's `y == 0 || x <= MAX / y`, show that the larger product fits in 256 bits. The same facts refute a failed overflow check of a product whose factors are each at most those of a product that fits. It recognizes the 512-bit `mulDiv` algorithm as described under Full-precision `mulDiv`. It first explores branches decided by those local checks and bounded concrete witnesses, then sends the remaining hard-arithmetic branches to the configured SMT solver. Expansion and fallback time are deliberately bounded; division, `EXP` with a symbolic base and an exponent not bounded by 32, or with a constant base that is not a power of two above 1 and an exponent not bounded by 256, larger polynomials, and other solver-intractable nonlinear expressions can report incomplete or timeout. |
| Cheatcode surface | The common testing cheatcodes listed below are modeled for safe concrete/symbolic forms. Unsupported Foundry/VM compatibility cheatcodes, calls that send value to the cheatcode address or to an SVM helper on the compatibility address, the `delegateCall` forms of `vm.prank` and `vm.startPrank`, symbolic `expectCall` gas, unsupported symbolic `vm.bound` ranges, unsupported symbolic `assumeNoRevert` decodes/overlaps or ambiguous matches, `expectRevert` mismatches that a caller can catch with ambiguous or symbolic data, and an `expectRevert` a nested frame leaves pending when it halts exceptionally, when its own or its caller's `assumeNoRevert` handles its revert, or when its own revert leaves part of the count report incomplete. With an active fork, Forge lets only some accounts call cheatcodes, such as the test contract, the contracts it creates, and those that `vm.allowCheatcodes` names. A cheatcode call from any other account, such as one that the test gave code with `vm.etch`, reports incomplete there. |
| Approximate/no-op cheatcodes | Some recognized Foundry helpers are accepted but not semantically checked under symbolic execution, including non-observable gas metering helpers, access-list/warm/cool helpers, `sleep`, and breakpoints. Observable EVM-version helpers, gas snapshot/read helpers, and safe-memory expectation helpers report incomplete instead of fabricating results or silently accepting assertions. |
| Fork mutation during symbolic execution | Fork-backed setup is allowed before symbolic execution. During symbolic execution, `vm.selectFork` of the already active fork is supported. Creating a fork, selecting a different one, and rolling a fork, even to its current block, report incomplete. |
| Filesystem, JSON/TOML, and prompt-shaped inputs | Environment reads and `ffi` are supported for concrete values and commands, with `ffi` gated by Forge's existing `--ffi` setting. The typed JSON and TOML parsers, such as `vm.parseJsonUint`, and the key cheatcodes, such as `vm.keyExistsJson`, are supported for concrete strings, as are `vm.sort`, `vm.signP256` and `vm.publicKeyP256` for concrete arguments. Missing or unparsable env values, disabled or failing FFI, non-UTF8 stdout, artifact lookup failures, filesystem access, JSON/TOML serialization, `vm.parseJson`, `vm.parseToml` and the parsers that take a type description, and interactive prompt cheatcodes report incomplete. |
| Resource and scope bounds | `max_paths` / width, execution depth, calldata variant budget, solver query budget, and solver timeout can stop a run as incomplete. Dynamic ABI length settings, `invariant_depth`, and `symbolic.loop` define the explored input/sequence/loop scope; a `PASS` is only within those configured bounds, and skipped larger shapes, deeper sequences, or more loop iterations are not necessarily reported as incomplete unless `symbolic.unbounded = true` (`--symbolic-unbounded`) is enabled, in which case they fail closed as incomplete. `symbolic.loop` applies to each nested call and to each call of an invariant sequence on its own. |

Exact failure messages are preserved in the test output, for example
`unsupported symbolic execution feature: GAS/gasleft() not modeled`.

For real-world bug-shaped examples that exercise the current modeled surface,
see the community-maintained
[`symbolic-bug-suite`](https://github.com/grandizzy/symbolic-bug-suite). Those
examples are written so a successful symbolic run reports a concrete
counterexample.

## Cheatcodes

Symbolic tests run through a symbolic cheatcode handler for the subset that can
be modeled safely. The supported surface includes:

- `vm.assume`, `vm.bound`, `vm.skip`, `vm.assumeNoRevert`
- forge-std and DSTest assertion/failure signals
- `warp`, `roll`, `rollSlot`, `fee`, `chainId`, `difficulty`, `coinbase`, blockhash helpers
- `deal`, `store`, `load`, `etch`, `getCode`, `getDeployedCode`
- `expectCreate` and `expectCreate2`, exploring both outcomes when a symbolic
  deployer may match
- `deployCode` with optional constructor arguments and value
- `prank`, `startPrank`, `stopPrank`; as in Forge, a prank that a call, a
  handler, or `setUp` leaves active still applies, but a symbolic `tx.origin`
  that outlives a handler call reports incomplete
- `addr`, `sign`, `signCompact`, `deriveKey`, `rememberKey`, `rememberKeys`, with a concrete key.
  `sign` and `signCompact` also take it from a `Wallet`.
  The signature of a symbolic digest is opaque: `ecrecover` returns the signer for exactly that
  digest and signature, and any other digest or changed signature may recover to any address
- `env*`, `envOr*`, `envExists`
- `ffi`, gated by Forge's existing `--ffi` setting
- console calls as no-ops; as in Forge, a call reverts when no `console.log` function has its
  selector or when its input is too short for the function. Symbolic arguments are otherwise
  assumed to be encoded correctly, and a symbolic selector, or a symbolic size that may be too
  short, reports incomplete
- logs and expectations such as `recordLogs`, `getRecordedLogs`, `expectEmit`.
  The arrays that filter `recordLogs` must be concrete, and a log that may or may
  not match them forks
- call expectations and mocks for supported concrete and symbolic forms, where a
  symbolic input size is part of the match. They also apply to a symbolic
  address that the test pranks or writes to, but a mocked function whose callee
  is symbolic too reports incomplete there. So does a call to any other unknown
  symbolic address that an expectation or mock may match
- snapshots and state/storage helper calls used by symbolic tests

As in Forge, the balances and nonces that `deal`, `setNonce`, `setNonceUnsafe`, and
`resetNonce` write survive a revert of the call that wrote them. The revert keeps
the change each write made, or the value it left if the call had restored a state
snapshot before the write.

If a cheatcode is not modeled, the executor reports an incomplete symbolic run
with a clear unsupported-feature reason.

Most calls that Forge rejects, such as `prevrandao` before Paris, `blobhashes`
before Cancun, `setNonce` below the current nonce, or `activeFork` without an
active fork, revert with Forge's message, which a test can catch or expect.

## Troubleshooting

### `No tests found` for a `check*` or `prove*` function

`check*` and `prove*` are symbolic entrypoints, not normal Forge tests. They are
discovered only when symbolic mode is enabled:

```sh
forge test --symbolic --match-test check_my_property
```

If Forge still prints `No tests found in project! Forge looks for functions that
start with test`, check the following:

1. The binary was built from a revision that includes native symbolic test
   discovery. `forge test --help` should list `--symbolic` options, and the
   source should include the `check*` / `prove*` symbolic entrypoint path.
2. The contract is in a `.t.sol` file or under the active profile's `test`
   path, and is compiled by this `forge test` invocation. Contracts elsewhere,
   such as production code under `src`, are only discovered when they set
   `symbolic.enabled = true` in contract-level inline config.
3. `--match-test` filters function names/signatures. Use `--match-contract` for
   contract names:

   ```sh
   forge test --symbolic --match-contract MySymbolicTest
   ```

### `PASS` is surprising

First check whether the property depends on one of the known limitations above.
A `PASS` is scoped to the current symbolic model and configured bounds; it does
not cover skipped dynamic lengths, deeper invariant sequences, larger loop
bounds, unmodeled gas behavior, arbitrary unknown external code, or
cryptographic preimage/collision properties. If the property should have a
counterexample within the modeled surface, reduce the example and try raising
`symbolic.max_paths`, `symbolic.max_depth`, `symbolic.max_solver_queries`, or
the relevant dynamic length / invariant depth settings.

In `check*` and `prove*` tests, checked-arithmetic and other non-`assert` panics
prune paths like `require`, so a property that only fails through an overflow
can pass unless the arithmetic is `unchecked`.

### `Incomplete` is not a proof

An incomplete run means the executor stopped before establishing safety or
replaying a counterexample. To continue, adjust bounds, simplify the property,
avoid the unsupported construct, or file a minimal repro for a missing model.

## Results

At the crate boundary, symbolic execution returns:

- `Safe`: all explored paths completed without a feasible failure.
- `Counterexample`: the solver found a model for a failing path. Forge must
  replay this before reporting it to the user.
- `Incomplete`: execution stopped before a proof or replayed counterexample.
- `Skipped`: no path succeeded or reverted, and a feasible path called
  `vm.skip(true)` at the test level.

Incomplete runs carry a stop reason:

- `Stuck`: unsupported symbolic construct or configured width/depth/query limit.
- `RevertAll`: every explored path ended in an ordinary revert, and no path was left
  undecided or unsupported.
- `Timeout`: solver timeout or solver `unknown`.
- `Error`: backend, ABI, bytecode, or solver process failure.

## Development Checks

Useful checks while changing this crate:

```sh
cargo fmt --check
cargo check -p foundry-evm-symbolic
cargo test -p foundry-evm-symbolic
cargo check -p forge
cargo test -p forge --test cli test_cmd::symbolic -- --nocapture
SYMBOLIC_CONFORMANCE=1 cargo test -p forge --test cli symbolic_conformance -- --nocapture
SYMBOLIC_LIMITS=1 cargo test -p forge --test cli symbolic_limits -- --nocapture
```

The conformance and limits suites are gated because they require Z3 and exercise
broader, slower symbolic behavior; PR CI skips them and the nightly `test-flaky`
workflow runs them with both variables set. The limits suite checks resource
boundaries such as execution depth, calldata budgets and invariant sequence
depth.
