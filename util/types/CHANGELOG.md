# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-types-v1.1.4...ckb-types-v1.2.0) - 2026-12-28

### Added

- *(tx-pool)* bound network and dry-run verification CPU time (by @zhangsoledad)

### Changed

- *(test)* move inline unit tests into dedicated modules (by @chenyukang)

### Fixed

- *(tx-pool)* handle transaction verification panics (by @mohanson)
- *(types)* prefill colliding non-cellbase ProposalShortIds in CompactBlock::build_from_block (by @eval-exec)
- harden network, relay, tx-pool, and light-client validation paths (by @zhangsoledad)
- *(relay)* refetch txs after sender ban or rejected witness variants (by @Officeyutong)
- close sync, tx-pool, and epoch index gaps (by @zhangsoledad)
- *(script)* use strict validation mode in tx pool and update ckb-vm to 0.24.16 (by @mohanson)
- *(types)* harden total difficulty and MMR merge checks (by @eval-exec)
- *(types)* use checked arithmetic when merging header digests (by @eval-exec)

### Contributors

- @mohanson
- @eval-exec
- @chenyukang
- @zhangsoledad
- @Officeyutong

## [1.1.4](https://github.com/nervosnetwork/ckb/compare/ckb-types-v1.1.3...ckb-types-v1.1.4) - 2026-09-28

### Fixed

- prevent overflow in various calculations and add validation  (#5325) (by @chenyukang)

### Contributors

- @chenyukang

## [1.1.3](https://github.com/nervosnetwork/ckb/compare/ckb-types-v1.1.2...ckb-types-v1.1.3) - 2026-07-28

### Changed

- cargo fmt --all (#5255) (by @eval-exec)

### Fixed

- add dao output data mismatch verification (#5285) (by @chenyukang)

### Contributors

- @chenyukang
- @eval-exec

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-types-v1.1.1...ckb-types-v1.1.2) - 2026-06-08

### Changed

- Merge commit from fork (by @zhangsoledad)
- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @zhangsoledad
- @eval-exec

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-types-v1.1.0...ckb-types-v1.1.1) - 2026-04-24

### Fixed

- overhaul proposal selection and prioritization logic (#5023) (by @zhangsoledad)

### Contributors

- @zhangsoledad

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-types-v1.0.2...ckb-types-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-types-v1.0.0...ckb-types-v1.0.1) - 2025-12-10

### Other

- Address review feedback on documentation
- Add documentation for util/types/src/core/extras.rs TODO(doc) markers
- Add documentation for util/types/src/core/cell.rs TODO(doc) markers
- Add documentation for remaining TODO(doc) markers in smaller modules
- Add documentation for module-level TODO(doc) markers
