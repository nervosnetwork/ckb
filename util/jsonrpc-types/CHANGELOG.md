# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0](https://github.com/nervosnetwork/ckb/compare/ckb-jsonrpc-types-v1.2.1...ckb-jsonrpc-types-v1.3.0) - 2026-12-28

### Added

- *(tx-pool)* bound network and dry-run verification CPU time (by @zhangsoledad)

### Changed

- *(test)* move inline unit tests into dedicated modules (by @chenyukang)
- *(deps)* upgrade faster-hex to 2.0 (#5381) (by @zhangsoledad)
- *(deps)* upgrade faster-hex to 1.0 (#5339) (by @zhangsoledad)

### Fixed

- *(tx-pool)* handle transaction verification panics (by @mohanson)
- *(script)* use strict validation mode in tx pool and update ckb-vm to 0.24.16 (by @mohanson)

### Contributors

- @mohanson
- @chenyukang
- @zhangsoledad

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-jsonrpc-types-v1.2.0...ckb-jsonrpc-types-v1.2.1) - 2026-09-28

### Removed

- remove network alert module (#5304) (by @chenyukang)

### Contributors

- @chenyukang

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-jsonrpc-types-v1.1.2...ckb-jsonrpc-types-v1.2.0) - 2026-07-28

### Added

- *(rpc)* include block hash in live cell response (#5269) (by @quake)

### Contributors

- @quake

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-jsonrpc-types-v1.1.1...ckb-jsonrpc-types-v1.1.2) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Fixed

- fix some comments to improve readability (#5209) (by @caltechustc)

### Contributors

- @caltechustc
- @eval-exec

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-jsonrpc-types-v1.1.0...ckb-jsonrpc-types-v1.1.1) - 2026-03-08

### Changed

- update `schemars` to version 1 ([#5128](https://github.com/nervosnetwork/ckb/pull/5128)) (by @Officeyutong)

### Contributors

- @Officeyutong

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-jsonrpc-types-v1.0.2...ckb-jsonrpc-types-v1.1.0) - 2026-03-02

### Added

- add Terminal module for CKB-TUI data provision ([#4989](https://github.com/nervosnetwork/ckb/pull/4989)) (by @zhangsoledad)
- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- implement logs subscription ([#5092](https://github.com/nervosnetwork/ckb/pull/5092)) (by @Officeyutong)
- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @zhangsoledad
- @Officeyutong
- @doitian
- @eval-exec

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-jsonrpc-types-v1.0.0...ckb-jsonrpc-types-v1.0.1) - 2025-12-10

### Other

- Merge pull request #5007 from driftluo/remove-unpack-on-other-crate
- remove unpack use on other crate
