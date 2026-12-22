# Maintaining the transaction pool

Use this page for configuration, caller completion, diagnosis and migration.
[Architecture](ARCHITECTURE.md) owns the design contracts and source map.

## Changing a rule safely

Start at the rule's producer, then follow its observations, committed changes
and completion boundary. This index identifies the enforcement to inspect;
the linked implementation and architecture pages remain authoritative.

| Invariant | Producer and enforcement | Regression evidence | Consequence of violating it |
|---|---|---|---|
| A decision retains its original off-lock premises and evaluates policy on live state | [Resolution](../src/authority/jobs/resolution.rs) records view, owner and spender observations in [Premises](../src/authority/model.rs); `Store::commit_with` in [commit](../src/authority/store/commit.rs) validates premises under `state.write()` before [membership](../src/authority/membership.rs), [admission validation](../src/authority/membership/validation.rs) and [chain](../src/authority/chain.rs) read live relations | [Contracts](../src/tests/authority/contracts.rs): original owner, missing spender and late-reader cases; [chain](../src/tests/authority/chain.rs): indexed/direct conflict order and complete Waiting dependencies | Stale work can act on a successor or miss a new dependent |
| Locks follow a strict acyclic hierarchy | [Pool](../src/authority/pool.rs) keeps `rank_rebuild` and `reads` concurrency gates strictly outside [Store](../src/authority/store.rs); `Store` holds `state: RwLock<AuthorityState>` above leaf bookkeeping mutexes (`queues` with `resolve -> verify` above `budget.active` / `paced_peers`, `outbox.state`, `budget_cooldown`) and `BlockAssembler` locks (`candidate_uncles -> current`); no lock spans `.await`, I/O, VM execution or payload drops | [Concurrency](../src/tests/authority/concurrency.rs): concurrent commits, read/write coherence and payload retirement; [execution](../src/tests/authority/execution.rs): cold detail permits and single-flight rebuild | Deadlock, stale read or blocking under authority locks |
| Owners, projections, inline budgets and notice obligations commit together | [AuthorityState::preflight_edits](../src/authority/state/edits.rs) validates quotas, uniqueness and bounds before `outbox.commit` and `apply_edits`. Retired payloads drop after guard release | [Concurrency](../src/tests/authority/concurrency.rs): preflight refusal, single-pass history omission and payload retirement; [state transitions](../src/tests/authority/state_transitions.rs): full-index oracle | Partial membership, inconsistent indexes or a destructor under authority locks |
| Admission counts each affected existing owner once against the shared bound | [Membership](../src/authority/membership.rs) budgets the union of replacement families, capacity-trim families and late-producer descendants | [Membership](../src/tests/authority/membership.rs): exact 100, refusing 101 and overlapping families | Unbounded mutation work or incorrect capacity refusal |
| Cancellation releases the capability it owns without erasing committed effects | [Job and active permit](../src/authority/jobs.rs), [budget](../src/authority/budget.rs) and [outbox](../src/authority/notice.rs) own separate lifetimes; activation follows guard release | [Execution](../src/tests/authority/execution.rs) and [notice](../src/tests/authority/notice.rs): pause/stop refund, cancelled waiters and publisher failure | Leaked capacity, missing publication or a blocked caller |
| Authority verification holds admitted compute capacity and preserves runtime progress | [ComputePermit](../src/compute.rs) owns the slot; [verification](../src/authority/jobs.rs) borrows it across computation | [Execution](../src/tests/authority/execution.rs): full one/two/four-worker capacity, pause, stop and refund; [runtime adapter](../src/tests/util.rs): synchronous work across pending polls | Bypassing concurrency or pause admission; starving controls; releasing active memory before settlement |
| Empty workers avoid CPU admission but continue observing budget faults | [Worker selection](../src/authority/pool/execution.rs) checks queued work after subscribing to work and memory changes | [Execution](../src/tests/authority/execution.rs): budget-only fault at full CPU capacity and queued peer-capacity refund | Empty workers compete with local work, or a fault/refund strands a waiter |
| A refused commit waits for an event that can release its gate | [Commit waits](../src/authority/pool.rs) distinguish chain changes from notice refunds | [Execution](../src/tests/authority/execution.rs): own notice refund cannot restart a chain-blocked attempt; early chain release and outbox refund still wake waiters | A planning loop consumes runtime workers while chain completion needs them |
| Network VM limits charge only the execution thread's CPU; remote observations never become receipts | [CPU clock](../src/verification/cpu_clock.rs) binds precise timestamps to their thread; [executor](../src/verification/execution.rs) joins before billing or resuming | [Execution tests](../src/tests/verification/execution.rs): off-CPU waits, late monitor failure, cumulative resumed CPU, failed receipt and nonzero script exit | False normal-transaction refusal, uncontrolled CPU work or misclassified script failure |
| Recovery uses the same trigger meaning at retention, wakeup and creation-event deferral | [RecoveryTriggers](../src/authority/model.rs) defines blocked-dependency all and retry-input any; [history](../src/authority/membership.rs) produces it and [wake](../src/authority/waiting.rs) preserves short-circuit observations | [Waiting](../src/tests/authority/waiting.rs) and [concurrency](../src/tests/authority/concurrency.rs): all/any recovery, later lost producer, creation-event order | Premature recovery, self-wakeup or missing a terminal dependency |
| A notice class charges and refunds the same cumulative quotas | [NoticeBudget::charged_by](../src/authority/notice.rs) defines remote/ordinary/total membership; reservation installs a complete projected budget | [Notice](../src/tests/authority/notice.rs): final-tier refusal and refund after a broken tier | Partial charge, leaked capacity or lost trusted headroom |
| One requested raw transaction hash produces at most one pool input per response | [Relay response processing](../../sync/src/relayer/transactions_process.rs) validates every eligible cycle declaration, then ignores an entire response containing duplicate eligible hashes before known marking or handoff; duplicates alone do not penalize the peer | [Relayer](../../sync/src/relayer/tests/transactions_process.rs): repeated bodies, witness/cycle variants, oversized duplicates, normal ordering and request retry | Duplicate-amplified ingress or silently selecting an unchecked alternative body |
| A remote batch owns its pending known marks and requested hashes until completion | [KnownRemoteBatch, known filter and request identities](../../sync/src/types/mod.rs) distinguish overlapping and successor claims; each pending claim owns one weak request reference, created and released under the request lock. Completed prefixes remove requests; the last cancellation rearms the retained source after the retry delay, and disconnect prunes departed sources | [Relayer](../../sync/src/relayer/tests/transactions_process.rs): admission refusal, closed controller, cancellation, overlapping batches, successor request, disconnect, reset, accept and expiry | Erasing newer known marks, resurrecting rejected work or stranding a requested transaction after local refusal |
| Chain success acknowledges reconciliation and required publication | [Builder](../src/service/builder.rs) transfers the sole chain receiver to its consumer; [controller](../src/service/controller.rs) waits for its reply independently of RPC readiness | [Lifecycle](../src/tests/service/lifecycle.rs): real builder startup, abandonment, stop and structural chain failure during replay; [lifecycle contract](architecture/EXECUTION.md) | Lost startup transitions or a success response ahead of required effects |
| Proposal counts describe the final owner population in the paired view | [ProposalView](../../util/proposal-table/src/lib.rs) bounds phase scans; [chain](../src/authority/chain.rs) derives ordered callbacks; [AuthorityState::apply_lifecycle](../src/authority/state.rs) advances counts after owner edits by short-ID lookup in the final owner table | [Proposal table](../../util/proposal-table/src/tests.rs): phase transitions, scan boundaries and shared tree branches; [chain](../src/tests/authority/chain.rs): sparse fallback, callback order and proposal-id owner handoffs | Wrong pending/proposed counts, duplicated callbacks or work proportional to unrelated canonical history |
| Every detailed chain command passed its logical fork limit | [ChainReorgArgs](../src/service/message.rs) privately bounds serialized block bytes and view slots, excluding cached hashes/shared backing; an empty detailed fork remains distinct from generation replacement | [Controller](../src/tests/service/controller.rs): charge overflow, exact fallback snapshot and empty delta | An unbounded fork population or accidental clearing on an empty update |
| A published template still describes its captured sources | [Driver](../src/authority/template.rs) validates lifecycle (`accepted_detach_revision`) and selected owners; [CandidateUncles](../src/block_assembler/candidate_uncles.rs) validates the cleanup plan's `CandidateUnclePrune` version; [CurrentTemplate](../src/block_assembler/template.rs) owns its time lower bound | [Template driver](../src/tests/authority/template_driver.rs): same-tip clear, owner reentry and stale uncle preparation; [assembler](../src/tests/block_assembler/mod.rs): byte and time boundaries | Stale mining content or an invalid template timestamp |
| Chain detachment rechecks the canonical time conditions applicable to accepted work | [Canonical time verification](../../verification/src/transaction_verifier.rs) shares candidate selection with `transaction_depends_on_time`; [membership](../src/authority/membership.rs) retains that result and [chain](../src/authority/chain.rs) recovers affected descendants | [Canonical transactions](../../verification/src/tests/transaction_verifier.rs): since forms, maturity roles and error order; [chain](../src/tests/authority/chain.rs): admission-derived sensitivity and descendant recovery | A transaction can remain accepted after its time condition becomes invalid, or unrelated work is needlessly requeued |

For a replacement-policy change, begin in [membership](../src/authority/membership.rs)
and [eviction](../src/authority/eviction.rs). Identify every off-lock premise
recorded during resolution and every live index read inside `commit_with`. Use
the late-reader, stale-rejection and shared mutation-budget cases to challenge
the changed rule.

For a change to proposal callbacks, start at `SurvivingGraph` in
[chain/proposals.rs](../src/authority/chain/proposals.rs). A rejection describes the old graph.
A promotion describes the graph left by this block. Check both rank-cache
states, the ancestor limit and the case where a parent commits in the same
block. For concurrent arrivals, [chain tests](../src/tests/authority/chain.rs)
cover a full insertion log and one entry beyond its capacity.

For a new `AuthorityState` projection, start with `apply_edits` in
[state/edits.rs](../src/authority/state/edits.rs), plus
`replace_generation` and `apply_lifecycle` in [state.rs](../src/authority/state.rs).
Extend the independent `assert_state` oracle in
[state transitions](../src/tests/authority/state_transitions.rs), including
clear and lifecycle changes. If it retains more memory, check `compute_owner_amount`
in [budget/charges.rs](../src/authority/budget/charges.rs) and `accepted_transaction_charge_bytes`
in [residency](../src/authority/residency.rs).

For a new owner phase, follow its retained facts through
[`Entry`](../src/authority/model.rs),
[`AuthorityState::apply_edits`](../src/authority/state/edits.rs),
[`WorkStage::for_phase`](../src/authority/queue.rs),
[`compute_owner_amount`](../src/authority/budget/charges.rs) and
[notice effects](../src/authority/notice/effect.rs). Extend the
independent state-transition oracle for their combined result, including clear.

For a template optional-content change, start with `OptionalContentBudget` in
[block_assembler](../src/block_assembler/mod.rs): it computes the exact
proposal-slot ceiling once (`proposal_slots()`), passes that cap into
`Selection::proposals`, and fits compatible uncles into the remaining bytes
(`fit_uncles`), so selected proposals consume bytes before compatible uncles and
only selected proposals participate in conflict filtering.
`TemplateSource::from_selected` owns invalidation premises for the final
DAO-filtered transactions and selected proposals. Preserve the dependency-first
proposal prefix in `Selection::proposals`: it includes Pending causal ancestors
and crosses Gap/Proposed prerequisites.
Keep reader-before-spender ordering local to the selected block. Check
persistence order independently when changing expanded dependency handling.
Do not count a tentative uncle as coverage before final fitting. The
[proposal regressions](../src/tests/authority/packing_proposals.rs) cover slot and
byte truncation, shared ancestors, phase combinations and progress through the
proposal window.

For template startup changes, preserve `BlockAssembler::new` validation and its
initial work-ID allocation. The current output is absent until publication;
test both a reader waiting for that first publication and a mandatory byte-limit
failure returned directly from construction.

For a packing rule, start in [PackingRun](../src/authority/packing/run.rs) and
its `PackingCompleteness` contract.
It owns candidate queues, package selection, retirement and repricing under the
remaining block limits. [Graph](../src/authority/packing/graph.rs) checks the
whole causal graph before computing bounded ancestor totals; causal ordering and
conditional read-before-spend edges belong to
[ordering](../src/authority/packing/ordering.rs) (`CausalOrder`, `conditional_edges`,
`replay_order`, and `Selection::order_selected`).
The independent DAG and retirement oracles check these mechanics without
reproducing their caches.

For a task exit or shutdown rule, start in the [builder](../src/service/builder.rs)
and [RequestGate](../src/service/gate.rs). Replay, serving and drain have
distinct exit contracts. The optional publisher handle is cleared only after its
join completes; cancelling a wait retains the join capability. Dropping an
unstarted builder closes `RequestGate`; normal shutdown closes `RequestGate`,
cancels the service signal, stops the pool, and awaits both `gate.wait_drained()`
and `background` task joins before closing the publisher's outbox and saving
persistence if unfaulted.

Resource ceilings and fallible reservations do not promise recovery from every
allocation failure. The committed mutation tail still uses Rust's abort-on-OOM
contract, described in [commit and concurrency](architecture/COMMIT.md).

## Configuration and capacity

Values below are current defaults from [legacy conversion](../../util/app-config/src/legacy/tx_pool.rs)
and [TxPoolConfig](../../util/app-config/src/configs/tx_pool.rs). Byte values are
bytes, not MiB. Parsed legacy files and programmatically constructed configs
share validation, but legacy ancestor normalization has its own compatibility floor.

| Setting | Default | Meaning |
|---|---:|---|
| `max_tx_pool_size` | 180,000,000 | Accepted serialized transaction bytes |
| `max_tx_verify_workers` | `max(3 × CPU cores / 4, 1)` | Worker population; [`ConcurrencyPlan`](../src/authority/budget.rs) derives shared compute permits, trusted local headroom (reserving 3 non-compute cores) and `active_jobs` (`W + 2` baseline, `W + 3` only when the second local permit is granted) together from `(N, W)` |
| `verify_ordering` | `fee_rate` | `arrival_time` or `fee_rate`; selection order, not completion order |
| `max_tx_verify_cycles` | `TWO_IN_TWO_OUT_CYCLES × 20` | Remote small/large scheduling boundary, not a VM limit |
| `min_fee_rate` / `min_rbf_rate` | 1,000 / 1,500 | Shannons per kilobyte; pre-verification floor by serialized size, post-verification admission and RBF increments by cycle-aware `get_transaction_weight` |
| `max_ancestors_count` | 1,000 | Total ancestor limit (inclusive of self); legacy parsing floors smaller values to 1,000. Independently, every surviving causal root family (root plus all unconfirmed causal descendants) is bounded to `MAX_POOL_MUTATION_CANDIDATES` (100, returning `PoolIsFull`) so single-transition removal cannot be pinned; a single linear chain therefore caps at 100 while multi-root DAGs can reach `max_ancestors_count`. |
| `expiry_hours` | 12 | Ordinary transaction expiration; replacement history has separate lifetime rules |
| `keep_rejected_tx_hashes_days` / `keep_rejected_tx_hashes_count` | 7 / 10,000,000 | Recent-rejection retention |
| `persisted_data` / `recent_reject` | Under the node's `tx-pool` data directory | Persistence file base and recent-rejection database; relative paths use the node root |

VM CPU execution rate and startup allowance are calibrated internally and logged
at startup. Only network work has a CPU-time budget, capped at `MIN_BLOCK_INTERVAL`
(currently 8 seconds); see [verification budgets](architecture/EXECUTION.md#verification-budgets-and-proof-reuse).

`max_tx_pool_size` retains its existing serialized-byte meaning. Internal
[ResidencyLimits](../src/constants.rs) provide 1,000,000,000 accepted bytes and
384,000,000 pipeline bytes for serialized capacities up to 180,000,000 bytes.
Larger capacities scale both ceilings proportionally, rounding down to bytes.
Small pools still need room to resolve dependencies and execute transactions;
lowering serialized capacity therefore does not lower these internal ceilings.
Pipeline capacity includes both retained owners and reserved active-job envelopes.
These are charged limits, not preallocated memory or a whole-process RSS bound.
They are internal policy, so operators do not configure competing memory knobs.

An explicit `max_tx_verify_workers = 0` starts no background verification workers
and emits a warning. Network and test submissions remain queued; synchronous
local submission, chain control and templates still run.

`Limits::with_runtime_workers` rejects unusable envelopes, zero ancestors and arithmetic overflow.
Construction requires a multi-thread Tokio runtime. Increasing workers divides
the active byte/edge envelope among more jobs and can make a previously viable configuration invalid.
Check the full calculation in [budget.rs](../src/authority/budget.rs) before tuning.

## Caller completion

The [controller](../src/service/controller.rs) owns the exact return types.
Synchronous APIs use the service runtime; direct callback mutation is rejected.
RPC `send_transaction` awaits `submit_local_tx_async` without blocking a runtime
worker for its response. Both local submission APIs use the same bounded queue
and completion boundary. Cancelling the caller after enqueueing abandons its
reply; the service still processes the admitted request.
This also applies when the HTTP server's existing 30-second deadline expires:
asynchronous submission lets that deadline return HTTP 408 while pool work is
pending. The previous blocking handler could postpone the timeout. Query the
transaction hash after a timeout; it does not establish rejection or cancellation.

| Operation | Successful return establishes |
|---|---|
| `submit_local_tx` / `submit_local_tx_async` | Completed verification/admission and required publication; inspect both transport result and inner `Reject` result |
| `submit_local_test_tx` | Synchronous pre-queue checks (`outputs_validator`, non-contextual rules, duplicate accepted/queued owner, pipeline/outbox capacity, pre-verify serialized-size `min_fee_rate`, and resolution rejecting missing producers, on-chain dead cells, invalid dep-groups, and dependencies spent by a strict causal ancestor) passed and script verification queued; non-ancestor pool-spent `cell_dep` targets coexist unless a conditional ordering cycle forms; VM verification, cycle-aware `min_fee_rate`, `max_ancestors_count`, 100-tx surviving family cap, capacity/RBF, and cycle checks complete asynchronously and report via `get_transaction` |
| `test_accept_tx` | Same admission policy and final validation without insertion or relay |
| `remove_local_tx` | Removes the selected transaction and accepted descendants, withdrawing their pending relay announcements via `Withdraw` (without emitting a fake `Reject`, recent-reject entry, or peer penalty) while preserving the network's recent-known history |
| `submit_remote_tx` / `submit_remote_txs` | Ingress processing, not accepted membership; batch outcome names the processed input prefix, including rejects |
| `notify_txs` / `notify_new_uncle` | Admission to the bounded request route, not completion of downstream work |
| `update_tx_pool_for_reorg` | Reliable reconciliation and required publication completed |
| `update_ibd_state` | Fee-estimator IBD state updated on the ordered chain route, independent of suspended transaction handlers |
| `get_block_template` | Validated mining template returned within one 30-second request deadline, including queueing; timeout does not cancel the shared builder |
| `clear_current_pool` | Clears all owners at the tip installed when the command runs. Both `clear_tx_pool` and the post-truncate clear use this route. |
| `clear_pool(snapshot)` | Clears all owners and explicitly installs the caller's snapshot. Use only when the caller owns the chain transition. |
| `clear_verify_queue` | Retires unaccepted owners and replacement history while keeping accepted transactions and the current tip. |
| `stop` | Cancellation signalled; tasks can still be joining |
| `suspend_chunk_process` / `continue_chunk_process` | Pool computation pause/resume requested; suspension is cooperative and does not establish VM quiescence |
| `service_started` | Startup replay has completed when true; false acknowledges neither closed request queues nor completed shutdown joins |

## Operational triage

Use existing [metrics](../src/metrics.rs) and named failure logs before adding
instrumentation. Gauges are observations, not admission authority.

`ckb_tx_pool_entry{type="pending"|"gap"|"proposed"}` counts accepted transactions
in three disjoint proposal-window states. Queued verification, missing-dependency
waiting and replacement history are excluded. Admission, removal, clear and
chain updates/reorgs maintain these counts against the paired chain snapshot.
The sole maintenance task samples them together on its one-second interval and
publishes after releasing the owner guards; scheduling and maintenance work can
delay a sample. Individual exported gauges can be scraped during publication,
so the three labels do not switch atomically. JSON-RPC `pending` (`TxPoolInfo::pending_size`) includes Gap,
while this metric's `pending` label excludes it. Pipeline resource occupancy
remains separately available as `ckb_tx_pool_pipeline_residency`.

| Symptom | Inspect first | Next step |
|---|---|---|
| Remote pressure while local progress remains possible | `ckb_tx_pool_pipeline_residency`: remote/total entries and bytes, active work | Distinguish retained backlog from active compute; check per-peer limits and workload shape |
| Authority write contention or reorg priority pauses | `ckb_tx_pool_authority_write_wait_seconds`, `ckb_tx_pool_authority_write_hold_seconds`, `ckb_tx_pool_reorg_gate_waits`, `ckb_tx_pool_authority_runtime` | Separate write-lock hold duration from reorg preemption and direct/callback-read gate pressure |
| Commits or reorg calls wait after state changed | `ckb_tx_pool_effect_usage`: batches/bytes, publisher logs | Identify an unready FIFO head, slow synchronous endpoint or endpoint failure |
| VM CPU-time rejection or cooldown shedding | `ckb_tx_pool_verify_cpu_budget_ratio`, `ckb_tx_pool_verify_time_budget_exceeded`, `ckb_tx_pool_verify_calibration_cycles_per_ms`, `ckb_tx_pool_verify_budget_cooldown_hits`, startup calibration logs | Reproduce actual VM work; do not classify local resource refusal as consensus invalidity |
| Template refresh error | Selected-owner/lifecycle source and template-driver logs | Check invalidation or build failure; a refresh deadline does not cancel the shared driver |
| Shutdown stalls | Handler/background join versus publisher join | Follow owned tasks and synchronous providers; `started=false` is insufficient |
| Startup has no restored transactions | Persistence-load log and v2 file | Preserve the failed input for diagnosis; malformed v2 does not fall back to v1 |

Follow [execution and lifecycle](architecture/EXECUTION.md) for scheduling,
publication and shutdown ownership.

## Repeat composed workloads and replay sequences

The normal suite runs two rounds of the [mixed service workload](../src/tests/authority/stability.rs)
and 16 seeds of 512 [legal state operations](../src/tests/authority/state_sequences.rs).
Extended runs are ignored by default. From the repository root:

```sh
RUST_BACKTRACE=1 cargo nextest run --release --locked -p ckb-tx-pool --lib \
  --test-threads 1 --run-ignored only --success-output final \
  -E 'test(extended_mixed_load_stability)'

cargo nextest run --release --locked -p ckb-tx-pool --lib \
  --test-threads 1 --run-ignored only --success-output final \
  -E 'test(extended_state_sequences)'
```

The extended mixed workload is tiered: debug `make test` runs 128 rounds as a
fast CI regression gate, while `--release` runs the full 4,096-round soak
acceptance in one service generation (both overridable via
`TX_POOL_STABILITY_ROUNDS`). Release-readiness verification runs the full
4,096-round `--release` workload and records its `TX_POOL_STABILITY_MEMORY` /
`TX_POOL_STABILITY_RESULT` observations. Each
round combines remote pressure, replacement, dependency wakeup, attach/detach,
recovery, same-peer retry and clear. It checks exact callback/relay outcomes,
owned-allocation release and empty owner/index/queue/account/active/outbox
populations. It uses canonical transaction verification and database live cells,
but supplies block snapshots without node consensus, network relay or mining.

| Variable | Effect |
|---|---|
| `TX_POOL_STABILITY_ROUNDS` | Select 1–65,536 rounds before running |
| `TX_POOL_STABILITY_MEMORY` | Report current and lifetime peak RSS on macOS/Linux at readiness, at most 64 released-round checkpoints and joined shutdown |
| `TX_POOL_STABILITY_TRACE` | Write prefixed observations to a new file while Nextest captures stdout; existing files are rejected |
| `TX_POOL_SEQUENCE_SEED` | First seed for the extended sequence run; subsequent seeds wrap consecutively |
| `TX_POOL_SEQUENCE_REPLAY` | Replay a saved failure JSON instead of generating commands |

`TX_POOL_STABILITY_RESULT` retains individual latencies and p50/p95/p99/max for
local parent responses, chain attach/detach, recovery completion and clear.
Local/attach latency includes a controlled callback hold. Logical release does not require RSS to return to startup: verification/database
caches and allocator retention remain. These instrumented runs are functional
soak checks rather than production throughput benchmarks.

The extended sequence run covers 64 seeds of 4,096 steps. It calls real admission
and reconciliation policy functions and Store over three transaction families,
checking complete populations and stale-capture rejection after each step. Verified cells/cycles and snapshots are
fixtures; publication is silenced. This tests state transitions, while the mixed
workload tests service execution and lifetimes.

On failure, save the JSON from `TX_POOL_SEQUENCE_FAILURE` as
`/tmp/tx-pool-sequence.json`. It contains the seed, original and reduced commands,
and failure details. Replay it with:

```sh
TX_POOL_SEQUENCE_REPLAY=/tmp/tx-pool-sequence.json \
  cargo nextest run --locked -p ckb-tx-pool --lib \
  --test-threads 1 --run-ignored only --success-output final \
  -E 'test(extended_state_sequences)'
```

Replay schema 1 contains `commands`: `[kind, transaction, origin]` triples.
Kinds 0–7 are Receive, Resolve, Admit, Remove, Expire, Clear, Attach and Detach.
Receive origins 0–5 are local, recovery, proposal and three remote fixtures;
origin 6 promotes an existing remote owner to proposal. Transaction IDs are 0–11;
Clear uses its second value as the pipeline-only boolean. Unused fields must be
zero. Unknown encodings, files over 8 MiB, more than 65,536 commands and missing
prerequisites are rejected.

Reduction preserves the failing command and named invariant, or the full panic
message for unlabelled failures. Invalid sequences are not reproductions. The
result allows no single-command deletion under that criterion; it is not a
shortest-trace or exhaustive-coverage claim. Retain the original trace, complete
output, source, toolchain, features and host identity.

## Add a rejection reason

Define malformed status, recent-record eligibility (`should_recorded`) and relay
eligibility in [Reject](../../util/types/src/core/tx_pool.rs). Its top-level matches
are exhaustive; dynamic verification/resolution errors still use payload-based
classification. A local resource refusal must not revoke a peer cohort.

Update [RPC errors](../../rpc/src/error.rs),
[public serialization](../../util/jsonrpc-types/src/pool.rs),
[metrics](../src/metrics.rs) and [notice effects](../src/authority/notice/effect.rs)
as their exhaustive matches require. Policy is captured before diagnostic
strings are bounded. Recent records answer status queries; they do not gate
admission. Terminal capacity rejection, including eviction, remains queryable;
ingress capacity refusal only diagnoses pressure and releases relay tracking.
VM CPU-budget refusals and node interruptions leave verification unfinished. They release
network retry tracking without becoming recent records or rejection events.
`PoolTransactionReject::try_from` excludes these outcomes;
adding an internal outcome does not require a new public rejection value.

Regenerate RPC documentation with `make gen-rpc-doc` and check it with
`make check-dirty-rpc-doc`. Extend the Reject policy matrix and affected ingress
and notice tests; preserve policy and public error shape through detachment.

## Integrating callers and stored data

The Rust API has intentional source changes requiring a SemVer-major release
relative to the prior published crate. The current package remains Unreleased;
versioning is a release action. The old exported TxPool is gone;
use controller operations. Builder construction is fallible and returns the
builder, controller and sole `TxVerificationResultReceiver`, rather than taking
an external relay sender. Registered callbacks receive `TxEntrySnapshot`; reject
callbacks no longer receive mutable pool access. See [builder](../src/service/builder.rs),
[callback types](../src/callback.rs) and [shared assembly](../../shared/src/shared_builder.rs).
`update_tx_pool_for_reorg` takes detached blocks, attached blocks and the successor
snapshot; remove the old detached-proposal-ID argument from callers. Proposal
projection comes from the paired snapshots.

Controller replies keep operation failures distinct from transaction rejections.
Local submission still returns an inner `Reject` for admission policy, while
service failures use the outer `AnyError`; they do not become channel receive
errors. Replying to a caller, including one that has cancelled, does not suppress
a structural fault's escalation to the service supervisor.

Released node configurations retain the units and conversion rules listed
[above](#configuration-and-capacity). Obsolete `max_mem_size`, `max_cycles` and
three cache-size fields remain accepted and ignored. Missing verification
settings receive defaults; explicit `arrival_time` remains supported. Unreleased
intermediate configuration keys have no compatibility guarantee.

[Persistence](../src/persisted.rs) reads v1/v2, preferring v2 when present, and
writes v2 accepted/recovery partitions through a temporary file and rename.
After committing v2, the writer removes the superseded v1 migration file.
The accepted partition retains resolved parent and read-before-spend order across
save and load, independently of proposal phase. Conditional cycles retain every
body in causal order for fresh admission. Recovery bodies follow the accepted
prefix and are ordered by their raw dependencies. Saving leaves active recovery
intact and omits optional history that lost support to a confirmed spend,
including transitive consumers identified by recorded dep-group members.
Replay verifies every body without restoring prior acceptance proofs or
replacement blockers.
Back up persisted data before upgrade. Downgrade
and reverse conversion are unsupported. Invalid v2 input is logged and startup
continues with an empty replay set; v1 is only considered when v2 is absent.
Merging and dependency ordering also finish before workers start, so a returned
preparation error can discard recovery without faulting the live pool. The file
read bound does not bound all expanded allocations or prevent process-wide OOM.
The writer syncs the temporary file before rename. On Unix it also syncs the
parent directory after migration cleanup. Filesystem durability guarantees
still apply. [Persistence tests](../src/tests/persisted.rs)
cover legacy loading, partition/order round-trip and bounded reads.

[Proposal requests](../../sync/src/relayer/mod.rs) retain the requested peer.
Only its reply can consume the request. Check both count and byte limits
for immediate and delayed responses. Pending requests have per-peer and
global bounds, and each pool lookup uses at most one relay page.

[RemoteTxBatchOutcome](../src/service/message.rs) identifies the processed input
prefix. The [relayer](../../sync/src/relayer/transactions_process.rs) settles those
known claims and releases the remaining suffix on cancellation. Duplicate and
overlapping claims share a pending mark; a completed or accepted mark survives
another batch's cancellation. Cleanup neither refreshes TTL/LRU nor recreates a
mark removed by rejection, reset or eviction. Its sole result
consumer drains committed observations synchronously before async network sends.
[Reset and reconstruction](architecture/EXECUTION.md#waiting-chain-and-recovery)
restore waiting-parent requests. A reset clears known hashes and checks
pending announcements against the pool. It preserves still-accepted hashes
in broadcast order. Under pressure the mailbox first defers parent hints,
then coalesces consecutive invalidations in place. If neither frees a slot,
it keeps the ordered prefix that fits beside a reset and the newest result.
A reset cannot recover an acceptance lost before it reached this cache.
Mailbox delivery does not guarantee network delivery.

The `ckb_relay_tx_verify_result_queue_size` metric observes this mailbox, with
its item bound exposed as `ckb_relay_tx_verify_result_queue_capacity`. Mailbox
draining continues without peers and during IBD; the metric does not represent
the relayer's separate pending-broadcast cache or remaining reconstruction work.

`ckb_relay_tx_verify_result_queue_resets{reason="capacity"|"accounting"}`
counts forced mailbox reconstruction. An ordinary authority `GenerationReset`
does not increment it unless the mailbox also overflows. The accounting reason
indicates an internal projection inconsistency, not normal pressure.

`ckb_relay_pending_transactions_discarded{reason="capacity"|"reset"}` counts
announcements evicted by the relayer cache or found stale during a reset.
Updating an existing announcement, draining it for a broadcast attempt
or removing a rejected transaction does not count as capacity loss. A reset can
originate from authority policy or mailbox reconstruction; these counters do not
establish whether a peer received a transaction.

Transaction subscription handoffs already report full/closed drops through
`ckb_notify_transaction_dropped{boundary,reason}`. Verification interruptions
remain internal retryable outcomes; their absence from public rejection events
is the contract described under [rejection reasons](#add-a-rejection-reason).
