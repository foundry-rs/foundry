# AGENTS.md

Guidance for AI coding agents working in this repository.

## Project Overview

Foundry is a fast, portable, modular toolkit for Ethereum application development,
written in Rust.

- `forge`: build, test, fuzz, debug, lint, and deploy Solidity contracts
- `cast`: command-line utilities for EVM contracts, transactions, and chain data
- `anvil`: local Ethereum development node
- `chisel`: Solidity REPL

The repository is a Cargo workspace. Core crates live under `crates/`, Solidity
fixtures and integration test projects live under `testdata/`, and the
[developer documentation](docs/dev/README.md) defines documentation ownership
and indexes maintained cross-crate guides.

## Commands

```bash
cargo build --workspace                               # Build the workspace
cargo nextest run --workspace                         # Run tests
cargo +nightly fmt --all                              # Format Rust code
cargo +nightly fmt --all -- --check                   # Check Rust formatting
cargo +nightly clippy --workspace --all-targets --all-features # Lint Rust code
cargo deny check                                      # Check dependencies
cargo shear                                           # Check unused dependencies
```

Rust formatting uses nightly.

## Architecture

- `crates/forge`: Forge CLI and test/build workflows
- `crates/cast`: Cast CLI commands
- `crates/anvil`: local Ethereum node
- `crates/chisel`: Solidity REPL
- `crates/cheatcodes`: Forge cheatcode definitions and implementations
- `crates/common`: shared CLI, shell, compile, and terminal utilities
- `crates/config`: Foundry configuration
- `crates/debugger`: debugger support
- `crates/lint`: Solidity linter
- `crates/script`: script execution support
- `crates/verify`: contract verification support

`crates/block-explorers`, `crates/compilers`, `crates/fork-db`, and
`crates/wallets` are published to crates.io independently of Foundry, each with
its own version and `CHANGELOG.md`. They declare
their dependencies in their own manifests instead of inheriting Foundry's
workspace dependencies, so their published requirements do not change with
Foundry's; they must not depend on unpublished Foundry crates. They are released
with Foundry: bump a changed group in the release prep PR with `make bump-crates`,
and `.github/workflows/release-crates.yml` publishes it when the stable tag is
pushed.
Compiler fixtures live in `crates/compilers/test-data/`.

Foundry's EVM execution tooling is built around `evm2`; see
[`docs/dev/evm2.md`](docs/dev/evm2.md). Cheatcodes are calls to the fixed
cheatcode address and are dispatched through the cheatcode inspector.
For custom network work, follow the ownership, state-lifecycle, tool-dispatch,
and CI checklist in [`docs/dev/networks.md`](docs/dev/networks.md).

For symbolic execution work under `crates/evm/symbolic`, read
`crates/evm/symbolic/AGENTS.md` before editing.

## Reuse and ownership

Before you build, convert, compare, or format an evm2, alloy, or Foundry value by
hand, check the owning type and crate for a canonical constructor, alias,
conversion, or predicate. For example, use `BlockId::latest()`, `InMemoryDB`,
`From` between `U256` and `B256`, and `AccountInfo::is_empty_code_hash()`.
Reuse the shared helpers in `foundry_common` and `foundry_config`, such as path,
JSON, and provider construction helpers, instead of local copies. Apply this to
the code that you add or change, not as a repository-wide sweep.

Put new behavior in the component that owns the authoritative state, and use
its canonical entry point. Callers must not mirror or select behavior that an
executor, backend, network implementation, or module already owns, so do not
add parameters, marker types, or parallel context objects for it. Keep custom
network behavior behind the ownership boundary in
[`docs/dev/networks.md`](docs/dev/networks.md): select the execution family once
at the outermost boundary, and do not add family checks below that dispatch.

## Testing

- Add tests for code changes that fix behavior or add functionality.
- The symbolic execution tests need [z3](https://github.com/Z3Prover/z3) on `PATH` and fail
  without it. Without z3, exclude them with
  `-E '!(test(/test_cmd::symbolic/) | test(=context::symbolic_uses_actual_forge_context) | (package(=foundry-evm-symbolic) & test(/int_encoding_matches_bit_vectors/)))'`,
  as CI does on targets without z3 in `.github/scripts/matrices.py`. Put symbolic tests that need
  no solver in `test_cmd::no_z3` so those targets still run them.
- Use focused unit tests for small pure logic.
- Use integration tests for CLI behavior and larger workflows.
- Forge integration fixtures live under `testdata/`.
- Lint rule tests live under `crates/lint/testdata/` with blessed `.stderr`
  output.

For CLI and integration tests:

- Put Forge CLI coverage under `crates/forge/tests/cli/` and Cast CLI coverage
  under `crates/cast/tests/cli/`.
- Use the existing `#[forgetest]`, `#[forgetest_init]`, and `#[casttest]`
  macros to create isolated test projects and command handles.
- Assert command output with snapbox helpers such as `assert_success()`,
  `assert_failure()`, `stdout_eq(str![...])`, `stderr_eq(str![...])`, and
  `assert_empty_stdout()`.
- For JSON output, use `assert_json_stdout(...)` or `assert_json_stderr(...)`
  so comparisons are parsed as JSON and unordered where appropriate.
- Prefer full output snapshots with redactions over ad hoc `String::contains`
  checks or manual `serde_json::Value` inspection.

For lint rules:

- Follow `docs/dev/lintrules.md#lint-writing-style` and `crates/lint/docs/README.md` for
  lint names, diagnostic wording, and reference-page structure.
- Update `crates/lint/docs/<id>.md` in the same Foundry PR as the lint. The Book's
  `import:lints` workflow generates the published reference pages and navigation.
- Add a Solidity test file under `crates/lint/testdata/`.
- Use `//~WARN:` and `//~NOTE:` annotations for expected diagnostics.
- Regenerate blessed output with `cargo bless-lints`.
- Run lint UI tests with `cargo nextest run -p forge --test ui`.

For script work, keep the two execution phases separate: `ScriptArgs::execute`
runs the script, while on-chain simulation only executes the collected
broadcastable transactions. `--resume` resumes publishing transactions; it does
not recreate the original `--broadcast` state.

For fuzz or invariant corpus coverage work, `forge test --showmap-out <DIR>`
replays persisted corpus entries and writes AFL `showmap`-style coverage files.

## CLI Output

Follow [`docs/dev/output-channels.md`](docs/dev/output-channels.md), the canonical
stdout/stderr contract. Use the `foundry_common::io` `sh_*` and `prompt!` macros;
workspace Clippy configuration forbids direct `std::print*` and `std::eprint*`.

## Configuration

When adding or changing a `foundry.toml` setting:

1. Define the field and its documentation in `crates/config`, including an
   explicit default and any required serde behavior. The field's doc comment is
   the user-facing reference: start with a one-sentence summary, then describe
   behavior, valid values, interactions, and warnings. Do not repeat the type,
   default, or environment variable; they are generated. Keep related settings
   in a dedicated nested config type when they form a coherent section.
2. Wire the setting through every command that consumes it. If a CLI flag can
   override the setting, resolve precedence in one shared place and test config,
   CLI, and combined behavior.
3. Add focused config parsing and serialization tests. Update the `forge config`
   and default-config snapshots when the serialized surface changes.
4. For renamed or moved settings, preserve compatibility when practical and add
   a targeted deprecation warning that points to the canonical key. Test aliases,
   profiles, inheritance, environment variables, collisions, and malformed values
   where those providers are affected.
5. Run `cargo config-reference` and commit the updated
   `crates/config/assets/config-reference.json`. The test fails for settings
   without doc comments.
6. `foundry-rs/book` imports that file into `src/pages/config/reference/`. A
   new key lands in the Book's fallback region until a Book PR moves it to a
   fitting page; workflows that span several settings belong in the Book's
   prose.
7. Keep CLI option text in the Rust clap definition; the book's CLI reference is
   generated from command help and should not be edited by hand.

Use the implementation, defaults, and tests as the source of truth.

## Cheatcodes

When adding a cheatcode:

1. Add the Solidity definition in `crates/cheatcodes/spec/src/vm.rs`.
2. Implement the generated call type in `crates/cheatcodes/`.
3. Update `spec::Cheatcodes::new` if `Vm` gained a struct, enum, error, or event.
4. Run `cargo cheats` twice to update generated JSON assets.
5. Add an integration test under `testdata/default/cheats/`.

## Commit and PR Style

Default format is conventional commits:

```text
type: description
type(scope): description
type(scope)!: breaking description
```

Use `feat`, `fix`, `perf`, `chore`, `docs`, `test`, or `refactor`. Check recent
`git log` output before committing to match the repository's current style.

- Use imperative mood.
- Keep the description under 50 characters when practical.
- Do not end the description with a period.
- Include a body for performance changes, bug fixes, and complex changes.
- For performance changes, include measurements.
- PR titles should follow the same format as commit messages.

PR descriptions should explain what changed and why in flowing prose. Link
related issues and PRs when they exist. Include only real measurements, and do
not include validation/testing boilerplate such as "Validated with", "Tested
with", or command lists unless explicitly requested. Do not use templates,
bullet lists, or long essays. When writing PR bodies from scripts, use a file or
heredoc with real newlines; never pass escaped `\n` sequences.

Always label PRs when you open them, for example with `gh pr create --label`.
Add one `T-` type label that matches the commit type (`T-bug` for `fix`,
`T-feature` for `feat`, `T-perf` for `perf`, `T-chore` or `T-debt` for
`chore`/`refactor`, `A-testing` for `test`, `A-docs` for `docs`). Also add
every area (`A-`) and command (`C-`, `Cmd-`) label that matches the changed
code, such as `C-cast`, `C-anvil`, `Cmd-forge-script`, `A-cheatcodes`, or
`A-symbolic-execution`. Use only labels that exist; check them with
`gh label list`. Add `T-likely-breaking` when the change can break users.

### Performance PRs

When drafting or updating a PR body for a performance-related change, benchmark
the feature branch against `master` or the user-specified base before writing the
performance claims.

- Use the local benchmark runners under `benches/` unless the user explicitly
  asks for GitHub Actions or the Derek/decofe automation.
- Use `foundry-bench` when the claim is about elapsed time for a Foundry command
  on an existing Solidity project: `forge build`, cached rebuilds, `forge test`,
  fuzz-test replay, isolated tests, coverage, or focused symbolic tests.
- For invariant or campaign-style benchmarking, use `foundry-scfuzzbench`; this
  is the local equivalent of the `derek bench invariant`/`decofe bench
  invariant` PR flow, which publishes a `scfuzzbench` event.
- The local runners do not compare two local refs in one invocation. Run the
  baseline and candidate separately, with identical benchmark inputs, timeout,
  worker count, environment, target repository, and output schema.
- For branch-vs-base PR comparisons, use the profiling profile
  (`FOUNDRY_BENCH_LOCAL_BUILD_PROFILE=profiling`) rather than an ad hoc debug or
  release build. Keep ordinary `foundry-bench --versions local` comparisons on
  the default release distribution profile.
- Include only benchmarks that exercise the changed path. Do not pad the PR body
  with unrelated benchmark suites.
- Report both wall-time results and domain counters when available, for example
  solver queries, reported solver time, throughput, coverage relscore/relcov,
  or invariant findings.
- If results are neutral, noisy, or regress a secondary metric, state that
  directly. Do not convert noise into a performance claim.
- Keep the PR body short: one paragraph explaining the optimization and why it
  is correct, followed by a `### Results` table.
- Exact benchmark commands and result-table mechanics in `benches/README.md`.

## Notes

- The fragment-based changelog workflow has been removed. Do not create or
  restore `.changelog/` or add changelog fragment files; release notes are
  generated from pull requests.
- Use `RUST_LOG=<filter>` for debugging CLI internals, for example
  `RUST_LOG=forge` or `RUST_LOG=cast`.
- Do not send spelling-only or grammar-only documentation PRs.

## Code Style

- Comments end with periods (except URLs)
- Files end with LF and trailing newline
- Follow existing patterns
- Never expose secrets

### Rust

- Generally add new Rust functions, methods, `impl` blocks, modules, imports, Cargo dependencies, and other items at the bottom of the relevant scope, section, or group. Constructors usually go at the top of an `impl` block. First check where similar items sit in the file and match the existing order, grouping, and style, including alphabetical order where used.
- Put doc comments before attributes, always: `/// ...` comes before `#[derive]`, `#[inline]`, `#[cfg]`, and every other attribute.
- Put module documentation at the top of the module file with inner doc comments (`//! ...`), not on the `mod` item in the parent module.
- NEVER put imports inside functions unless required for `#[cfg(...)]` gating. All imports go at the top of the file.
- Group all `use` imports together. Keep `pub use` imports in a separate group. For local module re-exports, write `mod x;` before `pub use x;`; for re-exporting another module or external crate, use `use x;`, then a blank line, then `pub use y;`, then a blank line before local `mod my_mod; pub use my_mod::*;`.
- Put imports used only by tests inside the relevant `#[cfg(test)]` module, merging them into its ordinary imports instead of adding `#[cfg(test)] use` items to the parent. Keep any additional feature or platform conditions on those imports. Retain parent-level test-gated imports or re-exports only when test-only helpers or multiple test modules need them there.
- Keep crate-level dependency anchors such as `#[cfg(test)] use cc as _;` at crate scope.
- Put conditional imports after unconditional imports, separated by a blank line. Group imports with the same `#[cfg(...)]` condition together, with a blank line between different conditions. Apply this to every feature, platform, and test gate, including imports in nested modules. Within each group, merge imports from the same crate when their conditions and other attributes match. Keep the full condition on each `use`; do not introduce import-only modules or macros to avoid repeated attributes. Apply the same ordering within the separate `pub use` group, keeping local re-exports after their module declarations.
- In test modules, always import the parent module with `use super::*`.
- In `Cargo.toml`, generally group optional dependencies for a feature together. Put a comment immediately above the group containing only the feature name, for example `# jit`.
- Use `let ... else` only for a single early-exit guard. When multiple conditions or patterns gate the same block, prefer a combined `if let` / `let` chain instead of several sequential `let ... else` statements.
- Use combined `if let` chains (`if let Some(x) = x && let Some(y) = y { ... }`) instead of nesting (`if let Some(x) = x { if let Some(y) = y { ... } }`).
- In loops, prefer an `if let` chain around the loop body over multiple `let ... else { continue };` statements when the body only runs if all patterns match.
- NEVER use `ref` / `ref mut` in patterns as the first resort. Always prefer borrowing the expression with `&` / `&mut` instead.
- Prefer map entry APIs such as `entry`, `or_insert`, and `or_insert_with` when multiple consecutive operations would otherwise look up and then insert or update the same key.
- Avoid specifying type hints in variables unless absolutely necessary (e.g. `HashMap<_, Vec<_>>` for `x.entry(y).or_default().push(z)` where type inference won't work). Rely on the compiler.
- When type hints are needed, prefer turbofish (`let x = Type::<X, Y>::new()`) over annotation (`let x: Type<X, Y> = Type::new()`).
- In tests, avoid `.contains` assertions for error/output strings when the project has snapshot testing support such as `snapbox`. Prefer exact snapshot assertions (`stderr_eq`, `stdout_eq`, `assert_data_eq!`, etc.) and use redactions only for genuinely variable parts.
- Always leave a blank line in between module doc-comments, items or item categories, unless in rare exceptions: it's a one-shot struct with one single impl block, or it's a list of impls that are all very similar. But in general blank line in between items is the norm but it's just unenforced. Items includes imports (together) too. The previous rules apply first.
