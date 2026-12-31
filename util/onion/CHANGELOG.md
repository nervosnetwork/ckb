# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.2.1](https://github.com/nervosnetwork/ckb/compare/ckb-onion-v1.2.0...ckb-onion-v1.2.1) - 2026-12-28

### Changed

- *(test)* move inline unit tests into dedicated modules (by @chenyukang)

### Contributors

- @chenyukang

## [1.2.0](https://github.com/nervosnetwork/ckb/compare/ckb-onion-v1.1.1...ckb-onion-v1.2.0) - 2026-07-28

### Added

- *(network/onion)* detect liveness via TcpStream close (#5168) (by @jetjinser)

### Changed

- replace torut with manual implementation (#5271) (by @jetjinser)

### Contributors

- @jetjinser

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-onion-v1.1.0...ckb-onion-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-onion-v1.0.1...ckb-onion-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Changed

- Upgrade rust-toolchain from 1.85.0 to 1.92.0 ([#4993](https://github.com/nervosnetwork/ckb/pull/4993)) (by @eval-exec)

### Contributors

- @doitian
- @eval-exec

## [1.0.0](https://github.com/nervosnetwork/ckb/releases/tag/ckb-onion-v1.0.0) - 2025-12-10

### Added

- add onion crate for Tor integration

### Other

- impl review advice
- fix indicatif api changes
- Fix ubuntu integration missing go env, fix clippy warning on windows
- support config onion service port by `onion_external_port`
- Change MultiAddr to Multiaddr
- Apply code readbility suggestion
