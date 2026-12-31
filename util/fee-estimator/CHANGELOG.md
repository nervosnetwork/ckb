# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.3](https://github.com/nervosnetwork/ckb/compare/ckb-fee-estimator-v1.1.2...ckb-fee-estimator-v1.1.3) - 2026-12-28

### Changed

- *(test)* move inline unit tests into dedicated modules (by @chenyukang)

### Contributors

- @chenyukang

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-fee-estimator-v1.1.1...ckb-fee-estimator-v1.1.2) - 2026-07-28

### Fixed

- Fix clippy and format issues (#5263) (by @chenyukang)
- bound failed tx accounting to estimator window in confirmation fraction (by @eval-exec)
- cap fee estimator bucket index (#5248) (by @chenyukang)

### Contributors

- @chenyukang
- @eval-exec

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-fee-estimator-v1.1.0...ckb-fee-estimator-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-fee-estimator-v1.0.1...ckb-fee-estimator-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Contributors

- @doitian
