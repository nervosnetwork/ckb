# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- Drop transaction notifications immediately when a bounded service or subscriber
  channel is full instead of retaining a send task up to `notify_tx_timeout`,
  and export omitted handoffs via `ckb_notify_transaction_dropped`.

## [1.1.2](https://github.com/nervosnetwork/ckb/compare/ckb-notify-v1.1.1...ckb-notify-v1.1.2) - 2026-09-28

### Removed

- remove network alert module (#5304) (by @chenyukang)

### Contributors

- @chenyukang

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-notify-v1.1.0...ckb-notify-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-notify-v1.0.2...ckb-notify-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- implement logs subscription ([#5092](https://github.com/nervosnetwork/ckb/pull/5092)) (by @Officeyutong)

### Contributors

- @Officeyutong
- @doitian

## [1.0.1](https://github.com/nervosnetwork/ckb/compare/ckb-notify-v1.0.0...ckb-notify-v1.0.1) - 2025-12-10

### Other

- Add documentation for module-level TODO(doc) markers
