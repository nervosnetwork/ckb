# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.3](https://github.com/nervosnetwork/ckb/compare/ckb-store-v1.1.2...ckb-store-v1.1.3) - 2026-12-28

### Fixed

- harden network, relay, tx-pool, and light-client validation paths (by @zhangsoledad)
- *(light-client)* avoid loading block bodies in proof responses (by @eval-exec)
- *(chain)* update canonical epoch index only after fork becomes main chain (by @Officeyutong)

### Contributors

- @zhangsoledad
- @eval-exec
- @Officeyutong

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-store-v1.1.1...ckb-store-v1.1.2) - 2026-09-28

### Changed

- *(deps)* bump the all-dependencies group across 1 directory with 1 update (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-store-v1.1.0...ckb-store-v1.1.1) - 2026-06-08

### Changed

- validate freezer hash lookups (#5222) (by @chenyukang)
- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @chenyukang
- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-store-v1.0.2...ckb-store-v1.1.0) - 2026-03-02

### Added

- add Terminal module for CKB-TUI data provision ([#4989](https://github.com/nervosnetwork/ckb/pull/4989)) (by @zhangsoledad)
- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @zhangsoledad
- @doitian
- @eval-exec

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-store-v1.0.0...ckb-store-v1.0.1) - 2025-12-10

### Other

- Add documentation for shared and store module TODO(doc) markers
- Add documentation for module-level TODO(doc) markers
- remove unpack use on other crate
