# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Add `resolve_block_transactions` to resolve an ordered block against a
  stable parent view with bounded reuse of unspent dependencies.
- Add `parse_dep_group_data`, `Reject::is_verification_interrupted`,
  `TransactionView::try_into_compact`, `UncleBlockView::try_into_compact`, and
  borrowed packed input/proposal/block-transaction iterators.

### Changed

- **Breaking (SemVer-major):** Add `Reject::ExcessiveVerifyTime` to the
  non-`#[non_exhaustive]` `Reject` enum for retryable network VM CPU-time
  budget refusals.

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
