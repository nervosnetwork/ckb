# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.2](https://github.com/nervosnetwork/ckb/compare/ckb-launcher-v1.3.1...ckb-launcher-v1.3.2) - 2026-12-28

### Fixed

- *(network)* enforce per-protocol decoded payload limits (by @eval-exec)

### Contributors

- @eval-exec

## [1.3.1](https://github.com/nervosnetwork/ckb/compare/ckb-launcher-v1.3.0...ckb-launcher-v1.3.1) - 2026-09-28

### Removed

- remove network alert module (#5304) (by @chenyukang)

### Contributors

- @chenyukang

## [1.3.0](https://github.com/nervosnetwork/ckb/compare/ckb-launcher-v1.2.1...ckb-launcher-v1.3.0) - 2026-07-28

### Added

- add bearer token authentication for miner notify mode (#5257) (by @zhangsoledad)

### Contributors

- @zhangsoledad

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-launcher-v1.2.0...ckb-launcher-v1.2.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-launcher-v1.1.1...ckb-launcher-v1.2.0) - 2026-03-02

### Added

- add Terminal module for CKB-TUI data provision ([#4989](https://github.com/nervosnetwork/ckb/pull/4989)) (by @zhangsoledad)
- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @zhangsoledad
- @doitian
- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-launcher-v1.0.0...ckb-launcher-v1.1.0) - 2025-12-10

### Added

- relay use async send msg
- disabale compress on filter

### Other

- support config onion service port by `onion_external_port`
- Change MultiAddr to Multiaddr
- Apply code readbility suggestion
- add onion service configuration options
- add onion/tor dependencies
