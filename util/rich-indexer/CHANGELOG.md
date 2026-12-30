# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.5](https://github.com/nervosnetwork/ckb/compare/ckb-rich-indexer-v1.1.4...ckb-rich-indexer-v1.1.5) - 2026-12-28

### Changed

- *(test)* move inline unit tests into dedicated modules (by @chenyukang)

### Contributors

- @chenyukang

## [1.1.4](https://github.com/nervosnetwork/ckb/compare/ckb-rich-indexer-v1.1.3...ckb-rich-indexer-v1.1.4) - 2026-09-28

### Fixed

- *(rich-indexer)* skip empty spent-cell resets (#5300) (by @chenyukang)

### Contributors

- @chenyukang

## [1.1.3](https://github.com/nervosnetwork/ckb/compare/ckb-rich-indexer-v1.1.2...ckb-rich-indexer-v1.1.3) - 2026-07-28

### Changed

- Change break to continue in transaction input loop (#5245) (by @eval-exec)

### Fixed

- Rich-indexer tx-pool overlay misbinds filtered cell-query parameters and can hide live cells (by @zhangsoledad)
- rich-indexer rollback can delete still-referenced type-script rows and hide live cells (by @zhangsoledad)

### Contributors

- @zhangsoledad
- @eval-exec

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-rich-indexer-v1.1.1...ckb-rich-indexer-v1.1.2) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)
- Record tip metrics (#5078) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-rich-indexer-v1.1.0...ckb-rich-indexer-v1.1.1) - 2026-04-24

### Fixed

- preserve leading zero bytes and handle all-0xFF overflow in rich-indexer prefix search upper bound (#5166) (by @Copilot)

### Contributors

- @Copilot

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-rich-indexer-v1.0.2...ckb-rich-indexer-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-rich-indexer-v1.0.0...ckb-rich-indexer-v1.0.1) - 2025-12-10

### Other

- remove unpack use on other crate
