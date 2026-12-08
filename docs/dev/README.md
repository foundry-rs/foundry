# Developer documentation

These documents describe contributor workflows and invariants that span multiple Foundry crates.
They are not a second user manual or a manually maintained map of every workspace dependency.

## Documentation ownership

Keep each fact in the source that owns it and link to that source elsewhere:

| Content | Canonical location |
| --- | --- |
| User-facing guides, configuration, and CLI workflows | [Foundry Book][foundry-book] |
| Lint reference explanations | [`crates/lint/docs/`](../../crates/lint/docs/README.md), imported by the Book |
| `foundry.toml` setting reference | Field doc comments in `crates/config`, exported by `cargo config-reference` for the Book |
| Crate and module APIs, invariants, and implementation details | Source Rustdoc, published as [Foundry Rustdoc][foundry-rustdoc] |
| Cross-crate contributor workflows | `docs/dev/` or [`CONTRIBUTING.md`](../../CONTRIBUTING.md) |
| Agent-only repository instructions | [`AGENTS.md`](../../AGENTS.md) |

Do not copy generated CLI reference text or crate dependency lists into `docs/dev`. Update CLI help
or Rustdoc at the source, then link to the generated documentation.

## Setup and validation

Install [Rust][rust], Make, and [cargo-nextest][nextest]. Foundry uses the stable toolchain for
normal builds and the latest nightly toolchain for formatting and Clippy.

```sh
make build
make test
make pr
```

Use focused unit tests for local logic and integration tests for user-visible workflows. Forge and Cast CLI tests live under
`crates/forge/tests/cli/` and `crates/cast/tests/cli/`; shared integration fixtures live in
`crates/test-utils`, and Solidity fixtures live under `testdata/`.

## Maintained guides

- [Editor integrations](../../editors/README.md) covers the VS Code Development Host
  and the `forge lsp` launcher.
- [evm2 execution](./evm2.md) points to the execution contracts and lists known divergences from
  revm.
- [External compiler adapters](./external-compiler-adapters.md) defines the executable protocol,
  cache contract, and artifact integration for compiler-native EVM projects.
- [Cheatcodes](./cheatcodes.md) explains cheatcode generation, dispatch, and implementation.
- [Lint rules](./lintrules.md) covers the lint registry, UI fixtures, and documentation contract.
- [Custom EVM integrations](./networks.md) describes network selection, execution ownership,
  state lifecycles, tool dispatch, and CI coverage.
- [Output channels](./output-channels.md) defines the stdout/stderr contract for Foundry commands.
- [Scripting](./scripting.md) documents the internal script execution and broadcast pipeline.
- [Showmap corpus replay](./showmap.md) documents the persisted-corpus coverage workflow and file
  format.

## Updating documentation

Update documentation at the canonical location in the ownership table alongside implementation
changes. For lint reference pages, update [`crates/lint/docs/`](../../crates/lint/docs/README.md)
in the Foundry PR; the Book's
weekly update generates the published pages. Keep CLI help in the command definitions and crate or
module contracts in Rustdoc next to the implementation.
Add or update a guide here only when contributors need a cross-crate workflow or invariant that does
not have a single source owner.

Every maintained guide must be linked from this index. Prefer links to canonical documentation over
duplicated instructions so updates cannot drift independently.

## CI and release features

CI runs tests through cargo-nextest. Nightly and stable release builds derive their enabled
functionality from `RUST_FEATURES` in `.github/workflows/release.yml` and
`.github/workflows/docker-publish.yml`; CI checks that these match the default `FEATURES` in the
root `Makefile`.

Maintainers select stable and release-candidate versions, update the workspace version and
`Cargo.lock`, and push the corresponding `vX.Y.Z` or `vX.Y.Z-rcN` tag at the intended commit.
The [release workflow](../../.github/workflows/release.yml) builds the artifacts and generates
PR-based notes in a draft GitHub release. After reviewing the notes and successful build, run the
[finalization workflow](../../.github/workflows/finalize-release.yml) from `master` with that exact
tag. It verifies the tagged workflow and recorded Docker digest before publishing and promoting
eligible Docker aliases. Nightlies continue through the scheduled release workflow.

The independently published crates in `crates/block-explorers`, `crates/compilers`,
`crates/fork-db`, and `crates/wallets` keep their own versions and are released with stable Foundry
releases. In the release prep PR, run `make bump-crates group=<group> version=X.Y.Z` for each group
that changed; it bumps the group's crates and their in-workspace dependents and writes the group's
`CHANGELOG.md` section. When the stable tag is pushed, the
[crates release workflow](../../.github/workflows/release-crates.yml) publishes every crate version
not on crates.io yet, once a `crates-release` environment reviewer approves. To release crates
without a Foundry release, merge the bump and run that workflow from master. Rerun it to retry; it
skips crates already published.

For contribution policy and support channels, see [`CONTRIBUTING.md`](../../CONTRIBUTING.md).

[foundry-book]: https://getfoundry.sh
[foundry-rustdoc]: https://foundry-rs.github.io/foundry/
[nextest]: https://nexte.st/docs/installation/pre-built-binaries/#with-cargo-binstall
[rust]: https://rustup.rs/
