# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-db-migration-v1.1.1...ckb-db-migration-v1.1.2) - 2026-12-28

### Fixed

- close sync, tx-pool, and epoch index gaps (by @zhangsoledad)

### Contributors

- @zhangsoledad

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-db-migration-v1.1.0...ckb-db-migration-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-db-migration-v1.0.2...ckb-db-migration-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Enhance `ckb export/import` subcommand with range and verifier selection ([#4924](https://github.com/nervosnetwork/ckb/pull/4924)) (by @eval-exec)
- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @eval-exec
- @doitian

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-db-migration-v1.0.0...ckb-db-migration-v1.0.1) - 2025-12-10

### Other

- Add documentation for remaining TODO(doc) markers in smaller modules
- fix indicatif api changes
