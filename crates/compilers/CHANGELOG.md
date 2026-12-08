# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Bug Fixes

- [compilers] Split only svm-installed solc ([foundry-core#368](https://github.com/foundry-rs/foundry-core/issues/368))
- [compilers] Remap files in relative imports ([foundry-core#349](https://github.com/foundry-rs/foundry-core/issues/349))
- [compilers] Invalidate solc cache on extra_args change ([foundry-core#355](https://github.com/foundry-rs/foundry-core/issues/355))
- [compilers] Compile the whole input when a split part fails ([foundry-core#321](https://github.com/foundry-rs/foundry-core/issues/321))
- [compilers] Slash remapping contexts on Windows ([foundry-core#306](https://github.com/foundry-rs/foundry-core/issues/306))
- [compilers] Match solc remapping priority ([foundry-core#304](https://github.com/foundry-rs/foundry-core/issues/304))
- [compilers] Detect Solar under any binary name ([foundry-core#280](https://github.com/foundry-rs/foundry-core/issues/280))
- [compilers] Resolve mixed 0.8 pragmas with Solar ([foundry-core#291](https://github.com/foundry-rs/foundry-core/issues/291))
- [compilers] Preserve cached context slashes ([foundry-core#288](https://github.com/foundry-rs/foundry-core/issues/288))
- [artifacts] Keep a context's trailing slash when displaying remappings on Windows ([foundry-core#279](https://github.com/foundry-rs/foundry-core/issues/279))
- [compilers] Match the full 40-char library placeholder when stripping ([foundry-core#266](https://github.com/foundry-rs/foundry-core/issues/266))
- [compilers] Store cached remappings root-relative ([foundry-core#274](https://github.com/foundry-rs/foundry-core/issues/274))
- [compilers] Use deployed bytecode in hardhat conversion ([foundry-core#263](https://github.com/foundry-rs/foundry-core/issues/263))
- Remove empty source file paths ([foundry-core#251](https://github.com/foundry-rs/foundry-core/issues/251))
- [compilers] Prune invalidated build info ([foundry-core#255](https://github.com/foundry-rs/foundry-core/issues/255))
- [compilers] Parse eld model checker solver ([foundry-core#250](https://github.com/foundry-rs/foundry-core/issues/250))
- [compilers] Default source map jump to regular ([foundry-core#247](https://github.com/foundry-rs/foundry-core/issues/247))
- [compilers] Only flatten file-level SPDX comments ([foundry-core#235](https://github.com/foundry-rs/foundry-core/issues/235))
- [compilers] Preserve remapping separators ([foundry-core#231](https://github.com/foundry-rs/foundry-core/issues/231))
- [compilers] Isolate ABI output contexts ([foundry-core#224](https://github.com/foundry-rs/foundry-core/issues/224))
- [compilers] Align windows cache test paths ([foundry-core#216](https://github.com/foundry-rs/foundry-core/issues/216))
- [compilers] Fix flattener name resolution ([foundry-core#209](https://github.com/foundry-rs/foundry-core/issues/209))
- [compilers] Preserve Windows cache reuse ([foundry-core#207](https://github.com/foundry-rs/foundry-core/issues/207))
- [compilers] Track native preprocessing dependencies ([foundry-core#202](https://github.com/foundry-rs/foundry-core/issues/202))
- [compilers] Invalidate changed imports ([foundry-core#201](https://github.com/foundry-rs/foundry-core/issues/201))
- [compilers] Retry busy solc spawns ([foundry-core#179](https://github.com/foundry-rs/foundry-core/issues/179))
- [compilers] Remove redundant clones ([foundry-core#178](https://github.com/foundry-rs/foundry-core/issues/178))
- [compilers] Identify reported settings profiles ([foundry-core#171](https://github.com/foundry-rs/foundry-core/issues/171))
- [compilers] Match Windows contexts ([foundry-core#161](https://github.com/foundry-rs/foundry-core/issues/161))
- [compilers] Support Solar version probing ([foundry-core#158](https://github.com/foundry-rs/foundry-core/issues/158))
- [compilers] Use native paths in remapping tests ([foundry-core#155](https://github.com/foundry-rs/foundry-core/issues/155))
- [compilers] Resolve external contexts ([foundry-core#149](https://github.com/foundry-rs/foundry-core/issues/149))
- [compilers] Preserve source unit names ([foundry-core#137](https://github.com/foundry-rs/foundry-core/issues/137))
- [compilers] Request flatten ASTs for all profiles ([foundry-core#127](https://github.com/foundry-rs/foundry-core/issues/127))
- [compilers] Exclude unrelated re-export imports ([foundry-core#125](https://github.com/foundry-rs/foundry-core/issues/125))
- [compilers] Print unicode-styled messages as-is ([foundry-core#114](https://github.com/foundry-rs/foundry-core/issues/114))
- [compilers] Preserve ANSI diagnostics ([foundry-core#113](https://github.com/foundry-rs/foundry-core/issues/113))
- [compilers] Reuse Solar ASTs for interface hashes ([foundry-core#98](https://github.com/foundry-rs/foundry-core/issues/98))
- [changelog] Proper grouping, URLs, and per-crate PR routing ([foundry-core#68](https://github.com/foundry-rs/foundry-core/issues/68))
- [release] Use full tag name in changelog URLs ([foundry-core#65](https://github.com/foundry-rs/foundry-core/issues/65))

### Dependencies

- [deps] Bump the ci-weekly group with 4 updates ([foundry-core#115](https://github.com/foundry-rs/foundry-core/issues/115))
- Bump solar ([foundry-core#108](https://github.com/foundry-rs/foundry-core/issues/108))
- [deps] Bump the cargo-weekly group with 4 updates ([foundry-core#103](https://github.com/foundry-rs/foundry-core/issues/103))

### Documentation

- [compilers] Clarify context cache policy ([foundry-core#278](https://github.com/foundry-rs/foundry-core/issues/278))

### Features

- [compilers] Coverage maps in standard JSON and build info ([foundry-core#338](https://github.com/foundry-rs/foundry-core/issues/338))
- [compilers] Pin Solar release checksums ([foundry-core#351](https://github.com/foundry-rs/foundry-core/issues/351))
- [compilers] Keep deployed bytecode functionDebugData ([foundry-core#353](https://github.com/foundry-rs/foundry-core/issues/353))
- [compilers] Add opt-in no_compile mode ([foundry-core#352](https://github.com/foundry-rs/foundry-core/issues/352))
- [fork-db] Drop prefetched state on request ([foundry-core#330](https://github.com/foundry-rs/foundry-core/issues/330))
- [compilers] Install pinned Solar releases ([foundry-core#303](https://github.com/foundry-rs/foundry-core/issues/303))
- [compilers] Let preprocessors scope context changes ([foundry-core#297](https://github.com/foundry-rs/foundry-core/issues/297))
- [compilers] Record preprocessor source edits ([foundry-core#292](https://github.com/foundry-rs/foundry-core/issues/292))
- [compilers] Scope context invalidation ([foundry-core#277](https://github.com/foundry-rs/foundry-core/issues/277))
- [ast] Walk inline assembly Yul trees ([foundry-core#210](https://github.com/foundry-rs/foundry-core/issues/210))
- [compilers] Add ProjectPathsConfigBuilder::no_remappings ([foundry-core#169](https://github.com/foundry-rs/foundry-core/issues/169))
- [compilers] Report resolved settings ([foundry-core#167](https://github.com/foundry-rs/foundry-core/issues/167))
- [compilers] Approve resolved executable paths ([foundry-core#154](https://github.com/foundry-rs/foundry-core/issues/154))
- [compilers] Preserve remapping ownership ([foundry-core#148](https://github.com/foundry-rs/foundry-core/issues/148))
- [output-selection] Add `OutputSelection::empty()` and `insert` builder method ([foundry-core#128](https://github.com/foundry-rs/foundry-core/issues/128))
- Support solc Amsterdam ([foundry-core#112](https://github.com/foundry-rs/foundry-core/issues/112))
- [compilers] Support solc viaSSACFG setting ([foundry-core#104](https://github.com/foundry-rs/foundry-core/issues/104))
- [compilers] Support solc experimental setting ([foundry-core#94](https://github.com/foundry-rs/foundry-core/issues/94))
- Reuse validated ABI artifacts through a separate cache without replacing normal build artifacts. Publish refreshes atomically and prune retired generations and invalid contexts.

### Performance

- [compilers] Size the parser pool to its input ([foundry-core#372](https://github.com/foundry-rs/foundry-core/issues/372))
- [compilers] Cut cached build overhead ([foundry-core#371](https://github.com/foundry-rs/foundry-core/issues/371))
- [compilers] Compile a large solc input in parallel parts ([foundry-core#310](https://github.com/foundry-rs/foundry-core/issues/310))
- Reduce cached compilation overhead ([foundry-core#217](https://github.com/foundry-rs/foundry-core/issues/217))
- [compilers] Streamline import cache checks ([foundry-core#215](https://github.com/foundry-rs/foundry-core/issues/215))
- [compilers] Reuse cached ABI output ([foundry-core#180](https://github.com/foundry-rs/foundry-core/issues/180))
- [compilers] Skip out-of-scope artifact reads ([foundry-core#118](https://github.com/foundry-rs/foundry-core/issues/118))

### Refactor

- Make implicit state machines explicit ([foundry-core#320](https://github.com/foundry-rs/foundry-core/issues/320))
- [compilers] Remove compiler approval hooks ([foundry-core#168](https://github.com/foundry-rs/foundry-core/issues/168))

### Testing

- [compilers] Use real paths for Windows context test ([foundry-core#175](https://github.com/foundry-rs/foundry-core/issues/175))
- [compilers] Cover renamed re-export flattening ([foundry-core#126](https://github.com/foundry-rs/foundry-core/issues/126))

## [0.21.0](https://github.com/foundry-rs/foundry-core/releases/tag/compilers-v0.21.0) - 2026-05-13

### Bug Fixes

- [compilers/vyper] Support PEP 440 pragmas ([#59](https://github.com/foundry-rs/foundry-core/issues/59))

### Dependencies

- [deps] Update winnow requirement from 0.7.15 to 1.0.2 ([#44](https://github.com/foundry-rs/foundry-core/issues/44))
- Pin dependencies to patch versions ([#53](https://github.com/foundry-rs/foundry-core/issues/53))

### Documentation

- Add missing feature flags to READMEs ([#47](https://github.com/foundry-rs/foundry-core/issues/47))

### Features

- Expose extended Vyper settings ([#64](https://github.com/foundry-rs/foundry-core/issues/64))
- Add Amsterdam EVM version ([#63](https://github.com/foundry-rs/foundry-core/issues/63))

## [0.20.0](https://github.com/foundry-rs/foundry-core/releases/tag/compilers-v0.20.0) - 2026-04-24

### Bug Fixes

- [compilers] Restore removed `openssl` feature ([#46](https://github.com/foundry-rs/foundry-core/issues/46))
- Restore changelogs from main, confirm before actions in release script

### Dependencies

- [deps] Update sha2 requirement from 0.10 to 0.11 ([#33](https://github.com/foundry-rs/foundry-core/issues/33))
- Inline compilers inter-crate deps ([#29](https://github.com/foundry-rs/foundry-core/issues/29))
- Inline compilers inter-crate deps, keep only cross-group dep in workspace

### Features

- Add local interactive release flow ([#25](https://github.com/foundry-rs/foundry-core/issues/25))

### Miscellaneous Tasks

- Remove `cfg-if` dependency ([#40](https://github.com/foundry-rs/foundry-core/issues/40))
- Replace CI OIDC release with local release flow

### Styling

- Remove `similar-asserts` dependency ([#39](https://github.com/foundry-rs/foundry-core/issues/39))

## [0.19.14](https://github.com/foundry-rs/foundry-core/releases/tag/compilers-v0.19.14) - 2026-04-22

Migration release: `foundry-compilers` was migrated into the foundry-core
workspace. The version was kept in sync with the last upstream release.

### Migration

- Migrate `foundry-compilers` ([#9](https://github.com/foundry-rs/foundry-core/issues/9))
- Integrate compilers crates into the workspace and update READMEs

For all changes prior to the migration, see the upstream
[foundry-rs/compilers](https://github.com/foundry-rs/compilers) history
appended below.

---

> The entries below describe versions released from the upstream
> [foundry-rs/compilers](https://github.com/foundry-rs/compilers) repo before the migration to foundry-core.
> The upstream repo is now archived; this content is preserved here for reference.

## [0.19.14](https://github.com/foundry-rs/compilers/releases/tag/v0.19.14) - 2026-01-22

### Bug Fixes

- Use absolute path for exists() check in resolve_library_import ([#355](https://github.com/foundry-rs/compilers/issues/355))
- Disable sparse output optimization when AST is requested ([#352](https://github.com/foundry-rs/compilers/issues/352))
- Apply remappings to resolved relative import paths ([#353](https://github.com/foundry-rs/compilers/issues/353))
- Match artifact by profile when writing extra output files ([#350](https://github.com/foundry-rs/compilers/issues/350))
- Add snake_case aliases for ModelCheckerSettings fields ([#348](https://github.com/foundry-rs/compilers/issues/348))
- Normalize Vyper EVM version during input creation ([#345](https://github.com/foundry-rs/compilers/issues/345))
- Sort remapping candidates to avoid non deterministic output ([#343](https://github.com/foundry-rs/compilers/issues/343))

### Dependencies

- Bump version, prepare for release
- Bump 0.19.12 ([#347](https://github.com/foundry-rs/compilers/issues/347))

### Miscellaneous Tasks

- [release] 0.19.13 ([#349](https://github.com/foundry-rs/compilers/issues/349))
- Release 0.19.11 ([#346](https://github.com/foundry-rs/compilers/issues/346))

### Other

- Update to tempoxyz ([#344](https://github.com/foundry-rs/compilers/issues/344))

## [0.19.10](https://github.com/foundry-rs/compilers/releases/tag/v0.19.10) - 2025-11-19

### Bug Fixes

- Handle solc versions with +commit ([#341](https://github.com/foundry-rs/compilers/issues/341))

### Miscellaneous Tasks

- Release 0.19.10

## [0.19.9](https://github.com/foundry-rs/compilers/releases/tag/v0.19.9) - 2025-11-19

### Bug Fixes

- Preserve pre release version ([#340](https://github.com/foundry-rs/compilers/issues/340))

### Miscellaneous Tasks

- Release 0.19.9

## [0.19.7](https://github.com/foundry-rs/compilers/releases/tag/v0.19.7) - 2025-11-18

### Bug Fixes

- Preserve version to install if prerelease ([#339](https://github.com/foundry-rs/compilers/issues/339))
- Always mark mocks as dirty ([#335](https://github.com/foundry-rs/compilers/issues/335))
- Expose VyperSourceLocation fields ([#333](https://github.com/foundry-rs/compilers/issues/333))
- Finalize_imports node ordering ([#329](https://github.com/foundry-rs/compilers/issues/329))
- Resolve imports at the end ([#326](https://github.com/foundry-rs/compilers/issues/326))
- Make sources' paths absolute ([#312](https://github.com/foundry-rs/compilers/issues/312))
- Sanitize `stopAfter` ([#309](https://github.com/foundry-rs/compilers/issues/309))
- Remove superfluous assertion ([#304](https://github.com/foundry-rs/compilers/issues/304))
- [flatten] Sort by loc path and loc start ([#302](https://github.com/foundry-rs/compilers/issues/302))

### Dependencies

- Bump 0.19.6 ([#337](https://github.com/foundry-rs/compilers/issues/337))
- Bump version number in README ([#336](https://github.com/foundry-rs/compilers/issues/336))
- [`ci`] Pin deps in workflow and add `dependabot` to update them weekly ([#321](https://github.com/foundry-rs/compilers/issues/321))
- [deps] Bump solar ([#315](https://github.com/foundry-rs/compilers/issues/315))
- [deps] Switch to solar meta crate ([#307](https://github.com/foundry-rs/compilers/issues/307))
- [deps] Bump to 0.18.3 ([#303](https://github.com/foundry-rs/compilers/issues/303))
- Update deps + fix clippy ([#297](https://github.com/foundry-rs/compilers/issues/297))

### Features

- Add `SourceParser` ([#300](https://github.com/foundry-rs/compilers/issues/300))

### Miscellaneous Tasks

- Release 0.19.7
- Release 0.19.6 ([#338](https://github.com/foundry-rs/compilers/issues/338))
- Make clippy happy ([#334](https://github.com/foundry-rs/compilers/issues/334))
- [`ci`] Merge in `codeql.yml` and mark as requirement for ci-success ([#331](https://github.com/foundry-rs/compilers/issues/331))
- Release 0.19.5 ([#330](https://github.com/foundry-rs/compilers/issues/330))
- Release 0.19.4 ([#328](https://github.com/foundry-rs/compilers/issues/328))
- Remove feature(doc_auto_cfg) ([#327](https://github.com/foundry-rs/compilers/issues/327))
- Release 0.19.3 ([#325](https://github.com/foundry-rs/compilers/issues/325))
- [`ci`] Rescope permissions according to principle of least privilege ([#323](https://github.com/foundry-rs/compilers/issues/323))
- [`ci`] Harden workflow by setting default permission to read only ([#320](https://github.com/foundry-rs/compilers/issues/320))
- [`ci`] Add CodeQL ([#319](https://github.com/foundry-rs/compilers/issues/319))
- Release 0.19.2 ([#317](https://github.com/foundry-rs/compilers/issues/317))
- [`ci`] Add `ci-success` step so we can make this a condition for merging ([#316](https://github.com/foundry-rs/compilers/issues/316))
- Release 0.19.1 ([#313](https://github.com/foundry-rs/compilers/issues/313))
- Use FnMut instead of FnOnce + Copy ([#310](https://github.com/foundry-rs/compilers/issues/310))
- Release 0.19.0 ([#306](https://github.com/foundry-rs/compilers/issues/306))
- Release 0.18.4 ([#305](https://github.com/foundry-rs/compilers/issues/305))
- Use svm instead of manual svm dir logic ([#301](https://github.com/foundry-rs/compilers/issues/301))
- Add @0xrusowsky to `CODEOWNERS` ([#299](https://github.com/foundry-rs/compilers/issues/299))
- Update `CODEOWNERS` to improve visibility ([#298](https://github.com/foundry-rs/compilers/issues/298))

### Performance

- Improve linking implementation ([#324](https://github.com/foundry-rs/compilers/issues/324))
- Parallelize Remapping::get_many ([#314](https://github.com/foundry-rs/compilers/issues/314))

### Refactor

- Cache/is_dirty impls ([#311](https://github.com/foundry-rs/compilers/issues/311))

## [0.18.2](https://github.com/foundry-rs/compilers/releases/tag/v0.18.2) - 2025-08-01

### Bug Fixes

- Allow single sol file remappings ([#295](https://github.com/foundry-rs/compilers/issues/295))

### Miscellaneous Tasks

- Release 0.18.2

## [0.18.1](https://github.com/foundry-rs/compilers/releases/tag/v0.18.1) - 2025-07-31

### Bug Fixes

- Consistent handle of unresolved imports ([#294](https://github.com/foundry-rs/compilers/issues/294))

### Miscellaneous Tasks

- Release 0.18.1
- Add more instrumentation ([#293](https://github.com/foundry-rs/compilers/issues/293))

### Other

- Remove duplicate assembly check in is_dirty ([#292](https://github.com/foundry-rs/compilers/issues/292))

## [0.18.0](https://github.com/foundry-rs/compilers/releases/tag/v0.18.0) - 2025-07-14

### Dependencies

- Bump to 0.18.0
- Update deps ([#290](https://github.com/foundry-rs/compilers/issues/290))
- Bump solar + MSRV ([#289](https://github.com/foundry-rs/compilers/issues/289))

### Miscellaneous Tasks

- Release 0.18.0
- Release 0.18.0

## [0.17.4](https://github.com/foundry-rs/compilers/releases/tag/v0.17.4) - 2025-06-30

### Bug Fixes

- Fix typos in comments and variable names across solc-related modules ([#286](https://github.com/foundry-rs/compilers/issues/286))

### Dependencies

- Bump vyper to 0.4.3 which adds support for `prague` ([#285](https://github.com/foundry-rs/compilers/issues/285))

### Miscellaneous Tasks

- Release 0.17.4
- Upstreamed  `strip_bytecode_placeholders` from foundry ([#287](https://github.com/foundry-rs/compilers/issues/287))

## [0.17.3](https://github.com/foundry-rs/compilers/releases/tag/v0.17.3) - 2025-06-14

### Miscellaneous Tasks

- Release 0.17.3

### Other

- Revert "fix: implement proper serde handling for unknown AST node typ… ([#284](https://github.com/foundry-rs/compilers/issues/284))

## [0.17.2](https://github.com/foundry-rs/compilers/releases/tag/v0.17.2) - 2025-06-10

### Bug Fixes

- Implement proper serde handling for unknown AST node types ([#280](https://github.com/foundry-rs/compilers/issues/280))

### Miscellaneous Tasks

- Release 0.17.2

### Other

- Add missing node types ([#282](https://github.com/foundry-rs/compilers/issues/282))
- Remove EOF version field ([#279](https://github.com/foundry-rs/compilers/issues/279))

## [0.17.1](https://github.com/foundry-rs/compilers/releases/tag/v0.17.1) - 2025-06-02

### Dependencies

- Bump to latest version in README
- Update MSRV policy, bump to `1.87` in `clippy.toml` in line with `CI` and `Cargo.toml` ([#277](https://github.com/foundry-rs/compilers/issues/277))

### Miscellaneous Tasks

- Release 0.17.1
- Release 0.17.1
- Add language matcher on `MultiCompilerLanguage` ([#276](https://github.com/foundry-rs/compilers/issues/276))

## [0.17.0](https://github.com/foundry-rs/compilers/releases/tag/v0.17.0) - 2025-05-29

### Miscellaneous Tasks

- Release 0.17.0
- Release 0.17.0
- Release 0.17.0

## [0.16.4](https://github.com/foundry-rs/compilers/releases/tag/v0.16.4) - 2025-05-29

### Dependencies

- Bump solar v0.1.4 ([#275](https://github.com/foundry-rs/compilers/issues/275))

### Miscellaneous Tasks

- Release 0.16.4

## [0.16.3](https://github.com/foundry-rs/compilers/releases/tag/v0.16.3) - 2025-05-28

### Bug Fixes

- Update Tera documentation link in cliff.toml ([#270](https://github.com/foundry-rs/compilers/issues/270))

### Miscellaneous Tasks

- Release 0.16.3
- Switch to `Prague` hardfork by default ([#272](https://github.com/foundry-rs/compilers/issues/272))
- Clean up error! calls ([#273](https://github.com/foundry-rs/compilers/issues/273))

### Other

- Some fields are optional during `"stopAfter":"parsing"` ([#271](https://github.com/foundry-rs/compilers/issues/271))

## [0.16.2](https://github.com/foundry-rs/compilers/releases/tag/v0.16.2) - 2025-05-21

### Miscellaneous Tasks

- Release 0.16.2

### Other

- Support `transient` in `StorageLocation` ([#269](https://github.com/foundry-rs/compilers/issues/269))

## [0.16.1](https://github.com/foundry-rs/compilers/releases/tag/v0.16.1) - 2025-05-16

### Bug Fixes

- Is_dirty to use additional_files ([#268](https://github.com/foundry-rs/compilers/issues/268))

### Miscellaneous Tasks

- Release 0.16.1

## [0.16.0](https://github.com/foundry-rs/compilers/releases/tag/v0.16.0) - 2025-05-12

### Dependencies

- Bump solar version ([#264](https://github.com/foundry-rs/compilers/issues/264))

### Miscellaneous Tasks

- Release 0.16.0

## [0.15.0](https://github.com/foundry-rs/compilers/releases/tag/v0.15.0) - 2025-05-07

### Dependencies

- [deps] Bump alloy 1.0 ([#263](https://github.com/foundry-rs/compilers/issues/263))

### Documentation

- Update CHANGELOG.md

### Miscellaneous Tasks

- Release 0.15.0

## [0.14.1](https://github.com/foundry-rs/compilers/releases/tag/v0.14.1) - 2025-04-19

### Bug Fixes

- Fix Update CONTRIBUTING.md ([#261](https://github.com/foundry-rs/compilers/issues/261))

### Miscellaneous Tasks

- Release 0.14.1

### Performance

- Switch md5 to xxhash ([#262](https://github.com/foundry-rs/compilers/issues/262))

## [0.14.0](https://github.com/foundry-rs/compilers/releases/tag/v0.14.0) - 2025-04-07

### Features

- Add support for preprocessing sources ([#252](https://github.com/foundry-rs/compilers/issues/252))

### Miscellaneous Tasks

- Release 0.14.0
- Simplify pragma parsing ([#260](https://github.com/foundry-rs/compilers/issues/260))

### Styling

- Update file extension for compatibility ([#258](https://github.com/foundry-rs/compilers/issues/258))

## [0.13.5](https://github.com/foundry-rs/compilers/releases/tag/v0.13.5) - 2025-03-14

### Bug Fixes

- Missing check for normalization ([#257](https://github.com/foundry-rs/compilers/issues/257))

### Miscellaneous Tasks

- Release 0.13.5

## [0.13.4](https://github.com/foundry-rs/compilers/releases/tag/v0.13.4) - 2025-03-14

### Bug Fixes

- Update normalization ([#256](https://github.com/foundry-rs/compilers/issues/256))

### Features

- Add osaka evm version ([#254](https://github.com/foundry-rs/compilers/issues/254))

### Miscellaneous Tasks

- Release 0.13.4

### Other

- Allow unmaintained paste ([#255](https://github.com/foundry-rs/compilers/issues/255))

## [0.13.3](https://github.com/foundry-rs/compilers/releases/tag/v0.13.3) - 2025-02-14

### Bug Fixes

- Allow top level event declarations ([#251](https://github.com/foundry-rs/compilers/issues/251))

### Features

- Impl `.path(&self)` for `ContractInfo` ([#250](https://github.com/foundry-rs/compilers/issues/250))

### Miscellaneous Tasks

- Release 0.13.3

## [0.13.2](https://github.com/foundry-rs/compilers/releases/tag/v0.13.2) - 2025-02-06

### Bug Fixes

- Ordering for flattener ([#247](https://github.com/foundry-rs/compilers/issues/247))

### Miscellaneous Tasks

- Release 0.13.2
- Fix spelling issues ([#248](https://github.com/foundry-rs/compilers/issues/248))

## [0.13.1](https://github.com/foundry-rs/compilers/releases/tag/v0.13.1) - 2025-02-02

### Bug Fixes

- Handle displaying multiline errors correctly ([#245](https://github.com/foundry-rs/compilers/issues/245))

### Dependencies

- [deps] Bump dirs ([#243](https://github.com/foundry-rs/compilers/issues/243))

### Miscellaneous Tasks

- Release 0.13.1
- Clippy + winnow 0.7 ([#244](https://github.com/foundry-rs/compilers/issues/244))
- Call shrink_to_fit afte parsing source maps ([#242](https://github.com/foundry-rs/compilers/issues/242))

## [0.13.0](https://github.com/foundry-rs/compilers/releases/tag/v0.13.0) - 2025-01-21

### Features

- Better artifact filenames for different profiles ([#241](https://github.com/foundry-rs/compilers/issues/241))
- Add more features to reduce dependencies ([#239](https://github.com/foundry-rs/compilers/issues/239))

### Miscellaneous Tasks

- Release 0.13.0
- More lints ([#238](https://github.com/foundry-rs/compilers/issues/238))

## [0.12.9](https://github.com/foundry-rs/compilers/releases/tag/v0.12.9) - 2025-01-05

### Bug Fixes

- EvmVersion `from_str` ([#235](https://github.com/foundry-rs/compilers/issues/235))

### Dependencies

- [deps] Bump solar 0.1.1 ([#237](https://github.com/foundry-rs/compilers/issues/237))

### Miscellaneous Tasks

- Release 0.12.9
- Clippy ([#236](https://github.com/foundry-rs/compilers/issues/236))

## [0.12.8](https://github.com/foundry-rs/compilers/releases/tag/v0.12.8) - 2024-12-13

### Bug Fixes

- Correctly merge restrictions ([#234](https://github.com/foundry-rs/compilers/issues/234))

### Miscellaneous Tasks

- Release 0.12.8

### Other

- Move deny to ci ([#233](https://github.com/foundry-rs/compilers/issues/233))

## [0.12.7](https://github.com/foundry-rs/compilers/releases/tag/v0.12.7) - 2024-12-05

### Bug Fixes

- Vyper version comparison typo ([#232](https://github.com/foundry-rs/compilers/issues/232))

### Miscellaneous Tasks

- Release 0.12.7

## [0.12.6](https://github.com/foundry-rs/compilers/releases/tag/v0.12.6) - 2024-12-04

### Miscellaneous Tasks

- Release 0.12.6

### Performance

- Don't request unnecessary output ([#231](https://github.com/foundry-rs/compilers/issues/231))

## [0.12.5](https://github.com/foundry-rs/compilers/releases/tag/v0.12.5) - 2024-12-04

### Miscellaneous Tasks

- Release 0.12.5
- Release 0.12.5

### Refactor

- Make Contract generic for Compiler and add metadata to CompilerOutput ([#224](https://github.com/foundry-rs/compilers/issues/224))

## [0.12.4](https://github.com/foundry-rs/compilers/releases/tag/v0.12.4) - 2024-12-02

### Bug Fixes

- Add fallback parser for contract names ([#229](https://github.com/foundry-rs/compilers/issues/229))
- Fix minor grammatical issue in project documentation ([#226](https://github.com/foundry-rs/compilers/issues/226))

### Dependencies

- Bump MSRV to 1.83 ([#230](https://github.com/foundry-rs/compilers/issues/230))

### Miscellaneous Tasks

- Release 0.12.4

### Other

- Add note about grammar,spelling prs ([#228](https://github.com/foundry-rs/compilers/issues/228))

## [0.12.3](https://github.com/foundry-rs/compilers/releases/tag/v0.12.3) - 2024-11-20

### Bug Fixes

- Imports regex fallback ([#225](https://github.com/foundry-rs/compilers/issues/225))

### Miscellaneous Tasks

- Release 0.12.3

## [0.12.2](https://github.com/foundry-rs/compilers/releases/tag/v0.12.2) - 2024-11-20

### Bug Fixes

- Re-add version regex parsing ([#223](https://github.com/foundry-rs/compilers/issues/223))

### Miscellaneous Tasks

- Release 0.12.2
- Don't color punctuation in output diagnostics ([#222](https://github.com/foundry-rs/compilers/issues/222))

## [0.12.1](https://github.com/foundry-rs/compilers/releases/tag/v0.12.1) - 2024-11-18

### Bug Fixes

- `collect_contract_names` ([#221](https://github.com/foundry-rs/compilers/issues/221))

### Miscellaneous Tasks

- Release 0.12.1

## [0.12.0](https://github.com/foundry-rs/compilers/releases/tag/v0.12.0) - 2024-11-18

### Bug Fixes

- Sanitize `settings.optimizer.details.inliner` ([#216](https://github.com/foundry-rs/compilers/issues/216))
- [tests] Always try installing pinned solc ([#217](https://github.com/foundry-rs/compilers/issues/217))
- Outdated merge build error
- Correctly handle b as pre-release in Vyper version ([#213](https://github.com/foundry-rs/compilers/issues/213))

### Features

- Allow multiple compiler configs ([#170](https://github.com/foundry-rs/compilers/issues/170))
- Replace solang with solar ([#215](https://github.com/foundry-rs/compilers/issues/215))

### Miscellaneous Tasks

- Release 0.12.0
- Remove outdated `ref` patterns ([#218](https://github.com/foundry-rs/compilers/issues/218))
- Inline constants in Settings::sanitize ([#219](https://github.com/foundry-rs/compilers/issues/219))
- Use Version::new over .parse ([#220](https://github.com/foundry-rs/compilers/issues/220))
- Release 0.11.6

## [0.11.5](https://github.com/foundry-rs/compilers/releases/tag/v0.11.5) - 2024-10-14

### Bug Fixes

- Accept partial first sourcemap element ([#209](https://github.com/foundry-rs/compilers/issues/209))

### Miscellaneous Tasks

- Release 0.11.5
- Allow adding vyper sources with `add_raw_source` w/ `.vy` / `.vyi` extension ([#211](https://github.com/foundry-rs/compilers/issues/211))
- [`ci`] Fix deny (add `ZLib` exception) ([#212](https://github.com/foundry-rs/compilers/issues/212))

## [0.11.4](https://github.com/foundry-rs/compilers/releases/tag/v0.11.4) - 2024-10-02

### Features

- Better extra_args handling ([#208](https://github.com/foundry-rs/compilers/issues/208))

### Miscellaneous Tasks

- Release 0.11.4

## [0.11.3](https://github.com/foundry-rs/compilers/releases/tag/v0.11.3) - 2024-09-30

### Miscellaneous Tasks

- Release 0.11.3
- Proper generate legacy asm extra output file ([#207](https://github.com/foundry-rs/compilers/issues/207))

## [0.11.2](https://github.com/foundry-rs/compilers/releases/tag/v0.11.2) - 2024-09-30

### Bug Fixes

- Include `evm.legacyAssembly` output ([#206](https://github.com/foundry-rs/compilers/issues/206))

### Documentation

- Fix typos ([#202](https://github.com/foundry-rs/compilers/issues/202))

### Miscellaneous Tasks

- Release 0.11.2
- Clippy ([#204](https://github.com/foundry-rs/compilers/issues/204))
- Use serde_json::from_str ([#203](https://github.com/foundry-rs/compilers/issues/203))

## [0.11.1](https://github.com/foundry-rs/compilers/releases/tag/v0.11.1) - 2024-09-17

### Bug Fixes

- Ast Node Bindings ([#199](https://github.com/foundry-rs/compilers/issues/199))
- Actualize output selection options ([#196](https://github.com/foundry-rs/compilers/issues/196))

### Features

- Better error messages for incompatible versions ([#200](https://github.com/foundry-rs/compilers/issues/200))

### Miscellaneous Tasks

- Release 0.11.1
- Improve error handling in source map parsing ([#201](https://github.com/foundry-rs/compilers/issues/201))
- Clippy happy ([#195](https://github.com/foundry-rs/compilers/issues/195))
- Fix up the README example ([#194](https://github.com/foundry-rs/compilers/issues/194))

## [0.11.0](https://github.com/foundry-rs/compilers/releases/tag/v0.11.0) - 2024-09-02

### Dependencies

- [deps] Bump alloy ([#193](https://github.com/foundry-rs/compilers/issues/193))

### Miscellaneous Tasks

- Release 0.11.0

## [0.10.3](https://github.com/foundry-rs/compilers/releases/tag/v0.10.3) - 2024-08-26

### Bug Fixes

- [flatten] Update license handling logic ([#184](https://github.com/foundry-rs/compilers/issues/184))

### Documentation

- Docs fix spelling issues ([#190](https://github.com/foundry-rs/compilers/issues/190))

### Features

- Always provide `Default` for `MultiCompiler` ([#188](https://github.com/foundry-rs/compilers/issues/188))
- [vyper] Add experimental codegen to settings ([#186](https://github.com/foundry-rs/compilers/issues/186))
- More user-friendly error when no compiler is available ([#185](https://github.com/foundry-rs/compilers/issues/185))

### Miscellaneous Tasks

- Release 0.10.3

### Other

- Incorrect Default EVM Version for Solidity Compiler 0.4.21-0.5.4 ([#189](https://github.com/foundry-rs/compilers/issues/189))

## [0.10.2](https://github.com/foundry-rs/compilers/releases/tag/v0.10.2) - 2024-08-01

### Bug Fixes

- Unify logic for ignored warnings ([#179](https://github.com/foundry-rs/compilers/issues/179))
- Remove outdated build infos ([#177](https://github.com/foundry-rs/compilers/issues/177))
- Make remappings resolution more deterministic ([#176](https://github.com/foundry-rs/compilers/issues/176))

### Features

- Sanitize EVM version for vyper ([#181](https://github.com/foundry-rs/compilers/issues/181))

### Miscellaneous Tasks

- Release 0.10.2

### Other

- Update README to link docs and update install instructions ([#180](https://github.com/foundry-rs/compilers/issues/180))

## [0.10.1](https://github.com/foundry-rs/compilers/releases/tag/v0.10.1) - 2024-07-26

### Bug Fixes

- Better compatibility with older AST ([#175](https://github.com/foundry-rs/compilers/issues/175))

### Features

- Add Prague evm version ([#166](https://github.com/foundry-rs/compilers/issues/166))

### Miscellaneous Tasks

- Release 0.10.1

## [0.10.0](https://github.com/foundry-rs/compilers/releases/tag/v0.10.0) - 2024-07-18

### Bug Fixes

- Allow empty modifier body in AST ([#169](https://github.com/foundry-rs/compilers/issues/169))
- Avoid errors when parsing empty sourcemap ([#165](https://github.com/foundry-rs/compilers/issues/165))
- Fix inconsistent trailing slash in remappings ([#49](https://github.com/foundry-rs/compilers/issues/49))

### Features

- Add `eofVersion` config option ([#174](https://github.com/foundry-rs/compilers/issues/174))
- Allow passing extra cli args to solc + some cleanup ([#171](https://github.com/foundry-rs/compilers/issues/171))

### Miscellaneous Tasks

- Release 0.10.0

## [0.9.0](https://github.com/foundry-rs/compilers/releases/tag/v0.9.0) - 2024-06-29

### Bug Fixes

- Doctests ([#154](https://github.com/foundry-rs/compilers/issues/154))
- [flatten] Small bugs ([#153](https://github.com/foundry-rs/compilers/issues/153))

### Dependencies

- Cleanup workspace deps ([#158](https://github.com/foundry-rs/compilers/issues/158))

### Features

- Respect `paths.libraries` for Vyper ([#159](https://github.com/foundry-rs/compilers/issues/159))

### Miscellaneous Tasks

- Release 0.9.0
- Improve stripping file prefixes ([#164](https://github.com/foundry-rs/compilers/issues/164))
- Improve some trace-level logs ([#163](https://github.com/foundry-rs/compilers/issues/163))
- Remove most impl AsRef<str,Path> ([#157](https://github.com/foundry-rs/compilers/issues/157))
- Clarify version cache lock ([#160](https://github.com/foundry-rs/compilers/issues/160))
- Sort derives, derive Eq more ([#161](https://github.com/foundry-rs/compilers/issues/161))
- [meta] Update CODEOWNERS
- Release 0.8.0
- Rename foundry-compilers-project into foundry-compilers ([#152](https://github.com/foundry-rs/compilers/issues/152))
- Clippy
- Move lints to workspace ([#149](https://github.com/foundry-rs/compilers/issues/149))
- Remove unused files and workflow ([#148](https://github.com/foundry-rs/compilers/issues/148))

### Other

- Symlink readme
- Sync workflows

### Performance

- Cache --version output ([#144](https://github.com/foundry-rs/compilers/issues/144))

### Refactor

- Unify sources and filtered sources ([#162](https://github.com/foundry-rs/compilers/issues/162))
- [flatten] Move compilation logic into `Flattener` ([#143](https://github.com/foundry-rs/compilers/issues/143))
- Extract artifacts to a separate crate ([#142](https://github.com/foundry-rs/compilers/issues/142))

### Testing

- Use similar-asserts ([#145](https://github.com/foundry-rs/compilers/issues/145))

## [0.7.0](https://github.com/foundry-rs/compilers/releases/tag/v0.7.0) - 2024-06-11

### Bug Fixes

- Always fix windows line endings ([#139](https://github.com/foundry-rs/compilers/issues/139))

### Features

- Track and cache context of each compiler invocation ([#140](https://github.com/foundry-rs/compilers/issues/140))

### Miscellaneous Tasks

- Release 0.7.0

## [0.6.2](https://github.com/foundry-rs/compilers/releases/tag/v0.6.2) - 2024-06-06

### Bug Fixes

- Better tracking of cache entries ([#138](https://github.com/foundry-rs/compilers/issues/138))

### Miscellaneous Tasks

- Release 0.6.2

## [0.6.1](https://github.com/foundry-rs/compilers/releases/tag/v0.6.1) - 2024-06-05

### Bug Fixes

- Small sparse output updates ([#137](https://github.com/foundry-rs/compilers/issues/137))
- Version resolution ([#136](https://github.com/foundry-rs/compilers/issues/136))
- Vyper 0.4 support ([#134](https://github.com/foundry-rs/compilers/issues/134))

### Miscellaneous Tasks

- Release 0.6.1
- Sync cliff.toml

### Refactor

- Sparse output ([#135](https://github.com/foundry-rs/compilers/issues/135))

## [0.6.0](https://github.com/foundry-rs/compilers/releases/tag/v0.6.0) - 2024-06-03

### Dependencies

- [deps] Bump itertools ([#133](https://github.com/foundry-rs/compilers/issues/133))

### Features

- Allow multiple languages for compilers ([#128](https://github.com/foundry-rs/compilers/issues/128))

### Miscellaneous Tasks

- Release 0.6.0

## [0.5.2](https://github.com/foundry-rs/compilers/releases/tag/v0.5.2) - 2024-06-01

### Features

- Make CompactContractBytecodeCow implement Artifact ([#130](https://github.com/foundry-rs/compilers/issues/130))

### Miscellaneous Tasks

- Release 0.5.2
- Clippy ([#132](https://github.com/foundry-rs/compilers/issues/132))

### Performance

- Reduce size of source map ([#131](https://github.com/foundry-rs/compilers/issues/131))

## [0.5.1](https://github.com/foundry-rs/compilers/releases/tag/v0.5.1) - 2024-05-23

### Bug Fixes

- Update vyper path resolution logic ([#127](https://github.com/foundry-rs/compilers/issues/127))
- Relax trait bounds ([#126](https://github.com/foundry-rs/compilers/issues/126))

### Miscellaneous Tasks

- Release 0.5.1

## [0.5.0](https://github.com/foundry-rs/compilers/releases/tag/v0.5.0) - 2024-05-21

### Features

- Vyper imports parser ([#125](https://github.com/foundry-rs/compilers/issues/125))

### Miscellaneous Tasks

- Release 0.5.0
- Swap generics on `Project` ([#124](https://github.com/foundry-rs/compilers/issues/124))

## [0.4.3](https://github.com/foundry-rs/compilers/releases/tag/v0.4.3) - 2024-05-13

### Bug Fixes

- Re-enable yul settings sanitization ([#122](https://github.com/foundry-rs/compilers/issues/122))

### Miscellaneous Tasks

- Release 0.4.3

## [0.4.2](https://github.com/foundry-rs/compilers/releases/tag/v0.4.2) - 2024-05-13

### Bug Fixes

- Do not remove dirty artifacts from disk ([#123](https://github.com/foundry-rs/compilers/issues/123))

### Miscellaneous Tasks

- Release 0.4.2

## [0.4.1](https://github.com/foundry-rs/compilers/releases/tag/v0.4.1) - 2024-05-07

### Bug Fixes

- Absolute paths in build info ([#121](https://github.com/foundry-rs/compilers/issues/121))

### Features

- Add a few Solc install helpers back ([#120](https://github.com/foundry-rs/compilers/issues/120))

### Miscellaneous Tasks

- Release 0.4.1

## [0.4.0](https://github.com/foundry-rs/compilers/releases/tag/v0.4.0) - 2024-05-03

### Features

- Compiler abstraction ([#115](https://github.com/foundry-rs/compilers/issues/115))

### Miscellaneous Tasks

- Release 0.4.0

## [0.3.20](https://github.com/foundry-rs/compilers/releases/tag/v0.3.20) - 2024-04-30

### Bug Fixes

- Short-circuit symlink cycle ([#117](https://github.com/foundry-rs/compilers/issues/117))
- Add checks for != root folder ([#116](https://github.com/foundry-rs/compilers/issues/116))

### Miscellaneous Tasks

- Release 0.3.20

## [0.3.19](https://github.com/foundry-rs/compilers/releases/tag/v0.3.19) - 2024-04-22

### Bug Fixes

- Remove `simpleCounterForLoopUncheckedIncrement` from `--ir-minimum` ([#114](https://github.com/foundry-rs/compilers/issues/114))
- Add YulCase and YulTypedName to NodeType ([#111](https://github.com/foundry-rs/compilers/issues/111))
- Use serde default for optimizer ([#109](https://github.com/foundry-rs/compilers/issues/109))
- Replace line endings on Windows to enforce deterministic metadata ([#108](https://github.com/foundry-rs/compilers/issues/108))

### Miscellaneous Tasks

- Release 0.3.19

## [0.3.18](https://github.com/foundry-rs/compilers/releases/tag/v0.3.18) - 2024-04-19

### Miscellaneous Tasks

- Release 0.3.18
- Warn unused ([#106](https://github.com/foundry-rs/compilers/issues/106))

### Other

- Update yansi to 1.0 ([#107](https://github.com/foundry-rs/compilers/issues/107))

## [0.3.17](https://github.com/foundry-rs/compilers/releases/tag/v0.3.17) - 2024-04-17

### Bug Fixes

- Dirty files detection ([#105](https://github.com/foundry-rs/compilers/issues/105))

### Features

- Additional helpers for contract name -> path lookup ([#103](https://github.com/foundry-rs/compilers/issues/103))

### Miscellaneous Tasks

- Release 0.3.17

## [0.3.16](https://github.com/foundry-rs/compilers/releases/tag/v0.3.16) - 2024-04-17

### Bug Fixes

- Invalidate cache for out-of-scope entries ([#104](https://github.com/foundry-rs/compilers/issues/104))

### Features

- Optimization field (simpleCounterForLoopUncheckedIncrement) ([#100](https://github.com/foundry-rs/compilers/issues/100))

### Miscellaneous Tasks

- Release 0.3.16
- Remove main fn ([#101](https://github.com/foundry-rs/compilers/issues/101))

## [0.3.15](https://github.com/foundry-rs/compilers/releases/tag/v0.3.15) - 2024-04-12

### Dependencies

- [deps] Bump svm to 0.5 ([#97](https://github.com/foundry-rs/compilers/issues/97))

### Miscellaneous Tasks

- Release 0.3.15
- Derive `Clone` for `Project` ([#98](https://github.com/foundry-rs/compilers/issues/98))

## [0.3.14](https://github.com/foundry-rs/compilers/releases/tag/v0.3.14) - 2024-04-03

### Bug Fixes

- Set evmversion::cancun as default ([#94](https://github.com/foundry-rs/compilers/issues/94))

### Dependencies

- Bump alloy-core ([#96](https://github.com/foundry-rs/compilers/issues/96))

### Miscellaneous Tasks

- Release 0.3.14

## [0.3.13](https://github.com/foundry-rs/compilers/releases/tag/v0.3.13) - 2024-03-18

### Miscellaneous Tasks

- Release 0.3.13
- Svm04 ([#93](https://github.com/foundry-rs/compilers/issues/93))

## [0.3.12](https://github.com/foundry-rs/compilers/releases/tag/v0.3.12) - 2024-03-18

### Miscellaneous Tasks

- Release 0.3.12
- Update svm ([#92](https://github.com/foundry-rs/compilers/issues/92))

## [0.3.11](https://github.com/foundry-rs/compilers/releases/tag/v0.3.11) - 2024-03-13

### Miscellaneous Tasks

- Release 0.3.11

### Refactor

- Caching logic ([#90](https://github.com/foundry-rs/compilers/issues/90))

## [0.3.10](https://github.com/foundry-rs/compilers/releases/tag/v0.3.10) - 2024-03-11

### Features

- Use cached artifacts if solc config is almost the same ([#87](https://github.com/foundry-rs/compilers/issues/87))

### Miscellaneous Tasks

- Release 0.3.10

### Other

- Helper for `OutputSelection` ([#89](https://github.com/foundry-rs/compilers/issues/89))
- Add `CARGO_TERM_COLOR` env ([#86](https://github.com/foundry-rs/compilers/issues/86))

### Refactor

- Extra files logic ([#88](https://github.com/foundry-rs/compilers/issues/88))

## [0.3.9](https://github.com/foundry-rs/compilers/releases/tag/v0.3.9) - 2024-02-22

### Bug Fixes

- Account for Solc inexplicably not formatting the message ([#85](https://github.com/foundry-rs/compilers/issues/85))

### Miscellaneous Tasks

- Release 0.3.9

## [0.3.8](https://github.com/foundry-rs/compilers/releases/tag/v0.3.8) - 2024-02-22

### Bug Fixes

- Always treat errors as error ([#84](https://github.com/foundry-rs/compilers/issues/84))
- Make solc emit ir with extra_output_files=ir ([#82](https://github.com/foundry-rs/compilers/issues/82))

### Miscellaneous Tasks

- Release 0.3.8
- Use Path::new instead of PathBuf::from ([#83](https://github.com/foundry-rs/compilers/issues/83))

## [0.3.7](https://github.com/foundry-rs/compilers/releases/tag/v0.3.7) - 2024-02-20

### Bug Fixes

- Don't bother formatting old solc errors ([#81](https://github.com/foundry-rs/compilers/issues/81))
- Empty error message formatting ([#77](https://github.com/foundry-rs/compilers/issues/77))

### Miscellaneous Tasks

- Release 0.3.7
- Print compiler input as JSON in traces ([#79](https://github.com/foundry-rs/compilers/issues/79))
- Remove unused imports ([#80](https://github.com/foundry-rs/compilers/issues/80))
- Reduce trace output ([#78](https://github.com/foundry-rs/compilers/issues/78))

## [0.3.6](https://github.com/foundry-rs/compilers/releases/tag/v0.3.6) - 2024-02-13

### Miscellaneous Tasks

- Release 0.3.6

### Other

- Small flattener features ([#75](https://github.com/foundry-rs/compilers/issues/75))

## [0.3.5](https://github.com/foundry-rs/compilers/releases/tag/v0.3.5) - 2024-02-10

### Bug Fixes

- Fix `DoWhileStatement` AST ([#74](https://github.com/foundry-rs/compilers/issues/74))

### Miscellaneous Tasks

- Release 0.3.5

## [0.3.4](https://github.com/foundry-rs/compilers/releases/tag/v0.3.4) - 2024-02-09

### Dependencies

- Option to ignore warnings from dependencies in foundry.toml ([#69](https://github.com/foundry-rs/compilers/issues/69))

### Miscellaneous Tasks

- Release 0.3.4

## [0.3.3](https://github.com/foundry-rs/compilers/releases/tag/v0.3.3) - 2024-02-08

### Miscellaneous Tasks

- Release 0.3.3

### Other

- Helper method for `Libraries` ([#72](https://github.com/foundry-rs/compilers/issues/72))

## [0.3.2](https://github.com/foundry-rs/compilers/releases/tag/v0.3.2) - 2024-02-07

### Bug Fixes

- Also cleanup build info dir ([#71](https://github.com/foundry-rs/compilers/issues/71))

### Miscellaneous Tasks

- Release 0.3.2

## [0.3.1](https://github.com/foundry-rs/compilers/releases/tag/v0.3.1) - 2024-02-02

### Miscellaneous Tasks

- Release 0.3.1

### Other

- Flatten fix ([#68](https://github.com/foundry-rs/compilers/issues/68))

## [0.3.0](https://github.com/foundry-rs/compilers/releases/tag/v0.3.0) - 2024-01-31

### Dependencies

- Remove unnecessary dependencies ([#65](https://github.com/foundry-rs/compilers/issues/65))
- Bump to 0.8.24 in tests ([#59](https://github.com/foundry-rs/compilers/issues/59))

### Miscellaneous Tasks

- Release 0.3.0
- Enable some lints ([#64](https://github.com/foundry-rs/compilers/issues/64))
- Remove wasm cfgs ([#61](https://github.com/foundry-rs/compilers/issues/61))
- Add more tracing around spawning Solc ([#57](https://github.com/foundry-rs/compilers/issues/57))
- Rename output to into_output ([#56](https://github.com/foundry-rs/compilers/issues/56))
- Add some tracing ([#55](https://github.com/foundry-rs/compilers/issues/55))

### Other

- Flatten fixes ([#63](https://github.com/foundry-rs/compilers/issues/63))
- Update actions@checkout ([#66](https://github.com/foundry-rs/compilers/issues/66))
- Add concurrency to ci.yml ([#62](https://github.com/foundry-rs/compilers/issues/62))
- Fix tests name ([#60](https://github.com/foundry-rs/compilers/issues/60))

### Refactor

- Rewrite examples without wrapper functions and with no_run ([#58](https://github.com/foundry-rs/compilers/issues/58))

### Testing

- Ignore old solc version test ([#67](https://github.com/foundry-rs/compilers/issues/67))

## [0.2.5](https://github.com/foundry-rs/compilers/releases/tag/v0.2.5) - 2024-01-29

### Miscellaneous Tasks

- Release 0.2.5
- [clippy] Make clippy happy ([#54](https://github.com/foundry-rs/compilers/issues/54))

### Other

- New flattening impl ([#52](https://github.com/foundry-rs/compilers/issues/52))

## [0.2.4](https://github.com/foundry-rs/compilers/releases/tag/v0.2.4) - 2024-01-27

### Dependencies

- Bump svm builds ([#53](https://github.com/foundry-rs/compilers/issues/53))

### Miscellaneous Tasks

- Release 0.2.4

## [0.2.3](https://github.com/foundry-rs/compilers/releases/tag/v0.2.3) - 2024-01-26

### Features

- Add EVM version Cancun ([#51](https://github.com/foundry-rs/compilers/issues/51))

### Miscellaneous Tasks

- Release 0.2.3
- Add unreleased section to cliff.toml
- Add error severity fn helpers ([#48](https://github.com/foundry-rs/compilers/issues/48))

### Other

- Small fixes to typed AST ([#50](https://github.com/foundry-rs/compilers/issues/50))

## [0.2.2](https://github.com/foundry-rs/compilers/releases/tag/v0.2.2) - 2024-01-19

### Miscellaneous Tasks

- Release 0.2.2

### Other

- Rewrite dirty files discovery ([#45](https://github.com/foundry-rs/compilers/issues/45))

## [0.2.1](https://github.com/foundry-rs/compilers/releases/tag/v0.2.1) - 2024-01-10

### Miscellaneous Tasks

- Release 0.2.1
- Exclude useless directories
- Exclude useless directories

## [0.2.0](https://github.com/foundry-rs/compilers/releases/tag/v0.2.0) - 2024-01-10

### Dependencies

- [deps] Bump alloy ([#42](https://github.com/foundry-rs/compilers/issues/42))

### Miscellaneous Tasks

- Release 0.2.0

## [0.1.4](https://github.com/foundry-rs/compilers/releases/tag/v0.1.4) - 2024-01-06

### Bug Fixes

- Account for unicode width in error syntax highlighting ([#40](https://github.com/foundry-rs/compilers/issues/40))

### Miscellaneous Tasks

- Release 0.1.4

## [0.1.3](https://github.com/foundry-rs/compilers/releases/tag/v0.1.3) - 2024-01-05

### Features

- Add evmVersion to settings ([#41](https://github.com/foundry-rs/compilers/issues/41))
- Use Box<dyn> in sparse functions ([#39](https://github.com/foundry-rs/compilers/issues/39))

### Miscellaneous Tasks

- Release 0.1.3
- Clippies and such ([#38](https://github.com/foundry-rs/compilers/issues/38))
- Purge tracing imports ([#37](https://github.com/foundry-rs/compilers/issues/37))

## [0.1.2](https://github.com/foundry-rs/compilers/releases/tag/v0.1.2) - 2023-12-29

### Bug Fixes

- Create valid Standard JSON to verify for projects with symlinks ([#35](https://github.com/foundry-rs/compilers/issues/35))
- Create verifiable Standard JSON for projects with external files ([#36](https://github.com/foundry-rs/compilers/issues/36))

### Features

- Add more getter methods to bytecode structs ([#30](https://github.com/foundry-rs/compilers/issues/30))

### Miscellaneous Tasks

- Release 0.1.2
- Add `set_compiled_artifacts` to ProjectCompileOutput impl ([#33](https://github.com/foundry-rs/compilers/issues/33))

### Other

- Trim test matrix ([#32](https://github.com/foundry-rs/compilers/issues/32))

### Styling

- Update rustfmt config ([#31](https://github.com/foundry-rs/compilers/issues/31))

## [0.1.1](https://github.com/foundry-rs/compilers/releases/tag/v0.1.1) - 2023-11-23

### Bug Fixes

- Default Solidity language string ([#28](https://github.com/foundry-rs/compilers/issues/28))
- [`ci`] Put flags inside matrix correctly ([#20](https://github.com/foundry-rs/compilers/issues/20))

### Dependencies

- Bump Alloy
- Bump solc ([#21](https://github.com/foundry-rs/compilers/issues/21))

### Miscellaneous Tasks

- Release 0.1.1
- [meta] Update CODEOWNERS
- Remove LosslessAbi ([#27](https://github.com/foundry-rs/compilers/issues/27))

### Performance

- Don't prettify json when not necessary ([#24](https://github.com/foundry-rs/compilers/issues/24))

### Styling

- Toml
- More test in report/compiler.rs and Default trait for CompilerInput ([#19](https://github.com/foundry-rs/compilers/issues/19))

## [0.1.0](https://github.com/foundry-rs/compilers/releases/tag/v0.1.0) - 2023-11-07

### Bug Fixes

- Add changelog.sh ([#18](https://github.com/foundry-rs/compilers/issues/18))

### Dependencies

- Bump solang parser to 0.3.3 ([#11](https://github.com/foundry-rs/compilers/issues/11))
- Remove unneeded deps ([#4](https://github.com/foundry-rs/compilers/issues/4))

### Features

- [`ci`] Add unused deps workflow ([#15](https://github.com/foundry-rs/compilers/issues/15))
- Migration to Alloy ([#3](https://github.com/foundry-rs/compilers/issues/3))
- [`ci`] Add deny deps CI ([#6](https://github.com/foundry-rs/compilers/issues/6))
- [`ci`] Add & enable ci/cd ([#1](https://github.com/foundry-rs/compilers/issues/1))
- Move ethers-solc into foundry-compilers

### Miscellaneous Tasks

- Release 0.1.0
- Add missing cargo.toml fields + changelog tag ([#17](https://github.com/foundry-rs/compilers/issues/17))
- Add missing telegram url ([#14](https://github.com/foundry-rs/compilers/issues/14))
- Remove alloy-dyn-abi as its an unused dep ([#12](https://github.com/foundry-rs/compilers/issues/12))
- Make clippy happy ([#10](https://github.com/foundry-rs/compilers/issues/10))
- Run ci on main ([#5](https://github.com/foundry-rs/compilers/issues/5))
- Add more files to gitignore ([#2](https://github.com/foundry-rs/compilers/issues/2))
- Correct readme

### Other

- Repo improvements ([#13](https://github.com/foundry-rs/compilers/issues/13))


<!-- generated by git-cliff -->
