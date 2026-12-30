# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.2](https://github.com/nervosnetwork/ckb/compare/ckb-chain-v1.3.1...ckb-chain-v1.3.2) - 2026-12-28

### Fixed

- *(chain)* update canonical epoch index only after fork becomes main chain (by @Officeyutong)

### Contributors

- @Officeyutong

## [1.3.1](https://github.com/nervosnetwork/ckb/compare/ckb-chain-v1.3.0...ckb-chain-v1.3.1) - 2026-09-28

### Changed

- Merge tag 'v0.210.0' into develop (by @eval-exec)

### Fixed

- restore verification docs and sync progress reporting (#5336) (by @zhangsoledad)
- prevent overflow in various calculations and add validation  (#5325) (by @chenyukang)

### Contributors

- @zhangsoledad
- @eval-exec
- @chenyukang

## [1.3.0](https://github.com/nervosnetwork/ckb/compare/ckb-chain-v1.2.2...ckb-chain-v1.3.0) - 2026-07-28

### Added

- add bearer token authentication for miner notify mode (#5257) (by @zhangsoledad)

### Contributors

- @zhangsoledad

## [1.2.2](https://github.com/nervosnetwork/ckb/compare/ckb-chain-v1.2.1...ckb-chain-v1.2.2) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Fixed

- fix overflows (by @chenyukang)
- improve timeout assertion message in test_package_txs_with_deps (#5211) (by @chenyukang)

### Contributors

- @chenyukang
- @eval-exec

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-chain-v1.2.0...ckb-chain-v1.2.1) - 2026-04-24

### Fixed

- overhaul proposal selection and prioritization logic (#5023) (by @zhangsoledad)

### Contributors

- @zhangsoledad

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-chain-v1.1.1...ckb-chain-v1.2.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-chain-v1.0.0...ckb-chain-v1.1.0) - 2025-12-10

### Added

- relay use async send msg
