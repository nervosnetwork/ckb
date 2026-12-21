# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- **Breaking (SemVer-major):** Replace `VerifyCacheKey`,
  `FetchedTxVerificationCache`, `TxVerificationCacheLookup`,
  `CachedScriptCycles`, `Suspended`, `FeeCalculator`, and
  `ContextualTransactionVerifier::{new_with_cached_script_cycles, verify, verify_with_pause}`
  with the sealed `PreparedScriptVerification` / `ScriptVerificationProof` /
  `TxVerificationCacheKey` verification API.
- Shard `TxVerificationCache` into 64 hash buckets to eliminate global write-lock
  contention across concurrent pool workers, template refreshes and block
  verification, and skip Rayon dispatch on warm blocks whose scripts are already
  cached.
- Defer script preparation to uncached verification runs and seal
  `PreparedScriptVerification` inside `ckb-verification`.

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-verification-v1.2.0...ckb-verification-v1.2.1) - 2026-09-28

### Changed

- Merge tag 'v0.210.0' into develop (by @eval-exec)

### Fixed

- restore verification docs and sync progress reporting (#5336) (by @zhangsoledad)
- prevent overflow in various calculations and add validation  (#5325) (by @chenyukang)

### Contributors

- @zhangsoledad
- @eval-exec
- @chenyukang

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-verification-v1.1.1...ckb-verification-v1.2.0) - 2026-07-28

### Added

- *(script)* remove the code that suspend and resume the scheduler via a fully suspended state (#5262) (by @mohanson)

### Changed

- cargo fmt --all (#5255) (by @eval-exec)

### Fixed

- add dao output data mismatch verification (#5285) (by @chenyukang)
- Fix some public security issues (#5219) (by @Officeyutong)

### Contributors

- @chenyukang
- @mohanson
- @Officeyutong
- @eval-exec

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-verification-v1.1.0...ckb-verification-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Fixed

- fix overflows (by @chenyukang)

### Contributors

- @chenyukang
- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-verification-v1.0.2...ckb-verification-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-verification-v1.0.0...ckb-verification-v1.0.1) - 2025-12-10

### Other

- remove unpack use on other crate
