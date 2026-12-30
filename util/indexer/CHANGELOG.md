# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.2.2](https://github.com/nervosnetwork/ckb/compare/ckb-indexer-v1.2.1...ckb-indexer-v1.2.2) - 2026-12-30

### Changed

- *(deps)* upgrade faster-hex to 2.1 and optimize hex codec paths (#5410) (by @zhangsoledad)

### Fixed

- *(indexer)* delete consumed out point records on rollback (#5457) (by @Ali-Karaki)
- *(indexer)* exclude script length range upper bound in capacity query (#5414) (by @chenyukang)

### Contributors

- @Ali-Karaki
- @chenyukang
- @zhangsoledad

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-indexer-v1.2.0...ckb-indexer-v1.2.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-indexer-v1.1.0...ckb-indexer-v1.2.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-indexer-v1.0.1...ckb-indexer-v1.1.0) - 2025-12-18

### Added

- add default time cost limit on indexer rpc (by @driftluo) - #5012

### Contributors

* @driftluo

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-indexer-v1.0.0...ckb-indexer-v1.0.1) - 2025-12-10

### Other

- remove unpack use on other crate
