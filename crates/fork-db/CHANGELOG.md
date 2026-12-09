# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Bug Fixes

- [fork-db] Simulate each call once per block ([foundry-core#347](https://github.com/foundry-rs/foundry-core/issues/347))
- [fork-db] Evict keys in the handler ([foundry-core#332](https://github.com/foundry-rs/foundry-core/issues/332))
- [fork-db] Encode hash-pinned state reads as objects ([foundry-core#208](https://github.com/foundry-rs/foundry-core/issues/208))
- [fork-db] Support required account-info reads ([foundry-core#194](https://github.com/foundry-rs/foundry-core/issues/194))
- [fork-db] Omit requireCanonical from anchored block id ([foundry-core#190](https://github.com/foundry-rs/foundry-core/issues/190))
- [fork-db] Resolve Arbitrum block hashes in the EVM ([foundry-core#159](https://github.com/foundry-rs/foundry-core/issues/159))

### Dependencies

- [deps] Bump alloy to 2.7.0 ([foundry-core#370](https://github.com/foundry-rs/foundry-core/issues/370))
- [deps] Bump the cargo-weekly group with 21 updates ([foundry-core#296](https://github.com/foundry-rs/foundry-core/issues/296))
- [deps] Bump the cargo-weekly group with 8 updates ([foundry-core#197](https://github.com/foundry-rs/foundry-core/issues/197))
- [deps] Bump revm to 43.0.0 ([foundry-core#170](https://github.com/foundry-rs/foundry-core/issues/170))
- [deps] Bump the cargo-weekly group with 2 updates ([foundry-core#144](https://github.com/foundry-rs/foundry-core/issues/144))
- Bump Alloy to 2.2.0 ([foundry-core#119](https://github.com/foundry-rs/foundry-core/issues/119))

### Features

- [fork-db] Export StateBlockId ([foundry-core#337](https://github.com/foundry-rs/foundry-core/issues/337))
- [fork-db] Drop prefetched state on request ([foundry-core#330](https://github.com/foundry-rs/foundry-core/issues/330))
- [fork-db] Cache account extensions ([foundry-core#329](https://github.com/foundry-rs/foundry-core/issues/329))
- [fork-db] Prefetch the access list of a simulated call ([foundry-core#322](https://github.com/foundry-rs/foundry-core/issues/322))
- [fork-db] Drop revm dependency ([foundry-core#286](https://github.com/foundry-rs/foundry-core/issues/286))
- [fork-db] Keep unread prefetches out of the cache file ([foundry-core#268](https://github.com/foundry-rs/foundry-core/issues/268))
- [fork-db] Add number-addressed anchored backend ([foundry-core#191](https://github.com/foundry-rs/foundry-core/issues/191))
- [fork-db] Preserve exact fork ancestry ([foundry-core#157](https://github.com/foundry-rs/foundry-core/issues/157))
- [fork-db] Expose cache hit/miss metrics ([foundry-core#97](https://github.com/foundry-rs/foundry-core/issues/97))

### Performance

- [fork-db] Serve cached reads without the handler ([foundry-core#364](https://github.com/foundry-rs/foundry-core/issues/364))
- [fork-db] Avoid cloning cache maps ([foundry-core#237](https://github.com/foundry-rs/foundry-core/issues/237))

### Refactor

- Make implicit state machines explicit ([foundry-core#320](https://github.com/foundry-rs/foundry-core/issues/320))

### Testing

- [fork-db] Streamline tests with a mock RPC server ([foundry-core#345](https://github.com/foundry-rs/foundry-core/issues/345))

## [0.27.0](https://github.com/foundry-rs/foundry-core/releases/tag/fork-db-v0.27.0) - 2026-06-15

### Bug Fixes

- [changelog] Proper grouping, URLs, and per-crate PR routing ([#68](https://github.com/foundry-rs/foundry-core/issues/68))
- [release] Use full tag name in changelog URLs ([#65](https://github.com/foundry-rs/foundry-core/issues/65))

### Dependencies

- Bump revm in fork-db ([#95](https://github.com/foundry-rs/foundry-core/issues/95))
- [fork-db] Bump revm to 40.0.3 ([#75](https://github.com/foundry-rs/foundry-core/issues/75))
- Pin dependencies to patch versions ([#53](https://github.com/foundry-rs/foundry-core/issues/53))

## [0.26.0](https://github.com/foundry-rs/foundry-core/releases/tag/fork-db-v0.26.0) - 2026-04-24

### Bug Fixes

- Restore changelogs from main, confirm before actions in release script

### Documentation

- Add missing feature flags to READMEs ([#47](https://github.com/foundry-rs/foundry-core/issues/47))

### Features

- Add local interactive release flow ([#25](https://github.com/foundry-rs/foundry-core/issues/25))

### Miscellaneous Tasks

- Replace CI OIDC release with local release flow

## [0.25.0](https://github.com/foundry-rs/foundry-core/releases/tag/fork-db-v0.25.0) - 2026-04-22

### Bug Fixes

- [fork-db] Fix test server address to support all platforms ([#10](https://github.com/foundry-rs/foundry-core/issues/10))
- Bump revm to 38.0.0
- Make clippy happy
- Typos

### Documentation

- Link to previous repositories ([#12](https://github.com/foundry-rs/foundry-core/issues/12))
- Add README for each crate ([#11](https://github.com/foundry-rs/foundry-core/issues/11))
- Link to previous repositories
- Add README for each crate

### Features

- [fork-db] Add opt-in zstd cache compression ([#24](https://github.com/foundry-rs/foundry-core/issues/24))
- [fork-db] Add opt-in zstd cache compression
- Migrate `foundry-fork-db` ([#7](https://github.com/foundry-rs/foundry-core/issues/7))
- Integrate `foundry-fork-db` ([#3](https://github.com/foundry-rs/foundry-core/issues/3))

### Miscellaneous Tasks

- Per-crate cliff.toml and release.toml for independent releases
- Integrate foundry-fork-db into crates/fork-db

### Other

- Revert "feat: integrate `foundry-fork-db`" ([#6](https://github.com/foundry-rs/foundry-core/issues/6))

### Styling

- [fork-db] Clean up zstd cache helpers


---

> The entries below describe versions released from the upstream
> [foundry-rs/foundry-fork-db](https://github.com/foundry-rs/foundry-fork-db) repo before the migration to foundry-core.
> The upstream repo is now archived; this content is preserved here for reference.

## [0.25.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.25.0) - 2026-04-16

### Dependencies

- Bump revm ([#136](https://github.com/foundry-rs/foundry-fork-db/issues/136))
- Bump alloy 2.0.0 ([#132](https://github.com/foundry-rs/foundry-fork-db/issues/132))
- [deps] Add 7 day dependency cooldown ([#131](https://github.com/foundry-rs/foundry-fork-db/issues/131))
- Update to Rust edition 2024, sync lint rules with foundry ([#129](https://github.com/foundry-rs/foundry-fork-db/issues/129))
- [deps] Bump taiki-e/install-action from 2.70.2 to 2.74.0 ([#130](https://github.com/foundry-rs/foundry-fork-db/issues/130))
- [deps] Bump taiki-e/install-action from 2.69.7 to 2.70.2 ([#121](https://github.com/foundry-rs/foundry-fork-db/issues/121))
- [deps] Bump taiki-e/install-action from 2.68.34 to 2.69.7 ([#116](https://github.com/foundry-rs/foundry-fork-db/issues/116))
- [deps] Bump Swatinem/rust-cache from 2.8.2 to 2.9.1 ([#115](https://github.com/foundry-rs/foundry-fork-db/issues/115))
- [deps] Bump taiki-e/install-action from 2.68.25 to 2.68.34 ([#114](https://github.com/foundry-rs/foundry-fork-db/issues/114))

### Features

- `ForkBlockEnv` marker trait ([#128](https://github.com/foundry-rs/foundry-fork-db/issues/128))
- `BackendHandler`/`SharedBackend` generic block ([#125](https://github.com/foundry-rs/foundry-fork-db/issues/125))
- `JsonBlockCacheDB` generic block + Serialization workaround ([#123](https://github.com/foundry-rs/foundry-fork-db/issues/123))
- `BlockchainDbMeta` generic over `BlockEnv` ([#122](https://github.com/foundry-rs/foundry-fork-db/issues/122))

### Miscellaneous Tasks

- Set `BlockchainDb` default `BlockEnv` ([#126](https://github.com/foundry-rs/foundry-fork-db/issues/126))
- `missing_const_for_fn` lint back to "warn" ([#124](https://github.com/foundry-rs/foundry-fork-db/issues/124))
- Update CODEOWNERS ([#117](https://github.com/foundry-rs/foundry-fork-db/issues/117))

### Other

- Pin GitHub Actions to SHA, add cargo to dependabot ([#133](https://github.com/foundry-rs/foundry-fork-db/issues/133))

### Refactor

- Remove tempo-revm dep, use Serialize+DeserializeOwned for ForkBlockEnv ([#135](https://github.com/foundry-rs/foundry-fork-db/issues/135))

## [0.24.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.24.1) - 2026-03-13

### Bug Fixes

- Use revm's maps ([#113](https://github.com/foundry-rs/foundry-fork-db/issues/113))

### Miscellaneous Tasks

- Release 0.24.1

## [0.24.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.24.0) - 2026-03-13

### Dependencies

- Bump revm to 36.0.0 ([#112](https://github.com/foundry-rs/foundry-fork-db/issues/112))
- [deps] Bump taiki-e/install-action from 2.68.16 to 2.68.25 ([#110](https://github.com/foundry-rs/foundry-fork-db/issues/110))
- [deps] Bump taiki-e/install-action from 2.68.8 to 2.68.16 ([#109](https://github.com/foundry-rs/foundry-fork-db/issues/109))
- [deps] Bump taiki-e/install-action from 2.68.0 to 2.68.8 ([#107](https://github.com/foundry-rs/foundry-fork-db/issues/107))
- Bump MSRV to 1.91 ([#108](https://github.com/foundry-rs/foundry-fork-db/issues/108))
- [deps] Bump taiki-e/install-action from 2.67.27 to 2.68.0 ([#106](https://github.com/foundry-rs/foundry-fork-db/issues/106))

### Miscellaneous Tasks

- Release 0.24.0

## [0.23.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.23.0) - 2026-02-11

### Dependencies

- [deps] Bump taiki-e/install-action from 2.67.18 to 2.67.27 ([#105](https://github.com/foundry-rs/foundry-fork-db/issues/105))
- [deps] Bump taiki-e/install-action from 2.67.13 to 2.67.18 ([#104](https://github.com/foundry-rs/foundry-fork-db/issues/104))
- [deps] Bump taiki-e/install-action from 2.66.7 to 2.67.13 ([#102](https://github.com/foundry-rs/foundry-fork-db/issues/102))
- [deps] Bump taiki-e/install-action from 2.66.1 to 2.66.7 ([#100](https://github.com/foundry-rs/foundry-fork-db/issues/100))

### Features

- [backend] Generic `Network` ([#103](https://github.com/foundry-rs/foundry-fork-db/issues/103))

### Miscellaneous Tasks

- Release 0.23.0

### Other

- Update to tempoxyz ([#99](https://github.com/foundry-rs/foundry-fork-db/issues/99))

## [0.22.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.22.0) - 2026-01-16

### Dependencies

- [deps] Bump revm from 33.0.0 to 34.0.0 ([#98](https://github.com/foundry-rs/foundry-fork-db/issues/98))
- [deps] Bump taiki-e/install-action from 2.65.13 to 2.66.1 ([#97](https://github.com/foundry-rs/foundry-fork-db/issues/97))
- [deps] Bump taiki-e/install-action from 2.65.7 to 2.65.13 ([#96](https://github.com/foundry-rs/foundry-fork-db/issues/96))
- [deps] Bump taiki-e/install-action from 2.65.1 to 2.65.7 ([#95](https://github.com/foundry-rs/foundry-fork-db/issues/95))
- [deps] Bump taiki-e/install-action from 2.63.3 to 2.65.1 ([#94](https://github.com/foundry-rs/foundry-fork-db/issues/94))
- [deps] Bump taiki-e/install-action from 2.62.64 to 2.63.3 ([#93](https://github.com/foundry-rs/foundry-fork-db/issues/93))
- [deps] Bump taiki-e/install-action from 2.62.60 to 2.62.64 ([#92](https://github.com/foundry-rs/foundry-fork-db/issues/92))
- [deps] Bump Swatinem/rust-cache from 2.8.1 to 2.8.2 ([#90](https://github.com/foundry-rs/foundry-fork-db/issues/90))
- [deps] Bump actions/checkout from 5 to 6 ([#89](https://github.com/foundry-rs/foundry-fork-db/issues/89))
- [deps] Bump taiki-e/install-action from 2.62.52 to 2.62.60 ([#91](https://github.com/foundry-rs/foundry-fork-db/issues/91))
- [deps] Bump taiki-e/install-action from 2.62.49 to 2.62.52 ([#88](https://github.com/foundry-rs/foundry-fork-db/issues/88))

### Miscellaneous Tasks

- Release 0.22.0

## [0.21.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.21.0) - 2025-11-12

### Dependencies

- Bump to revm 33 ([#87](https://github.com/foundry-rs/foundry-fork-db/issues/87))
- [deps] Bump taiki-e/install-action from 2.62.45 to 2.62.49 ([#86](https://github.com/foundry-rs/foundry-fork-db/issues/86))

### Miscellaneous Tasks

- Release 0.21.0

## [0.20.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.20.0) - 2025-11-05

### Dependencies

- Bump revm 31 ([#85](https://github.com/foundry-rs/foundry-fork-db/issues/85))
- [deps] Bump taiki-e/install-action from 2.62.39 to 2.62.45 ([#84](https://github.com/foundry-rs/foundry-fork-db/issues/84))
- [deps] Bump taiki-e/install-action from 2.62.33 to 2.62.39 ([#83](https://github.com/foundry-rs/foundry-fork-db/issues/83))
- [deps] Bump taiki-e/install-action from 2.62.28 to 2.62.33 ([#82](https://github.com/foundry-rs/foundry-fork-db/issues/82))

### Features

- Erase provider generic ([#80](https://github.com/foundry-rs/foundry-fork-db/issues/80))

### Miscellaneous Tasks

- Release 0.20.0
- Use inspect_err ([#81](https://github.com/foundry-rs/foundry-fork-db/issues/81))

## [0.19.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.19.0) - 2025-10-15

### Dependencies

- [deps] Bump `revm` to `30.1.1` ([#77](https://github.com/foundry-rs/foundry-fork-db/issues/77))
- [deps] Bump github/codeql-action from 3 to 4 ([#79](https://github.com/foundry-rs/foundry-fork-db/issues/79))
- [deps] Bump taiki-e/install-action from 2.62.21 to 2.62.28 ([#78](https://github.com/foundry-rs/foundry-fork-db/issues/78))
- [deps] Bump taiki-e/install-action from 2.62.14 to 2.62.21 ([#76](https://github.com/foundry-rs/foundry-fork-db/issues/76))
- [deps] Bump taiki-e/install-action from 2.62.2 to 2.62.13 ([#73](https://github.com/foundry-rs/foundry-fork-db/issues/73))
- [deps] Bump Swatinem/rust-cache from 2.8.0 to 2.8.1 ([#72](https://github.com/foundry-rs/foundry-fork-db/issues/72))
- [deps] Bump taiki-e/install-action from 2.61.7 to 2.62.2 ([#71](https://github.com/foundry-rs/foundry-fork-db/issues/71))
- [`ci`] Pin deps in workflow and add `dependabot` to update them weekly ([#66](https://github.com/foundry-rs/foundry-fork-db/issues/66))

### Miscellaneous Tasks

- Release 0.19.0
- Rm `doc_auto_cfg` ([#75](https://github.com/foundry-rs/foundry-fork-db/issues/75))
- [`ci`] Clean up workflow + harden workflow by setting default permission to read only ([#65](https://github.com/foundry-rs/foundry-fork-db/issues/65))

### Other

- Merge in codeql.yml as mark as requirement for ci-success ([#70](https://github.com/foundry-rs/foundry-fork-db/issues/70))
- Rescope permissions ([#69](https://github.com/foundry-rs/foundry-fork-db/issues/69))
- Pin taiki-e/install-action to master, use tool to select ([#68](https://github.com/foundry-rs/foundry-fork-db/issues/68))
- Add codeql ([#64](https://github.com/foundry-rs/foundry-fork-db/issues/64))
- Add ci-success ([#63](https://github.com/foundry-rs/foundry-fork-db/issues/63))

## [0.18.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.18.1) - 2025-08-29

### Miscellaneous Tasks

- Release 0.18.1

### Other

- Bumps to alloy-hardforks 0.3.0 ([#62](https://github.com/foundry-rs/foundry-fork-db/issues/62))

## [0.18.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.18.0) - 2025-08-25

### Dependencies

- Update deps ([#58](https://github.com/foundry-rs/foundry-fork-db/issues/58))

### Miscellaneous Tasks

- Release 0.18.0

### Other

- Add @0xrusowsky ([#60](https://github.com/foundry-rs/foundry-fork-db/issues/60))
- Update codeowners to improve visibility ([#59](https://github.com/foundry-rs/foundry-fork-db/issues/59))

## [0.17.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.17.0) - 2025-08-18

### Dependencies

- [deps] Bump revm 28.0.0, msrv 1.88 required for revm ([#57](https://github.com/foundry-rs/foundry-fork-db/issues/57))

### Miscellaneous Tasks

- Release 0.17.0

## [0.16.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.16.0) - 2025-07-10

### Dependencies

- [deps] Bump revm 27.0.2 ([#53](https://github.com/foundry-rs/foundry-fork-db/issues/53))

### Features

- Support  getAccount mode ([#48](https://github.com/foundry-rs/foundry-fork-db/issues/48))

### Miscellaneous Tasks

- Release 0.16.0
- Add trace for successful cache load ([#55](https://github.com/foundry-rs/foundry-fork-db/issues/55))
- Make clippy happy ([#54](https://github.com/foundry-rs/foundry-fork-db/issues/54))

## [0.15.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.15.1) - 2025-06-13

### Dependencies

- Bump MSRV from 1.83 to 1.85 ([#52](https://github.com/foundry-rs/foundry-fork-db/issues/52))

### Miscellaneous Tasks

- Release 0.15.1

### Performance

- Clone for serializing ([#51](https://github.com/foundry-rs/foundry-fork-db/issues/51))

## [0.15.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.15.0) - 2025-05-23

### Dependencies

- Bump revm to 24.0.0 ([#50](https://github.com/foundry-rs/foundry-fork-db/issues/50))

### Miscellaneous Tasks

- Release 0.15.0

## [0.14.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.14.0) - 2025-05-15

### Miscellaneous Tasks

- Release 0.14.0
- Alloy 1.0 ([#49](https://github.com/foundry-rs/foundry-fork-db/issues/49))

## [0.13.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.13.0) - 2025-05-08

### Dependencies

- [deps] Alloy 0.15 ([#46](https://github.com/foundry-rs/foundry-fork-db/issues/46))

### Features

- Bump revm to `21.0.0` and alloy to `0.13.0` ([#44](https://github.com/foundry-rs/foundry-fork-db/issues/44))

### Miscellaneous Tasks

- Release 0.13.0

## [0.12.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.12.0) - 2025-03-07

### Dependencies

- [deps] Alloy 0.12 ([#43](https://github.com/foundry-rs/foundry-fork-db/issues/43))

### Miscellaneous Tasks

- Release 0.12.0

## [0.11.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.11.1) - 2025-02-18

### Features

- Expose cache_path for JsonBlockCacheDB ([#42](https://github.com/foundry-rs/foundry-fork-db/issues/42))

### Miscellaneous Tasks

- Release 0.11.1

## [0.11.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.11.0) - 2025-01-31

### Dependencies

- Bump alloy 0.11 ([#41](https://github.com/foundry-rs/foundry-fork-db/issues/41))

### Miscellaneous Tasks

- Release 0.11.0

## [0.10.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.10.0) - 2024-12-30

### Features

- Update revm 19 alloy 09 ([#39](https://github.com/foundry-rs/foundry-fork-db/issues/39))

### Miscellaneous Tasks

- Release 0.10.0

## [0.9.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.9.0) - 2024-12-10

### Dependencies

- Bump alloy 0.8 ([#38](https://github.com/foundry-rs/foundry-fork-db/issues/38))
- Bump MSRV to 1.81 ([#37](https://github.com/foundry-rs/foundry-fork-db/issues/37))
- Bump breaking deps ([#36](https://github.com/foundry-rs/foundry-fork-db/issues/36))

### Miscellaneous Tasks

- Release 0.9.0
- Update deny.toml ([#35](https://github.com/foundry-rs/foundry-fork-db/issues/35))

### Other

- Move deny to ci ([#34](https://github.com/foundry-rs/foundry-fork-db/issues/34))

## [0.8.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.8.0) - 2024-11-28

### Dependencies

- Bump alloy ([#33](https://github.com/foundry-rs/foundry-fork-db/issues/33))

### Miscellaneous Tasks

- Release 0.8.0

## [0.7.2](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.7.2) - 2024-11-27

### Documentation

- Fix typo in changelog generator 2
- Fix typo in changelog generator

### Features

- [backend] Add support for arbitrary provider requests with AnyRequest ([#32](https://github.com/foundry-rs/foundry-fork-db/issues/32))

### Miscellaneous Tasks

- Release 0.7.2

## [0.7.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.7.1) - 2024-11-09

### Bug Fixes

- Accept generic header in meta builder ([#30](https://github.com/foundry-rs/foundry-fork-db/issues/30))

### Miscellaneous Tasks

- Release 0.7.1

## [0.7.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.7.0) - 2024-11-08

### Dependencies

- [deps] Bump alloy 0.6.2 ([#29](https://github.com/foundry-rs/foundry-fork-db/issues/29))

### Documentation

- Update docs

### Miscellaneous Tasks

- Release 0.7.0

## [0.6.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.6.0) - 2024-10-23

### Dependencies

- Bump revm ([#27](https://github.com/foundry-rs/foundry-fork-db/issues/27))

### Miscellaneous Tasks

- Release 0.6.0

## [0.5.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.5.0) - 2024-10-18

### Dependencies

- Bump alloy 0.5 ([#26](https://github.com/foundry-rs/foundry-fork-db/issues/26))

### Miscellaneous Tasks

- Release 0.5.0

## [0.4.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.4.0) - 2024-09-30

### Dependencies

- Bump alloy 0.4 ([#24](https://github.com/foundry-rs/foundry-fork-db/issues/24))

### Miscellaneous Tasks

- Release 0.4.0

## [0.3.2](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.3.2) - 2024-09-29

### Features

- BlockchainDbMeta builder ([#22](https://github.com/foundry-rs/foundry-fork-db/issues/22))

### Miscellaneous Tasks

- Release 0.3.2
- Use more alloy_primitives::map

## [0.3.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.3.1) - 2024-09-21

### Dependencies

- [deps] Disable default features for revm ([#20](https://github.com/foundry-rs/foundry-fork-db/issues/20))

### Miscellaneous Tasks

- Release 0.3.1

### Other

- Don't deploy docs

## [0.3.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.3.0) - 2024-08-29

### Bug Fixes

- Fix fmt

### Dependencies

- Merge pull request [#19](https://github.com/foundry-rs/foundry-fork-db/issues/19) from foundry-rs/matt/bump-alloy03
- Bump alloy

### Miscellaneous Tasks

- Release 0.3.0

### Other

- Update
- Merge pull request [#18](https://github.com/foundry-rs/foundry-fork-db/issues/18) from nkysg/unbound_channel
- Rm clone
- Replace bounded channel with unbounded channel

## [0.2.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.2.1) - 2024-08-08

### Bug Fixes

- Fix clippy
- Fix-tests after checking

### Dependencies

- Merge pull request [#17](https://github.com/foundry-rs/foundry-fork-db/issues/17) from foundry-rs/matt/bump-revm13
- Bump revm 13
- Undo bump version
- Bump version of crate
- Merge bump-revm

### Documentation

- Docs to functions
- Docs

### Miscellaneous Tasks

- Release 0.2.1

### Other

- Merge pull request [#16](https://github.com/foundry-rs/foundry-fork-db/issues/16) from m1stoyanov/patch-1
- Remove the unnecessary result from the helper functions
- Provide helper methods for MemDb data
- Merge pull request [#13](https://github.com/foundry-rs/foundry-fork-db/issues/13) from nkysg/sharedbackend_behaviour
- Update process logic
- Add BlockingMod::Block process
-  add configure for SharedBackend block_in_place or not
- Merge pull request [#10](https://github.com/foundry-rs/foundry-fork-db/issues/10) from Ethanol48/update_state
- Eliminated tmp ETH_RPC
- Added tmp file for testing
- Eliminate reduntant code
- Add tests to verify if the data was properly updated
- Added db to test to verify data
- Add minor changes
- Update block hashes
- Typo
- Update address in db
- Update revm
- Merge pull request [#12](https://github.com/foundry-rs/foundry-fork-db/issues/12) from Ethanol48/flush_to_file
- Change to &Path
- Eliminate reduntant code
- Merge branch 'main' of https://github.com/Ethanol48/foundry-fork-db into flush_to_file

### Refactor

- Refactor and storage update
- Refactoring

## [0.2.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.2.0) - 2024-07-17

### Dependencies

- Merge pull request [#8](https://github.com/foundry-rs/foundry-fork-db/issues/8) from foundry-rs/klkvr/bump-revm
- Bump revm
- Merge pull request [#7](https://github.com/foundry-rs/foundry-fork-db/issues/7) from foundry-rs/matt/bump-revm-alloy
- Bump alloy and revm

### Miscellaneous Tasks

- Release 0.2.0

### Other

- Formating
- Add documentation
- Add flush to arbitrary file

## [0.1.1](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.1.1) - 2024-07-15

### Dependencies

- Merge pull request [#5](https://github.com/foundry-rs/foundry-fork-db/issues/5) from foundry-rs/matt/bump-msrv
- Bump msrv 79
- Merge pull request [#4](https://github.com/foundry-rs/foundry-fork-db/issues/4) from m1stoyanov/main
- Bump alloy [provider, rpc-types, serde, transport, rpc-client, transport-http] to 0.1.4, alloy-primitives to 0.7.7 and revm to 11.0.0

### Miscellaneous Tasks

- Release 0.1.1

### Other

- Remove redundant check
- Update Cargo.toml according to the reviews

## [0.1.0](https://github.com/foundry-rs/foundry-fork-db/releases/tag/v0.1.0) - 2024-07-02

### Bug Fixes

- Clippy
- Cargo deny
- Clippy + fmt
- Tests

### Miscellaneous Tasks

- Release 0.1.0
- Init changelog
- Fix cliff.toml
- Add description

### Other

- Update naming ([#2](https://github.com/foundry-rs/foundry-fork-db/issues/2))
- Merge pull request [#1](https://github.com/foundry-rs/foundry-fork-db/issues/1) from klkvr/klkvr/init
- DatabaseError -> BackendError
- Initial commit
- Update readme
- Update name
- Initial commit


<!-- generated by git-cliff -->
