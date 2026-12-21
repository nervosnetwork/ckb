# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- **Breaking (SemVer-major):** Rewrite `ProposalTable` and `ProposalView` around
  immutable structural sharing (`imbl`) with fallible `ProposalTable::new`,
  incremental successor transitions, and exact proposal-window status lookups;
  remove `ProposalTable::all`, `ProposalView::gap`, and `ProposalView::set`, and
  update `ProposalTable::finalize` to return removed/status-change deltas.

## [1.1.1](https://github.com/nervosnetwork/ckb/compare/ckb-proposal-table-v1.1.0...ckb-proposal-table-v1.1.1) - 2026-06-08

### Changed

- [rust-toolchain] Upgrade Rust toolchain to 1.95.0 (#5175) (by @eval-exec)

### Contributors

- @eval-exec

## [1.1.0](https://github.com/nervosnetwork/ckb/compare/ckb-proposal-table-v1.0.1...ckb-proposal-table-v1.1.0) - 2026-03-02

### Added

- bump crates MSRV to 1.92.0 ([#5076](https://github.com/nervosnetwork/ckb/pull/5076)) (by @doitian)

### Contributors

- @doitian
