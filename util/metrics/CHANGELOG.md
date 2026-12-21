# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Add low-cardinality single-writer tx-pool authority, `ReorgGate`, direct
  request-gate, descendant-index, pipeline-residency, outbox, VM CPU-time
  budget/calibration/cooldown, relay mailbox/reset, and dropped-notification
  (`ckb_notify_transaction_dropped`) metrics.

## [1.2.2](https://github.com/nervosnetwork/ckb/compare/ckb-metrics-v1.2.1...ckb-metrics-v1.2.2) - 2026-07-28

### Fixed

- Fix/unbounded memory growth (#5292) (by @chenyukang)

### Contributors

- @chenyukang

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-metrics-v1.2.0...ckb-metrics-v1.2.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-metrics-v1.1.1...ckb-metrics-v1.2.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Contributors

- @doitian

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-metrics-v1.0.0...ckb-metrics-v1.1.0) - 2025-12-10

### Added

- add metrics
