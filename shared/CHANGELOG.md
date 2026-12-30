# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-shared-v1.1.3...ckb-shared-v1.2.0) - 2026-12-28

### Added

- *(tx-pool)* bound network and dry-run verification CPU time (by @zhangsoledad)

### Fixed

- *(shared)* keep header lookups consistent across cache moves (by @zhangsoledad)
- close sync, tx-pool, and epoch index gaps (by @zhangsoledad)
- *(shared)* make HeaderMap backend promotion safe under concurrent access (by @Officeyutong)

### Contributors

- @zhangsoledad
- @Officeyutong

## [1.1.3](https://github.com/nervosnetwork/ckb/compare/ckb-shared-v1.1.2...ckb-shared-v1.1.3) - 2026-09-28

### Fixed

- restore verification docs and sync progress reporting (#5336) (by @zhangsoledad)

### Contributors

- @zhangsoledad

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-shared-v1.1.1...ckb-shared-v1.1.2) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-shared-v1.1.0...ckb-shared-v1.1.1) - 2026-04-24

### Fixed

- ensure temporary directories are cleaned up after tests (#5163) (by @jetjinser)

### Contributors

- @jetjinser

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-shared-v1.0.2...ckb-shared-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-shared-v1.0.0...ckb-shared-v1.0.1) - 2025-12-10

### Other

- Add documentation for shared and store module TODO(doc) markers
- Add documentation for module-level TODO(doc) markers
