.DEFAULT_GOAL:=help
SHELL = /bin/sh
MOLC    := moleculec
MOLC_VERSION := 0.9.2
VERBOSE := $(if ${CI},--verbose,)
CLIPPY_OPTS := -D warnings -D clippy::clone_on_ref_ptr -D clippy::redundant_clone -D clippy::enum_glob_use -D clippy::fallible_impl_from \
	-A clippy::mutable_key_type -A clippy::upper_case_acronyms -A clippy::needless_return
CKB_TEST_ARGS ?=
CKB_FEATURES ?= deadlock_detection,with_sentry
ALL_FEATURES := deadlock_detection,with_sentry,with_dns_seeding,profiling,march-native
CKB_BENCH_FEATURES ?= ci
CKB_BUILD_TARGET ?=
INTEGRATION_RUST_LOG ?=
CARGO_TARGET_DIR ?= $(shell pwd)/target
BINARY_NAME ?= ckb
COV_PROFRAW_DIR = ${CARGO_TARGET_DIR}/cov
GRCOV_OUTPUT ?= lcov.info
GRCOV_EXCL_START = ^\s*(((log|ckg_logger)::)?(trace|debug|info|warn|error)|(debug_)?assert(_eq|_ne|_error_eq))!\($$
GRCOV_EXCL_STOP  = ^\s*\)(;)?$$
GRCOV_EXCL_LINE = \s*(((log|ckg_logger)::)?(trace|debug|info|warn|error)|(debug_)?assert(_eq|_ne|_error_eq))!\(.*\)(;)?$$

##@ Testing
DST_SYNC := relayer::tests::turmoil::
DST_MATRIX := $(DST_SYNC)failover::sync_relay_failover_matrix
DST_TRACE_LOAD := $(DST_SYNC)trace_case::protocol_traces_under_load
DST_TRACE_SOAK := $(DST_SYNC)trace_case::seeded_protocol_soak
DST_FANOUT := $(DST_SYNC)failover::continuous::soak::ten_node_teardown
DST_RUNNER_LOAD := standalone_runner_replays_under_load
# The P2P workflow runs the CLI suite serially and these stress tests separately.
DST_HEAVY := (package(=ckb-dst) & (binary(=cli) | (binary(=runner) & test(=$(DST_RUNNER_LOAD))))) | \
             (package(=ckb-sync) & (test(=$(DST_MATRIX)) | test(=$(DST_TRACE_LOAD)) | test(=$(DST_TRACE_SOAK)) | test(=$(DST_FANOUT))))
DST_EXPLORE := explore::
DST_CORPUS := $(addprefix $(DST_EXPLORE),replay_ corpus_)
DST_REPLAY := replay:: $(DST_CORPUS)
DST_TRACES := trace_case::regression_traces relay_consumes_unknown_parents_after_disconnect failover:: seeded_two_nodes_replay_across_processes sync_and_relay_node_replays_across_processes relay_simulation_replays_across_processes sync_simulation_replays_across_processes
DST_SERVICE := two_node_trace_ two_simulated_nodes_ simulated_node_persists_ simulated_node_cleans_ sync_and_relay_complete_ sync_recovers_ sync_retries_lost_
DST_EXPERIMENT := controlled_block_sync_replays_across_processes

.PHONY: test-dst-p2p test-dst-p2p-fast test-dst-p2p-replay test-dst-p2p-traces test-dst-p2p-integration test-dst-p2p-experimental
test-dst-p2p: ## Run all P2P simulation layers sequentially
	$(MAKE) test-dst-p2p-fast
	$(MAKE) test-dst-p2p-replay
	$(MAKE) test-dst-p2p-traces
	$(MAKE) test-dst-p2p-integration
	$(MAKE) test-dst-p2p-experimental
	$(MAKE) test-dst-p2p-explore

.PHONY: test-dst-p2p-explore
test-dst-p2p-explore: ## Generate seeded Sync and Relay faults and check recovery
	cargo test -p ckb-sync --lib $(DST_SYNC)$(DST_EXPLORE) -- --test-threads=1 $(foreach t,$(DST_CORPUS),--skip $(DST_SYNC)$(t))

.PHONY: test-dst-p2p-load
test-dst-p2p-load: ## Compare fresh runner processes while four scenarios run concurrently
	cargo test --locked -p ckb-dst --test runner -- --exact $(DST_RUNNER_LOAD) --ignored --nocapture

.PHONY: test-dst-p2p-matrix
test-dst-p2p-matrix: ## Exercise the full Sync and Relay failover matrix
	cargo test --locked -p ckb-sync --lib -- --exact $(DST_MATRIX) --ignored --nocapture

.PHONY: test-dst-p2p-trace-load
test-dst-p2p-trace-load: ## Compare four protocol traces across eight concurrent rounds
	cargo test --locked -p ckb-sync --lib -- --exact $(DST_TRACE_LOAD) --ignored --nocapture

.PHONY: test-dst-p2p-trace-soak
test-dst-p2p-trace-soak: ## Explore seeded failover and delayed Relay callbacks across processes
	cargo test --locked -p ckb-sync --lib -- --exact $(DST_TRACE_SOAK) --ignored --nocapture

.PHONY: test-dst-p2p-fanout-soak
test-dst-p2p-fanout-soak: ## Check ten-node teardown across ten seeds in one process
	cargo test --locked -p ckb-sync --lib -- --exact $(DST_FANOUT) --ignored --nocapture

.PHONY: test-dst-p2p-soak
test-dst-p2p-soak: ## Check resource growth across fixed and mixed three-node simulations in one process
	cargo run -p ckb-dst -- --soak 64 7
	cargo run -p ckb-dst -- --soak-mixed 32 7

test-dst-p2p-fast: ## Check clocks, peer selection and protocol handlers
	cargo run --locked -p ckb-dst -- check-isolation
	cargo test -p ckb-dst --bin ckb-dst soak::tests
	cargo test -p ckb-tx-pool --lib service::tests::
	cargo test -p ckb-tx-pool --features simulation --lib service::tests::
	cargo test -p ckb-systemtime --features simulation --lib simulation_tests:: -- --test-threads=1
	cargo test -p ckb-shared --features simulation --lib spills_headers_in_single_thread_simulation -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib -- --test-threads=1 simulation_rng_tests:: network::simulation_lifecycle::
	cargo test -p ckb-network --features turmoil-transport --lib simulation_test_process:: -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib protocols::discovery::addr::simulation_tests:: -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib protocols::discovery::tests::simulation_session_order -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib protocols::identify::tests::simulation_timeout_order -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib protocols::ping::simulation_tests:: -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib peer_registry::simulation_tests:: -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib services::outbound_peer::simulation_tests:: -- --test-threads=1
	cargo test -p ckb-network --features turmoil-transport --lib simulated_seed_repeats_address_selection -- --test-threads=1
	cargo test -p ckb-sync --lib -- --test-threads=1 $(DST_SYNC) \
		synchronizer::block_fetch_cmd_tests:: tests::types::inflight_noops_do_not_read_the_clock \
		$(foreach t,$(DST_EXPLORE) $(DST_REPLAY) $(DST_TRACES) $(DST_SERVICE) $(DST_EXPERIMENT),--skip $(DST_SYNC)$(t))
	cargo test -p ckb-sync --features simulation --test simulation_api
	cargo test -p ckb-dst --test runner -- standalone_runner_rejects_invalid checkpoints_ runner_failure_requires_comparable_evidence

test-dst-p2p-replay: ## Replay recorded sessions and the regression corpus
	cargo test -p ckb-sync --lib -- --test-threads=1 $(addprefix $(DST_SYNC),$(DST_REPLAY))
	cargo test --locked -p ckb-dst --bin ckb-dst tools::
	cargo test --locked -p ckb-dst --test cli -- --include-ignored --test-threads=1

test-dst-p2p-traces: ## Compare selected events from independent seeded runs
	cargo test -p ckb-sync --lib -- --test-threads=1 $(addprefix $(DST_SYNC),$(DST_TRACES))

test-dst-p2p-integration: ## Exercise Tentacle, services and the standalone runner
	cargo test -p ckb-network --features turmoil-transport --lib protocols::tests::turmoil:: -- --test-threads=1
	cargo test -p ckb-sync --lib -- --test-threads=1 $(addprefix $(DST_SYNC),$(DST_SERVICE)) relayer::tests::tentacle_turmoil::
	cargo test -p ckb-dst --test runner -- --test-threads=1 standalone_runner_exercises_p2p_scenarios standalone_runner_exercises_mixed_forks standalone_runner_releases_temporary_databases protocol_trace

test-dst-p2p-experimental: ## Check the controlled block queue model separately
	cargo test -p ckb-sync --lib $(DST_SYNC)$(DST_EXPERIMENT) -- --test-threads=1

.PHONY: doc-test
doc-test: ## Run doc tests
	cargo test --all --doc

.PHONY: cli-test
cli-test: prod # Run ckb command line usage bats test
	./ckb-bin/src/tests/bats_tests/cli_test.sh

.PHONY: test
test: ## Run workspace tests including ignored tests except dedicated DST workloads
	cargo nextest run ${VERBOSE} --features ${CKB_FEATURES} --workspace --no-fail-fast --hide-progress-bar --success-output immediate-final --failure-output immediate-final --run-ignored all -E 'not ($(DST_HEAVY))'
	$(MAKE) doc-test

.PHONY: quick-test
quick-test: ## Run all tests, excluding some tests can be time-consuming to execute (tagged with [ignore])
	cargo nextest run ${VERBOSE} --features ${CKB_FEATURES} --workspace --no-fail-fast --hide-progress-bar --success-output immediate-final --failure-output immediate-final --run-ignored default
	$(MAKE) doc-test

.PHONY: cov-install-tools
cov-install-tools:
	rustup component add llvm-tools-preview --toolchain nightly-2022-03-22
	grcov --version || cargo +nightly-2022-03-22 install grcov

.PHONY: cov-collect-data
cov-collect-data:
	RUSTUP_TOOLCHAIN=nightly-2022-03-22 \
	grcov "${COV_PROFRAW_DIR}" --binary-path "${CARGO_TARGET_DIR}/debug/" \
		-s . -t lcov --branch --ignore-not-existing --ignore "/*" \
		--ignore "*/tests/*" \
		--ignore "*/tests.rs" \
		--ignore "*/generated/*" \
		--excl-br-start "${GRCOV_EXCL_START}" --excl-br-stop "${GRCOV_EXCL_STOP}" \
		--excl-start    "${GRCOV_EXCL_START}" --excl-stop    "${GRCOV_EXCL_STOP}" \
		--excl-br-line  "${GRCOV_EXCL_LINE}" \
		--excl-line     "${GRCOV_EXCL_LINE}" \
		-o "${GRCOV_OUTPUT}"

.PHONY: cov-gen-report
cov-gen-report:
	genhtml -o "$(GRCOV_OUTPUT:.info=)" "${GRCOV_OUTPUT}"

.PHONY: cov
cov: cov-install-tools ## Run code coverage.
	mkdir -p "${COV_PROFRAW_DIR}"; rm -f "${COV_PROFRAW_DIR}/*.profraw"
	RUSTFLAGS="-Zinstrument-coverage" LLVM_PROFILE_FILE="${COV_PROFRAW_DIR}/ckb-cov-%p-%m.profraw" cargo +nightly-2022-03-22 test --all
	GRCOV_OUTPUT=lcov-unit-test.info make cov-collect-data

.PHONY: obfs
obfs:
	cd test/obfs4 && GO111MODULE=on go build -v -o obfs4proxy/obfs4proxy ./obfs4proxy


.PHONY: submodule-init
submodule-init:
	git submodule update --init
	$(MAKE) obfs

.PHONY: integration
integration: integration-release

.PHONY: integration-release
integration-release: submodule-init
	cargo build --locked --bin ckb ${VERBOSE} --release --features "deadlock_detection"
	RUST_BACKTRACE=1 $(if $(INTEGRATION_RUST_LOG),RUST_LOG=$(INTEGRATION_RUST_LOG)) cargo run -p ckb-test --features "deadlock_detection" --release -- --bin '${CARGO_TARGET_DIR}/release/${BINARY_NAME}' ${CKB_TEST_ARGS}

.PHONY: integration-cov
integration-cov: cov-install-tools submodule-init ## Run integration tests and generate coverage report.
	mkdir -p "${COV_PROFRAW_DIR}"; rm -f "${COV_PROFRAW_DIR}/*.profraw"
	RUSTFLAGS="-Zinstrument-coverage" LLVM_PROFILE_FILE="${COV_PROFRAW_DIR}/ckb-cov-%p-%m.profraw" cargo +nightly-2022-03-22 build --bin ckb --features deadlock_detection
	RUST_BACKTRACE=1 $(if $(INTEGRATION_RUST_LOG),RUST_LOG=$(INTEGRATION_RUST_LOG)) cargo run -p ckb-test --features "deadlock_detection" -- --bin '${CARGO_TARGET_DIR}/debug/${BINARY_NAME}' ${CKB_TEST_ARGS}
	GRCOV_OUTPUT=lcov-integration-test.info make cov-collect-data

##@ Document
.PHONY: doc
doc: ## Build the documentation for the local package.
	cargo doc --workspace --no-deps

.PHONY: doc-deps
doc-deps: ## Build the documentation for the local package and all dependencies.
	cargo doc --workspace

.PHONY: gen-rpc-doc
gen-rpc-doc: submodule-init ## Generate rpc documentation
	cd devtools/doc/rpc-gen && cargo build --locked
	./target/debug/ckb-rpc-gen rpc/README.md

.PHONY: update-openrpc-doc
update-openrpc-doc:
	cd devtools/doc/rpc-gen && cargo build --locked
	./target/debug/ckb-rpc-gen --json

.PHONY: gen-hashes
gen-hashes: ## Generate docs/hashes.toml
	cargo run --bin ckb list-hashes -b > docs/hashes.toml

##@ Building
.PHONY: check
check: ## Runs all of the compiler's checks.
	cargo check ${VERBOSE} --all --all-targets --features ${ALL_FEATURES}

.PHONY: build
build: ## Build binary with release profile.
	cargo build --locked --bin ckb ${VERBOSE} --release

.PHONY: profiling
profiling: ## Build binary with for profiling without debug symbols.
	JEMALLOC_SYS_WITH_MALLOC_CONF="prof:true" cargo build --locked --bin ckb ${VERBOSE} --profile prod --features "with_sentry,with_dns_seeding,profiling"

.PHONY: profiling-with-debug-symbols
build-for-profiling: ## Build binary with for profiling.
	devtools/release/make-with-debug-symbols profiling

.PHONY: prod
prod: ## Build binary for production release.
	cargo build --locked --bin ckb ${VERBOSE} ${CKB_BUILD_TARGET} --profile prod --features "with_sentry,with_dns_seeding"

.PHONY: trace-tokio
trace-tokio: ## Build binary for production release and with tokio trace feature.
	RUSTFLAGS="--cfg tokio_unstable" cargo build --locked --bin ckb ${VERBOSE} ${CKB_BUILD_TARGET} --profile prod --features "tokio-trace,with_sentry,with_dns_seeding"

.PHONY: prod_portable
prod_portable: ## Build binary for portable production release.
	cargo build --locked --bin ckb ${VERBOSE} ${CKB_BUILD_TARGET} --profile prod --features "with_sentry,with_dns_seeding,portable"

.PHONY: prod-docker
prod-docker:
	RUSTFLAGS="$${RUSTFLAGS} --cfg docker" cargo build --locked --bin ckb --verbose ${CKB_BUILD_TARGET} --profile prod --features "with_sentry,with_dns_seeding"

.PHONY: prod-test
prod-test:
	CKB_FEATURES="with_sentry,with_dns_seeding" $(MAKE) test

.PHONY: prod-with-debug
prod-with-debug:
	devtools/release/make-with-debug-symbols prod

.PHONY: docker
docker: ## Build docker image
	docker build -f docker/hub/Dockerfile -t nervos/ckb:x64-$$(git describe) .
	docker run --rm -it nervos/ckb:x64-$$(git describe) --version

.PHONY: docker-aarch64
docker-aarch64:
	docker build -f docker/hub/Dockerfile-aarch64 -t nervos/ckb:aarch64-$$(git describe) .
	docker run --rm -it nervos/ckb:aarch64-$$(git describe) --version

.PHONY: docker-publish
docker-publish:
	docker push nervos/ckb:x64-$$(git describe)
	docker push nervos/ckb:aarch64-$$(git describe)
	docker manifest create nervos/ckb:latest nervos/ckb:x64-$$(git describe) nervos/ckb:aarch64-$$(git describe)
	docker manifest push nervos/ckb:latest

.PHONY: docker-publish-rc
docker-publish-rc:
	docker push nervos/ckb:x64-$$(git describe)
	docker push nervos/ckb:aarch64-$$(git describe)
	docker manifest create nervos/ckb:$$(git describe) nervos/ckb:x64-$$(git describe) nervos/ckb:aarch64-$$(git describe)
	docker manifest push nervos/ckb:$$(git describe)

##@ Code Quality
.PHONY: fmt
fmt: ## Check Rust source code format to keep to the same style.
	cargo fmt ${VERBOSE} --all -- --check

.PHONY: clippy
clippy: ## Run linter to examine Rust source codes.
	cargo clippy ${VERBOSE} --all --all-targets --features ${ALL_FEATURES} -- ${CLIPPY_OPTS} -D missing_docs

.PHONY: bless
bless:
	cargo clippy --fix --allow-dirty ${VERBOSE} --all --all-targets --features ${ALL_FEATURES} -- ${CLIPPY_OPTS} -D missing_docs
	cargo fmt ${VERBOSE} --all

.PHONY: security-audit
security-audit: ## Use cargo-deny to audit Cargo.lock for crates with security vulnerabilities.
	cargo deny check --hide-inclusion-graph --show-stats advisories sources

.PHONY: check-crates
check-crates: ## Use cargo-deny to check specific crates, detect and handle multiple versions of the same crate and wildcards version requirement.
	cargo deny check --hide-inclusion-graph --show-stats bans

.PHONY: check-licenses
check-licenses: ## Use cargo-deny to check licenses for all dependencies.
	cargo deny check --hide-inclusion-graph --show-stats licenses

.PHONY: bench-test
bench-test:
	cd benches && cargo bench --features ${CKB_BENCH_FEATURES} -- --test

##@ Continuous Integration

.PHONY: ci
ci: ## Run recipes for CI.
ci: fmt clippy wasm test bench-test check-cargo-metadata check-cargotoml check-whitespaces check-dirty-rpc-doc security-audit check-crates check-licenses
	git diff --exit-code Cargo.lock

.PHONY: wasm
wasm:
	rustup target add wasm32-unknown-unknown
	cd network && cargo c --target wasm32-unknown-unknown

.PHONY: check-cargotoml
check-cargotoml:
	./devtools/ci/check-cargotoml.sh

.PHONY: check-cargo-metadata
check-cargo-metadata: ## Check cargo metadata is success
	cargo metadata --format-version 1 --all-features --manifest-path ./Cargo.toml &> /dev/null

.PHONY: check-whitespace
check-whitespaces:
	git -c core.whitespace=-blank-at-eof diff-index --check --cached $$(git rev-parse --verify master 2>/dev/null || echo "4b825dc642cb6eb9a060e54bf8d69288fbee4904") --

.PHONY: check-dirty-rpc-doc
check-dirty-rpc-doc: gen-rpc-doc
	git diff --exit-code rpc/README.md

.PHONY: check-dirty-hashes-toml
check-dirty-hashes-toml: gen-hashes
	git diff --exit-code docs/hashes.toml

##@ Generates Files
.PHONY: gen
GEN_MOL_IN_DIR := util/gen-types/schemas
GEN_MOL_OUT_DIR := util/gen-types/src/generated
GEN_MOL_FILES := ${GEN_MOL_OUT_DIR}/blockchain.rs ${GEN_MOL_OUT_DIR}/extensions.rs ${GEN_MOL_OUT_DIR}/protocols.rs
gen: check-moleculec-version ${GEN_MOL_FILES} # Generate Protocol Files

.PHONY: update-default-valid-target
update-default-valid-target: ## update hardcoded default assume valid target to a 60 days ago block
	./devtools/release/update_default_valid_target.sh
	git --no-pager diff util/constant/src/default_assume_valid_target.rs

.PHONY: check-moleculec-version
check-moleculec-version:
	test "$$(${MOLC} --version | awk '{ print $$2 }' | tr -d ' ')" = ${MOLC_VERSION}

.PHONY: ${GEN_MOL_OUT_DIR}/blockchain.rs
${GEN_MOL_OUT_DIR}/blockchain.rs: ${GEN_MOL_IN_DIR}/blockchain.mol
	${MOLC} --language rust --schema-file $< | rustfmt > $@

.PHONY: ${GEN_MOL_OUT_DIR}/extensions.rs
${GEN_MOL_OUT_DIR}/extensions.rs: ${GEN_MOL_IN_DIR}/extensions.mol
	${MOLC} --language rust --schema-file $< | rustfmt > $@

.PHONY: ${GEN_MOL_OUT_DIR}/protocols.rs
${GEN_MOL_OUT_DIR}/protocols.rs: ${GEN_MOL_IN_DIR}/protocols.mol
	${MOLC} --language rust --schema-file $< | rustfmt > $@

##@ Cleanup
.PHONY: clean-node-files
clean-node-files: ## Clean files generated by `ckb init`
	rm -rf ckb.toml ckb-miner.toml default.db-options specs/ data/

##@ Helpers
.PHONY: stats
stats: ## Counting lines of code.
	@command -v tokei || cargo install tokei
	@tokei
	# count lines of unsafe code
	# ===============================================================================
	@rg --no-heading unsafe --count-matches | sed 's/:/\ /g' | column -t

.PHONY: help
help:  ## Display help message.
	@awk 'BEGIN {FS = ":.*##"; printf "\nUsage:\n  make \033[36m<target>\033[0m\n"} /^[a-zA-Z_-]+:.*?##/ { printf "  \033[36m%-15s\033[0m %s\n", $$1, $$2 } /^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } ' $(MAKEFILE_LIST)
