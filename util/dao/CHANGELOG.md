# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.3](https://github.com/nervosnetwork/ckb/compare/ckb-dao-v1.1.2...ckb-dao-v1.1.3) - 2026-12-28

### Changed

- *(test)* move inline unit tests into dedicated modules (by @chenyukang)

### Fixed

- *(chain)* update canonical epoch index only after fork becomes main chain (by @Officeyutong)

### Contributors

- @chenyukang
- @Officeyutong

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-dao-v1.1.1...ckb-dao-v1.1.2) - 2026-07-28

### Changed

- enhance DAO maximum withdraw calculation truncates (by @zhangsoledad)

### Contributors

- @zhangsoledad

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-dao-v1.1.0...ckb-dao-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Fixed

- fix clippy (#5230) (by @chenyukang)
- fix overflows (by @chenyukang)

### Contributors

- @chenyukang
- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-dao-v1.0.2...ckb-dao-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-dao-v1.0.0...ckb-dao-v1.0.1) - 2025-12-10

### Other

- remove unpack use on other crate
