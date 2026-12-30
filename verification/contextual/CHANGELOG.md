# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-verification-contextual-v1.2.0...ckb-verification-contextual-v1.2.1) - 2026-12-28

### Changed

- record why the tx verification cache is not hardfork bound (by @chenyukang)

### Fixed

- close sync, tx-pool, and epoch index gaps (by @zhangsoledad)

### Contributors

- @zhangsoledad
- @chenyukang

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-verification-contextual-v1.1.1...ckb-verification-contextual-v1.2.0) - 2026-08-05

### Changed

- Adapt to the `ckb-verification` cache API change that removed the `EntryCache`
  suspend status; import the new `VerifyCacheKey` / `CachedScriptCycles` /
  `FetchedTxVerificationCache` / `TxVerificationCacheLookup` types from
  `ckb_verification::cache` ([#5262](https://github.com/nervosnetwork/ckb/pull/5262)).

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-verification-contextual-v1.1.0...ckb-verification-contextual-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-verification-contextual-v1.0.2...ckb-verification-contextual-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Contributors

- @doitian

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-verification-contextual-v1.0.0...ckb-verification-contextual-v1.0.1) - 2025-12-10

### Other

- update Cargo.toml dependencies
