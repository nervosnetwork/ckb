# Execution and lifecycle

[Architecture overview](../ARCHITECTURE.md) describes the core;
[commit and concurrency](COMMIT.md) explains its atomic boundary. This page follows
who owns work and resources before, during and after that boundary.

## Owner phases and jobs

```mermaid
stateDiagram-v2
    [*] --> Resolve: queued admission
    Resolve --> Verify: resolved
    Resolve --> Waiting: missing producer
    Waiting --> Resolve: available
    Verify --> Accepted: admission commit
    Accepted --> Replaced: retained victim
    Replaced --> Resolve: recoverable
    Accepted --> [*]: retirement
```

The diagram shows queued progress; rejection, clear and chain changes can retire
owners across phases. Every owner-state arrow commits atomically through
the store's writer lock. Queue selection and computation add no owner phase. When a `Verify` worker pops a `Resolve`
job while `queues.verify` is empty, `resolve_job` fuses
`Resolve -> Verify -> Accept` directly without an intermediate `Phase::Verify`
write lock or queue round-trip (valid under both `fee_rate` and `arrival_time`
ordering). A Replaced owner is optional recovery history, not accepted
membership. Local submit/dry-run fuse resolution and synchronous VM/proof-cache
verification on a dedicated `ComputePool` worker (`TxPoolCpu-*`); only
successful local admission installs an Accepted owner, and dry-run installs
none. The integration-test submission RPC also resolves locally, but
acknowledges a Verify owner before background script verification. All RPC entry points reject missing inputs/dependencies, already-spent on-chain
cells, and dependencies spent by a strict causal ancestor instead of creating
Waiting owners; non-ancestor pool-spent `cell_dep` targets are admitted
symmetrically unless the forced-coexistence `(causal ∪ read-before-spend)`
closure contains a cycle.

Ordinary local RPC submission acquires a bounded `RequestGate` ordinary permit
and hands admitted work off to `ComputePool` (or to the service runtime before
startup), while the RPC future only awaits the reply. The service owns an
admitted request through verification, admission and required publication even
if the RPC caller disconnects or hits an HTTP timeout. Its synchronous
controller adapter checks immediate refusals before entering the blocking wait;
neither API runs verification inline on the HTTP future or adds another
verification carrier.

Local preparation transfers the compute permit only when verification must
continue asynchronously. Completed verification releases it on the worker.
Both paths use `normalize_local_verification` to bind a rejection to the
original owner before choosing a preview or a commit.

[Pool::try_execute_local_fast](../../src/runtime/pool/submission.rs)
attempts immediate synchronous preparation, proof verification and non-blocking
inline publication without queuing; when contended or forced onto async VM
execution, it releases all heavy payloads and active memory before handing the
lightweight `(transaction, arrival)` identity to
[Pool::submit_local_with_arrival](../../src/runtime/pool/submission.rs) so
no unbudgeted payload crosses the async boundary and the request preserves its
original arrival order across retries and fallback. `preview` uses non-waiting
`try_direct_capacity`. [PreparedAdmissionInput](../../src/policy/membership/mod.rs)
exposes explicit verbs (`preview`, `commit`, `commit_with_publish`, and internal
`plug`), while [Store::commit_with_publish](../../src/core/store/commit.rs) owns
the single post-lock completion sequence (mark batch ready, invoke the caller's
publication strategy, wake waiters, drop retired payloads, propagate faults).
`preview` runs preflight under a read guard; `commit` delegates to
`commit_with_publish` with background publisher wakeup; local fast-path
admissions pass
[`Publisher::drain_nonblocking_or_defer`](../../src/runtime/publisher/mod.rs) to
settle non-blocking batches inline after unlock and return an `AdmissionReceipt`;
internal `plug` inserts without displacement, history or publication.

Local preparation retains its initial own-hash identity directly and checks it
against successful resolution before verification. This check adds no premise to
the verification reads. Preparation rejections consume the resolution reads and
add that same initial owner; Waiting checks the owner before selecting its missing
cell rejection. Admission observes the initial owner inside
`PreparedAdmissionInput::commit_with_publish`; a verification rejection combines it
with the resolved reads only when committing the rejection. Queued local
submission records the original absence when installing Verify.

A competing membership decision can change eviction or replacement victims while
the verified transaction remains valid. Direct submissions and selected workers
re-evaluate admission inside `Store::commit_with` directly against live
`AuthorityState` after verifying the original lifecycle view, producer
identities, spenders and candidate predecessor still match. A changed premise
releases a direct attempt or requeues the still-current worker owner.
A suspended direct retry releases its active memory before waiting for CPU.

| Phase | Retained fact |
|---|---|
| Resolve | Raw payload awaiting or undergoing canonical resolution |
| Verify | Compact resolved cells, fee and original observations |
| Waiting | Current missing cell keys; no VM capability |
| Accepted | Sealed script proof and current fee, retained input cells, compact dependency identities and direct producer ancestry |
| Replaced | Optional transaction body with `BlockedDependencies` (all) or `RetryInputs` (any) |

[Queue](../../src/core/queue/mod.rs) selection transfers an immutable owner and
its non-Clone `ActivePermit` together to one non-Clone
[`WorkClaim`](../../src/core/store/claim.rs). It does not add a Working phase. A fixed
worker retains its completed result while awaiting settlement, so no Ready owner
or completed-result exchange is needed. A successor owner invalidates old claims.
Unexpected drop of a current `WorkClaim` faults the generation; orderly cancellation
settles/requeues it or observes a successor.
`Store::is_current` is only an instantaneous owner-identity check. It creates no
observation and cannot substitute for a prepared decision's commit validation.

The resolution provider retains detached cells for one immutable chain snapshot.
Chain reads already own compact output and block-hash bytes; the provider copies
the caller's outpoint and shared-cache data at their retention boundaries.
A cell used first as an input and then as a dep-group reuses its cached metadata
when loading data. That upgrade still checks the original pool producer and
spender observations and charges the data before loading it.

## Scheduling and block priority

Resolve and Verify use separate queues because fee ordering requires resolved
fees. Both derive lanes from the same source/declared-cycle threshold and preserve
the configured selection order: `fee_rate` by default, or `arrival_time`. Completion can occur
in a different order. Block priority applies to every lane and to direct local
requests, independently of declared cycles.

An entry's `SizeClass` chooses its small/large bucket. A worker's `WorkSelection`
chooses small work only or both buckets in their normal order. With multiple
verification workers, the first is small-only, including its fallback to Resolve;
dedicated Resolve workers can select either size.

[Pool](../../src/runtime/pool/mod.rs) admits resolution, direct input checks and
VM execution through shared compute permits and a bounded dedicated OS worker
pool ([`ComputePool`](../../src/runtime/compute.rs), `TxPoolCpu-1..N`).
It checks the current pause after acquiring a permit, before selecting a queued
job or reserving active memory. A suspended waiter returns the permit and waits
for the control signal; dry-run declines without waiting. Memory budgets and
compute permits share one concurrency derivation
([`ConcurrencyPlan`](../../src/core/limits.rs)): for `N` runtime workers
and `W` verification workers, shared/background work uses at most
`bg = max(1, min(W+1, N))` compute permits, while trusted local RPC may use
`local_headroom = if W == 0 { 0 } else { N.saturating_sub(bg + 3).min(2) }`
extra local compute permits (reserving at least 3 runtime cores for control/RPC
I/O, chain/template/publisher, and OS/network scheduling headroom so CPU-bound
VM threads do not preempt the HTTP reactor). `budget.limits.active_jobs` retains
the baseline `W + 2` slots when `W == 0` or `local_headroom < 2`, and reserves
the second extra active slot (`W + 3`) from pipeline capacity only when the
runtime actually grants `local_headroom == 2`. `ComputePermit` owns one slot; permitted
background work is drained strictly before unpermitted local fast-path work on
`ComputePool` so permitted callers never starve or deadlock and Tokio `GlobalRt`
avoids `block_in_place` thread churn. Local RPC futures always transfer admitted
work onto `ComputePool` (or the service runtime before startup) and only await
the reply, so an HTTP deadline returns independently while admitted work
finishes and releases its permit. When no other compute worker is busy (serial
local RPC traffic), at most one idle compute worker spins briefly (`100 µs`)
before kernel parking to keep serial handoff low-latency while automatically
disabling spinning under multi-worker concurrency or idle periods. Cold-start
creation of the first OS worker commits atomically with accepting its caller's
task, so a thread-creation failure only returns that caller's task and never
strands acknowledged work. CPU capacity is always released before settlement,
while the separate active-memory permit remains with its [`WorkClaim`](../../src/core/store/claim.rs) or direct request.
The sole effect publisher runs on a dedicated `TxPoolPublisher` OS thread
(isolating external callbacks, `RecentReject` RocksDB writes, peer bans and
block updates completely from `ComputePool` workers, falling back to Tokio's
blocking thread pool via `spawn_blocking` only if thread spawn fails), batches multi-rejection writes into one
`RecentReject` RocksDB `WriteBatch`, and parks on a `Condvar` (`wake_lock` /
`wake_cond`) guarded by `wake_epoch` and `publisher_sleeping` (`Ordering::SeqCst`)
with zero periodic polling sleep. For local fast-path admissions whose leading FIFO effects are purely
non-blocking in-memory updates (relay handoff and callbacks registered via
`register_nonblocking_callbacks`, when no active `FeeEstimator` write lock is
required),
[`Publisher::drain_nonblocking_or_defer`](../../src/runtime/publisher/mod.rs)
(invoked inside `Store::commit_inner`'s post-lock completion boundary) flat-combines and
drains the ready non-blocking prefix inline (up to 32 batches per round, at most
2 rounds) under the same exclusive publisher lease using a `SeqCst` Dekker
`publisher_contended` handshake, waking `TxPoolPublisher` only when a blocking
head (blocking external callback, active `FeeEstimator` write-lock update,
`RecentReject` DB write, peer ban, or block update), shutdown close, or
bounded-prefix spillover needs it.

An empty background queue does not contend for compute capacity. Its worker
still observes budget notifications, including accounting faults. Queued work
which cannot acquire peer or active memory retains the existing capacity wait.

The [block resolver](../../../util/types/src/core/cell.rs) checks transaction
order against the whole block, then resolves cells against its outputs and a
stable parent view. Only dependencies are cached across transactions. The
resolver can consume a cached dependency as an input. A dependency that is
also an input of the same transaction can reuse its metadata, but expanding a
dependency group requires the cell data. Earlier spends always take precedence.
This block-local cache is independent of script proofs.

The sole [block consumer](../../../chain/src/verify.rs) owns two scoped pauses:
`VerificationPause` suspends background pool queue workers across a queued chain
backlog (restoring on idle, shutdown or unwind), while keeping local RPC
submissions active during single-threaded DB writes and pool reconciliation;
`BlockScriptVerificationPause` suspends local verification only for parallel
script work. The [contextual verifier](../../../verification/contextual/src/contextual_block_verifier.rs)
collects proofs once, releases the cache guard, then acquires the pause only
if a script is missing and at least two non-cellbase transactions are present.
The guard drops before cache insertion and also releases the pause on error.
Explicit external
`suspend_chunk_process` / `continue_chunk_process` pauses both lanes.

A clear invalidates in-flight observations by advancing the view. The ordinary
RPC sends `ClearScope::All` without capturing a snapshot. The writer keeps its
current tip even when an earlier command replaced it at the same height.
`ResetTo` explicitly installs a supplied snapshot for chain recovery.

Reconciliation, IBD updates and generation clears share the ordered chain-control
driver. None consumes an ordinary transaction handler: those handlers may all be
waiting for the block consumer to resume verification. An IBD update completes
after earlier chain publication and before its caller releases the pause.

Pausing changes execution permission without retiring a transaction or its [`WorkClaim`](../../src/core/store/claim.rs).
A running background VM cooperatively suspends with its scheduler state, consumed
cycles and memory reservation retained while releasing its held compute permit
(`PermitLease`) back to `Pool::cpu` so local RPC work never starves behind
paused background workers; Resume re-acquires a compute permit before entering
the next execution slice. Synchronous local script verification on a
`ComputePool` worker cooperatively interrupts via its exclusive per-worker
`Pause` token on `BlockScripts` or `External` pause and hands off to the
interruptible async `VmRunner`. Already admitted non-VM synchronous steps can
finish, so a pause request does not establish VM quiescence. Ingress can still
queue bounded work. Reconciliation and publication have their own progress
requirements, described below, and remain outside this gate.

## Verification budgets and proof reuse

The transaction source selects a CPU-time budget only for network relay and
proposal verification. Local RPC submission, test submission, dry-run and recovery
have no time limit and use synchronous canonical verification. All sources
hand off their runtime worker during computation. This covers every poll of
canonical verification, including synchronous
verifier construction and scheduler preparation, as well as each VM child.
They pass the computation gate before starting and retain their work until
verification returns. Network verification uses the controlled VM child
with pause/stop/join. Only a matching witness can promote an existing remote
job to proposal priority. Promotion preserves its peer and deadline. A different
witness cannot replace an in-flight body. Local and recovery jobs retain their
source.

Before accepting work, the pool calibrates the node's VM backend across two
fixed, reviewable synthetic kernels: an arithmetic/stack loop and a conditional
branch loop with 256 KiB page-strided memory traffic (64 × 4 KiB pages), each
running to five million cycles. Every `(kernel, ScriptVersion)` pair runs three
samples using the calling thread's CPU clock; the median suppresses isolated
measurement noise and the slowest per-cycle rate and slowest loading time set
the active timing. Loading uses fixed metadata, without ELF parsing or provider
I/O. The [budget adapter](../../src/runtime/verification/calibration.rs) keeps a
conservative 16× safety margin, lazily counts distinct non-TypeID script groups
only when a declared network cycle budget needs the per-group startup allowance,
and floors small
declarations at one full loading/execution quantum. Neither rate nor startup is
a user setting or learned from peer transactions. To stay resilient across CPU
frequency shifts (such as cloud burst credits or heterogeneous P/E-core
migration) without risking peer calibration poisoning, trusted synthetic
recalibration refreshes lazily on `ComputePool` under a single-flight guard
every 10 minutes and on `ExcessiveVerifyTime` pressure with a 60-second
cooldown.

Declared network cycles select
`min(cap, max(minimum, per_group_load * script_groups + ceil(cycles / rate)))`,
capped at one minimum target block interval (`MIN_BLOCK_INTERVAL`, currently 8
seconds). Network work without a declaration and failed calibration both use
this internal cap. It is not a user setting. Native integration builds enable
the `test` Cargo feature to override `max_tx_verify_time_ms`; the field and its
parser do not exist in production builds.

Because `ExcessiveVerifyTime` never records a persistent rejection or bans a
peer, `Store` maintains a bounded (1,024-entry), non-persistent 30-second
in-memory `DeadlineCache` keyed by `(tx_hash, witness_hash)` that applies solely to
replayed `Source::Remote` submissions and clears automatically on chain tip
advances and generation resets; local RPC submissions, recovery, proposals and
changed witnesses are never blocked. `Queues` additionally uses a bounded
`DeadlineCache<PeerIndex>` for work-conserving soft peer pacing when a remote
peer exhausts a budget or burns
at least 1 second of VM CPU on a transaction: honest peers and trusted work run
ahead of the paced peer while contention exists, yet the paced peer is still
served immediately whenever no unpaced work is runnable. Pacing deadlines are
recorded atomically inside the committing write lock (`Commit::pace_peer`),
survive bounded fork recovery (`Queues::take_lanes()`), and reset explicitly on
full generation clears/resets (`Queues::take()`) so stale pre-reset jobs can
never pollute the next generation.

Shared script proofs bind witness content, VM rules and resolved input/cell-dep
origins observable through header dependencies. Confirmation and reorg can change
the latter without changing the transaction hash. The canonical verifier derives
and checks this key as well as the pool/block cache callers.
Header/extension syscalls and cache identity share
[`header_visible_origin`](../../../script/src/syscalls/mod.rs). Changes to this
rule must preserve the independent syscall visibility and cache identity tests.
Expanded dep-group members have cell-dep indexes; group containers do not.

An Accepted owner retains its canonical script proof and derives cycles from that
proof. Shared-cache eviction therefore does not erase the result while the
transaction is waiting for proposal or block space. Internal fixtures carry only
synthetic cycles and cannot publish a canonical proof. Recovery verifies again;
neither persistence nor a declared cycle count can reconstruct this authority.

The [pool executor](../../src/runtime/verification/execution.rs) shares one remaining
CPU budget across ordinary VM groups and resumptions, dispatching production VM
slices onto `ComputePool` (`TxPoolCpu-*`) under `permitted` priority to avoid
`tokio::spawn` / `block_in_place` thread churn. Each slice returns its scheduler
ownership with its result and a CPU receipt taken on the execution thread.
Joining the slice acknowledges suspension and debits its CPU use before any
resume; there is no separate pause acknowledgment protocol. Determined consensus
failures (nonzero exit codes or non-`Pause` VM errors such as `CyclesExceeded`)
always take precedence over simultaneous budget exhaustion so invalid
transactions cannot hide behind `ExcessiveVerifyTime` to evade rejection or
peer banning; budget exhaustion still prevents over-budget successful slices
from entering the pool or relaying.

The private [CPU clock](../../src/runtime/verification/cpu_clock.rs) separates two roles.
The synchronous execution owns a precise timestamp that cannot move to another
thread. A transferable monitor observes the target thread's CPU progress and
requests a cooperative interrupt when it observes exhaustion. Remote reads
can lag, fail after thread exit, or include later work after the slice returns.
They never debit the budget or override the final receipt. Monitor failure joins
the child before deciding the outcome and rechecks completion before stopping
work; a stale observation cannot poison a completed slice's resume. The monitor
and interrupt belong to that slice and cannot affect its successor. Dropping the
caller interrupts and cancels its owned slice.

Checks sleep for the observed remaining CPU allowance, with a 1 ms floor matching
Tokio's timer granularity. Commands do not reset that wait. Suspend and Stop
interrupt immediately, without waiting for the next CPU check. OS scheduling,
remote counter lag and cooperative interruption still affect when execution stops;
this is not a hard wall-clock deadline. The precise receipt decides exhaustion,
including when normal completion races the monitor.

Queueing, suspension, parent polling delay, OS preemption and off-CPU provider
waiting spend no CPU budget. Root and dynamic program loading and provider CPU
work remain inside the charged scheduler slice. Calibration uses the same precise
thread CPU metric. If a receipt cannot be measured, the runner cannot accept or
resume work; a determined VM error or nonzero script exit still reaches canonical
error attribution. Other measurement failures are retryable local interruptions,
never malformed transactions. Type ID, cycle accounting and script error
attribution remain in the canonical verifier; the pool supplies its execution
policy.

## Settlement and failure

The [worker](../../src/runtime/pool/execution.rs) owns its
[`WorkClaim`](../../src/core/store/claim.rs) through settlement. Acceptance,
rejection and requeue borrow the claim without acknowledging it; only the worker
calls `WorkClaim::mark_handled()` after successful settlement, including its
orderly-stop path. The active reservation is released only when the `WorkClaim`
drops, after its computation results. Owner residency and effect-batch capacity
have separate lifetimes and are not released by that marker.

[Ingress](../../src/policy/ingress.rs) (`ResolutionChange`) prepares the exhaustive resolution
result once off-lock before `commit_attempt` (reusing `Resolved::charge()` computed by `Resolved::try_new` in O(1), and pre-building any waiting notice inside `PreparedBatch` so retries under `NoticeOutbox` backpressure neither rebuild nor destroy effects inside `state.write()`), then commits against the single `WorkClaim` context (`is_owner` + `validate_premises`): `Verify` installs Verify;
`Wait` installs its keys and reserves the prepared parent request only after quota succeeds; `Reject` commits the rejection. Fresh P2P and
proposal batches also use `commit_ingress_chunk` to commit conflict-free,
within-budget prefixes of up to 32 transactions under a single write lock while
preserving proportional Tokio cooperative yields and exact single-transaction
fallback for duplicates, promotions, bans or quota refusals.

| Outcome | Who continues and what is retained |
|---|---|
| Stale verification premises | Worker requeues Resolve, or observes that a successor already owns progress |
| Outbox/chain pressure | Pool waits on state/capacity notifications and retries; owned work stays charged |
| Ordinary resource or verification rejection | Worker commits a rejection; stale rejection premises also require requeue |
| Structural fault | Generation stops normal use and becomes ineligible for persistence |
| Orderly cancellation | Worker settles/requeues work or observes its successor before leaving |

Capacity waits follow the refused gate. A full outbox waits for `outbox.room` or
`store.changed` notifications. Both subscriptions precede the attempt, so an
enabling change before the first wait poll is retained.

`Pool::commit_attempt` returns the successful attempt's result. Local admission
pairs its rejection outcome with the committed batch; reconciliation pairs the
batch with whether bounded recovery was used. Failed retries leave no separate
completion result for the caller to reconcile with the returned batch.

Fault detection belongs to its boundary. Outbox accounting or publisher failure
sets the shared fault flag and wakes outbox waiters; the service supervisor
observes publisher termination and calls `Pool::fault()` to stop and wake the
whole generation. Publisher failures have their own metric. `TypedFault` counts
the first transition made by `Store::fault()`, not every cause of a closed pool.

## Resource and lifetime bounds

[ResidencyLimits](../../src/constants.rs) derives byte ceilings from serialized
capacity, shared by admission, reorg payload and persistence-read bounds.
[Limits](../../src/core/limits.rs) divides those ceilings into envelopes once;
[residency](../../src/core/entry/resolution.rs) defines retained charges.
[Maintenance](../MAINTENANCE.md#configuration-and-capacity) owns defaults and tuning.

| Population | Ownership and bound |
|---|---|
| Accepted | Separate serialized bytes, conservative retained bytes and item count |
| Pipeline | Raw, resolved, waiting and recovery owners; charged bytes, items and edges |
| Active jobs | Derived with compute permits via [`ConcurrencyPlan`](../../src/core/limits.rs) for `W = max_tx_verify_workers` (including zero) and `N` runtime workers: `W+2` baseline global slots, expanding to `W+3` only when `W > 0` and `N` grants the second trusted local compute permit (`local_headroom == 2`, keeping at least `3` runtime cores reserved for control/RPC I/O, chain/template/publisher and OS/network headroom); `W+1` remote, `ceil((W+1)/4)` per peer; envelopes reserved from pipeline capacity without shrinking per-job caps |
| Remote/per-peer retention | Subquotas preserve trusted room under remote pressure |
| Replacement history | Charged to pipeline and smaller optional-history quotas |
| Effects | Complete batches reserved before commit, with remote limits and trusted/critical headroom |
| Scratch/concurrency | Bounded captures and graphs, fixed workers, bounded channels/read handlers and paged maintenance/relay work |
| Packing cache | At most one `CachedProposals` (delta-maintained via `status_changes_all_raw`), `CachedGraph` (numeric edges/aggregates + weak owner identities) and `CachedPacked` (keyed by `(view, proposed_revision, max_ancestors)` plus `PackingCompleteness` and optional `ValidatedDao { cellbase_hash, dao }` on all-pass `calc_dao`: `AllEligiblePacked` reuses across any limits >= used, `ExactLimitsOnly` reuses only on exact `built_limits`) in the template loop; invalidation releases stale entries before replacement construction |

Each active permit reserves the same immutable per-job byte/edge envelope, so
active capacity is represented by total, remote and per-peer job counts. Those
counts have a separate mutex from owner charges. Selection obtains its permit
before removing queue work; refusal changes neither counters nor selection.
The permit retains its original peer until drop, even if a later owner promotion
changes the transaction's source.

Full owner captures (`capture_all` / `capture_accepted`) acquire one
`AuthorityState` read lock (`Store::state_read()`), clone the paired chain
`Snapshot`, lifecycle view/revision counters (`accepted_revision`,
`accepted_detach_revision`, `proposed_revision`), the requested owner
`Arc<Entry>` handles and two O(1) dependency flags. An empty `children`
index certifies that there are no pool parents (`no_pool_parents == state.children.is_empty()`),
and the incrementally maintained `state.spent_deps_count` counter certifies in
O(1) whether any accepted `cell_dep` targets a pool-spent cell
(`no_spent_deps == (state.spent_deps_count == 0)`) without scanning `cell_deps`.
Only when a flag is false does packing derive the corresponding edges from the
captured bodies after releasing the lock.

Capacity admission and replacement planning run directly
against live `state.usage` and `state.owners` under the single `AuthorityState`
write lock inside `Store::commit_with` (or read-only under `Store::preview_with`),
re-validating earlier off-lock owner and spender premises before applying edits.

Active waiters observe `ActiveBudget::active_changed`. Permit release or a quota fault
wakes them. Returning retained owner quota wakes maintenance through
`Store.changed`; it does not make another active job admissible.
Dependency availability notifies maintenance only when it schedules an eligible
waiter pass. A creation event deferred for every waiter still advances its pass.
Lifecycle changes and the end of a chain pause also wake maintenance.
A maintenance page refused by notice capacity also waits for outbox room;
chain-blocked pages ignore refunds that cannot release their gate.

Both fast-path and async direct local requests drop their heavy off-lock
payloads (including `PreparedAdmissionInput`, `Verified`, `candidate`, any
displaced `Phase::Verify` `before` owner) and release `ActivePermit` strictly
before awaiting outbox publication (`await_publication` / service-owned `wait_publish` task).
Only the request's `RequestGate` permit (held by the service-owned task so an
unpolled caller future never pins it past shutdown, and reclaimed immediately
via `reply.closed()` if a `WaitPublish` caller drops its future; `Arc<Pool>` is
always dropped strictly before releasing `RequestPermit`) and any async-fallback `direct` slot stay held until
publication finishes. Background jobs likewise release their worker and active
permit after commit because `Outbox` owns the remaining obligations.
Reconciliation and publication do not acquire compute slots.

Accepted owners store compact [`AcceptedResolution`](../../src/core/entry/resolution.rs):
resolved input cells (retaining cell outputs/metadata needed for child resolution
and block assembly) and an inline script proof, while `cell_dep` and `dep_group`
targets compact to [`CompactDep`](../../src/core/entry/resolution.rs) identity/provenance
records (dropping cell data and full outputs once verification finishes).
Retained-byte charges include the compact representation and proof. A selected
Verify job keeps its full resolved owner charge until replacement. Detached cell
backing must remain shared through the resolver; a final owner check cannot bound
an earlier duplicate allocation. Bounds include source/destination overlap,
container capacity and concurrent producers.

Full graph/query/template scratch, database caches, allocator overhead and VM
internals remain separate costs. Pool budgets are not a process-RSS cap. The local
VM CPU-time budget does not establish consensus invalidity or justify peer banning;
an exhausted attempt may be retried.

Controller ingress is a separate bounded population: [`RequestGate`](../../src/service/gate.rs)
enforces 512 ordinary permits (plus 16 external-read and 16 isolated
callback-read permits), and each remote transaction batch carries at most 1 MiB
of serialized payload. Admitted batch payloads alone can therefore occupy up to
512 MiB before container overhead. The network relay additionally limits its
outstanding batch submissions to 128. Accepted and pipeline byte charges start
inside the authority; they do not include these controller envelopes.

## Waiting, chain and recovery

Waiting records current missing cell keys. Invalid headers are rejected by canonical
resolution, not registered as waiters. Network sources may wait for an unknown
producer, including proposal work and remote work without declared cycles. Local
recovery requires a known preaccepted producer that can supply the exact output.
Maintenance rotates pages of at most 32 waiters, also bounded by the per-job
edge allowance, with at least one owner per nonempty page. Probe results are
shared within the page. Both the off-lock probe and the writer's final check
use the same readiness rules. Superseded identities are skipped. If a change
requires an unobserved chain cell, the decision must be retried.

Reorg uses a reliable bounded `ChainControl` lane. The block consumer waits for
reconciliation and its required publication, so that lane, the publisher and
reserved reads must remain live while pool computation is paused.

[Reconciliation](COMMIT.md#reorganization-planning-and-commit) prepares
block facts off-lock, plans under a shared read guard and commits through
`Store::commit_reorg_retry`. Independent admissions can leave a plan
valid. Only a stale plan retries with priority. While it retries, ordinary
writers and full-pool captures wait at `ReorgGate`. Point reads bypass that
gate and still acquire the state lock.

Paired snapshots supply proposal facts; `ProposalView` and
`TwoPhaseCommitVerifier` remain the canonical reference. Detailed capacity
refusal selects bounded parent-first recovery. Success logs the refusal and does
not imply every candidate was retained. An oversized command replaces the
generation against the exact successor snapshot.

During read-phase planning, reconciliation inspects live `AuthorityState`
directly without copying unrelated owners. Detached transactions supply recovery
witnesses at the same raw hash. Preaccepted owners check their full declared
dependencies, including inputs absent from Waiting's triggers. Conflict reports
follow input order before expanded cell dependencies. Conflict removal takes
precedence when its descendant closure intersects recovery, and neither closure
crosses a newly committed producer.

Accepted owner removal derives its input and output wake keys inside
`AuthorityState::apply_edits`, so reconciliation adds explicit block hints only
where that removal does not already supply them (and skips hint collection
entirely when `state.waiters` is empty). Preaccepted, canonical-only and
detached bodies still contribute their block points when waiters exist.

Rejection callbacks compute per-owner `live_total_with_scratch` inline before
the edits (sharing ancestor scratch buffers with no intermediate map). Proposal
callbacks use `SurvivingGraph`, which borrows the planned edits so a child whose
parent commits sees the correct ancestor count. Independent transactions need
only their own totals. Connected owners reuse `live_total_with_scratch` inline
against the live O(1) descendant index whenever the removed set is ancestor-closed
(including ordinary parent confirmation where children remain in the pool,
walking `SurvivingGraph` parents directly without relying on stale rank caches)
and the ancestor limit is proven. Every strict ancestor has a child, so the
number of non-leaves plus one is an upper bound. A current rank index supplies
another bound when no parent edges changed. Otherwise the planner checks the
affected surviving components, including unchanged owners, before emitting
callbacks in full transaction hash order.

Pending and Gap share the public pending callback, so moving between them emits
no second notification or fee-estimator sample. Entering or leaving Proposed
still publishes its corresponding callback. Ordinary attachment skips
detached-backing checks, while VM activation is compared once between the
previous and next snapshots regardless of proposal phase.

`ProposalView::status_changes_raw` supplies a bounded delta when available.
Reconciliation passes `LifecycleProposals` (`Raw` for bounded deltas, `Owners`
for large jumps) directly to `apply_lifecycle` so the writer never scans all
owners under `state.write()`. The writer installs edits against the old view
first, then advances Gap and Proposed counts against the final owner table
before installing the new view. This covers a proposal short ID passing to a
successor in the same commit.

Reorg invalidates a cell when its recorded block leaves the chain, even if
the producer is reattached at a new location. A cell resolved from the pool
has no block metadata. Its producer hash is enough to detect a detached
producer absent from the new chain. Affected readers and their descendants
leave accepted membership before recovery workers run.

[Canonical time verification](../../../verification/src/transaction_verifier.rs)
owns which resolved cells and inputs require maturity or `since` checks. Its
`transaction_depends_on_time` query and the checks use the same candidate selection.
Admission retains the query result with the accepted resolution; a detachment
moves those owners and their descendants to recovery. The pool does not maintain
another list of time-rule applicability conditions. In particular, expanded
dep-group members participate in maturity checks, while group containers do not.

Replacement history is optional. The history and pipeline quotas bound both
retention and recovery. Capacity evictions use only spare space. An admission
that replaces conflicting transactions can retire older records in original
arrival order within the same mutation budget. The group must fit as a whole
or the existing records stay in place. History has no remote deadline or accepted
timestamp. Blocked dependencies must all recover. Capacity-only victims can
retry on any input change or a fresh submission through normal ingress.
`RecoveryTriggers` also owns creation-event deferral. Trusted Waiting owners
still check for a lost producer after finding a key that can wait. Replay
revalidates bodies without restoring proof or blocker predicates.

Relay pressure can defer missing-parent hints to a bounded reconstruction
pass. Ordered results take precedence. A peer ban releases the affected
transaction hashes. If deferring hints cannot free an envelope for a new
acceptance or rejection, the mailbox replaces the last run of two or more
consecutive rejections or resets with one reset at the same position.
This preserves acceptances on both sides of the run. If every invalidation
is isolated, it keeps the longest prefix ending in an acceptance that fits
beside a reset and the newest result. An explicit reset that still cannot fit
supersedes the queue. A reset invalidates the known filter.
The sole consumer rechecks the bounded pending announcements
against accepted membership, outside the announcement lock. Only stale hashes
leave the cache. Survivors keep their original peer and broadcast order.
After the mailbox drains, `RelayDrain` rebuilds current waiting-parent
requests in bounded pages. Accepted results are not replayed.
The [relay module](../../src/runtime/relay.rs) owns both the mailbox and this
reconstruction cursor. It holds Store weakly; the public receiver cannot prolong
the service generation. Batched drains reserve a bounded prefix before removal
and preserve reset order and ownership on allocation refusal.

## Ordered publication and projections

[Effect constructors](../../src/core/outbox/effect.rs) select the required endpoints
and bound diagnostics before commit, separating request rejections
(`TxVerificationResult::Reject`) from accepted-member announcement withdrawals
(`TxVerificationResult::Withdraw`, emitted on explicit `remove_local_tx` so the
relayer drops pending broadcasts for the removed transaction and its accepted
descendants without fabricating a rejection record, callback, or peer penalty,
while preserving recent-known history). Inside `Store::commit_with`,
`Commit::commit` validates `preflight_edits` first, reserves the complete
`Outbox` batch second, and mutates live state third. A refused commit keeps no
speculative obligations.

[Outbox](../../src/core/outbox/mod.rs) appends that batch with its owner commit and
activates it after guards open. A later ready batch cannot overtake an earlier
unready one. Each batch settles, returns capacity and releases publisher/FIFO
references before the next. Callback-owned clones have their own lifetimes.
The dedicated `TxPoolPublisher` OS thread owns the endpoints for the generation
(falling back to Tokio's blocking pool via `spawn_blocking` only if thread creation fails) and parks on
`wake_lock`/`wake_cond` (`Condvar`) via `wake_epoch` + `publisher_sleeping`
(`Ordering::SeqCst`) whenever drained or idle—there is no timed polling sleep.
For non-blocking in-memory local fast-path batches (relay handoff and
non-blocking notification callbacks when no active `FeeEstimator` write lock is
required),
[`Publisher::drain_nonblocking_or_defer`](../../src/runtime/publisher/mod.rs)
(invoked inside `Store::commit_inner`'s post-lock completion boundary) flat-combines and
drains up to 32 ready non-blocking batches per round (at most 2 rounds) inline
under the same exclusive publisher lease without waking `TxPoolPublisher`.
A submission, removal, reconciliation or clear waits on its own batch. The
publisher marks that batch complete before it starts the next callback. A slow
callback can delay later batches, but the earlier request can return as soon
as its batch settles. If inline activation encounters contention, the lease
holder observes `publisher_contended` and wakes the background publisher.
Shutdown waits for publication to finish before retiring the endpoints.

`NoticeBudget::charged_by` owns cumulative quota membership: remote charges
remote, ordinary and total; trusted charges ordinary and total; critical charges
total. Per-batch limits are separate from these shared outstanding budgets.

One bounded rejection record supplies metrics, optional recent status and
diagnostics. Transient resource/time refusals keep their cause through publication
without entering the recent-reject index or database. Refused candidates attach
a bounded source/phase/peer context; Full additionally observes the five relevant
budget accounts. This snapshot is taken during rejection preparation after the
refusing operation returns, so concurrent usage may have changed. It does not
claim the exact reservation-time state.

The publisher emits these records at Debug under `ckb_tx_pool::rejection`, after
commit and guard release. An abandoned, stale or unactivated outcome emits none.
Expected RBF victim removal callbacks are excluded from candidate diagnostics;
their metrics, recent status, callback and relay obligations remain intact.
Context storage and bounded dynamic reasons are included in outbox byte charges.
The logger is a synchronous endpoint and must return for publication to progress.

Callback panic disables all callback kinds for that publisher; other endpoints
can continue. Relay disconnection disables relay publication. Recent-reject write
failure suppresses new writes for one second before another effect retries;
omitted records are not retained for replay. Publisher cancellation faults the
generation and preserves owned obligations. Synchronous endpoints must return for
publication and shutdown to progress; async abort cannot stop them.

Reserved bounded reads let callbacks query directly while their invoking admission
waits for publication. Direct callback mutation is rejected. A callback must not
join a helper thread that reenters the controller: its thread-local marker does
not follow that helper. In particular, preview and template requests from a helper
can wait behind ordinary handlers that are themselves waiting for publication.

Application transaction notifications are best effort. The
[notification service](../../../notify/src/lib.rs) uses bounded ingress and
subscriber channels. A full or closed channel immediately omits that delivery
and releases the notification's ownership; there are no deferred transaction
send tasks. Other subscribers can still use their channel space. The legacy
`notify_tx_timeout` configuration remains readable but is unused. These delivery
limits do not change ordered fee-estimator updates or pool commits. RPC subscribers
receive a best-effort event stream.

The optional indexer pool overlay is rebuilt from an authoritative input snapshot
after block synchronization, including startup and the existing poll interval
(2 seconds by default). The cache reuses its compact snapshot while the lifecycle
view and accepted population revision match. Replacement requires matching pool
and indexer tips; while the indexer is behind, the previous inputs continue to hide
their cells until its database has indexed the spends. This is an eventually
consistent view, not a synchronous read of pool membership. When no next block is
available, synchronization checks the indexed tip itself so truncation and
equal-height reorgs can recover without waiting for another block.

## Queries and templates

[Queries](../../src/policy/query.rs) expose transaction status only for accepted
owners and adapt missing-dependency Waiting to the RPC orphan count. Proposal-window
Gap and retained history stay separate from Waiting.
Every query snapshot is captured under one `AuthorityState` read lock
(`Store::state_read()`) and releases that lock before off-lock aggregation or
response formatting:

- `capture_summary` acquires `state.read()`, clones `state.snapshot` together
  with derived counters (`state.usage.accepted`, `state.waiting_owners.len()`,
  `state.proposed_count`, `state.unproposed_count()`, `state.last_updated()`)
  and the current `Queues` length (`queued_len()`), then releases the read lock
  before building `TxPoolInfo`.
- Replacement-fee reads (`query::transaction` via `Pool::transaction_sync`)
  bypass heavy-read permits (`Pool::reads`) and perform a single O(1) point
  read under `state.read()`, cloning only the target `Arc<TransactionView>`
  together with its accepted scalars, proposal status and—when
  `min_rbf_rate > min_fee_rate` and status is not `Proposed`—its exact live
  descendant closure aggregate from `state.descendant_aggregate_for(&key, value)`
  without cloning `Snapshot`, copying unrelated owners, traversing
  `state.children`, or invoking `block_in_place`. The read lock drops before
  formatting `TransactionWithStatus` and computing `min_replace_fee` from the
  O(1) aggregate.
- Detail queries (`Pool::detail_blocking`) separate lightweight lookups from
  cold full-pool ranking rebuilds:
  1. `Store::try_detail_without_rebuild` answers unknown/unaccepted hashes, hot
     `unproposed_ranks` cache hits (inline under `try_state_read()` when
     `fits_inline()`, or via `block_offload` under `state.read()`), and
     `Proposed` entries with a certified ancestor limit (inline when parent-free)
     without acquiring `Pool::rank_rebuild` or `Pool::reads`.
  2. When a cold rebuild is required, `Pool::detail_blocking` releases all
     `Store` locks, acquires the single-flight `Pool::rank_rebuild` guard,
     re-checks `try_detail_without_rebuild` (so concurrent cold callers share
     one rebuild per generation without touching `Pool::reads`), and only if
     still cold acquires one of the two `Pool::reads` heavy-read permits before
     `Store::rebuild_detail_permitted` re-checks the cache, captures O(1)
     scalar metadata and accepted owners under `state.read()` (with zero
     read-lock ancestor DFS), runs `RankedPriorities::rebuild` off-lock to
     compute both the full rank index and the queried transaction's ancestor
     aggregate in one traversal, and calls `install_unproposed_ranks` only if
     `view` and `accepted_revision` still match (an intervening batch invalidation
     clears `unproposed_ranks` and bumps `accepted_revision`).
- Full projections (`ids`, `entry_info`, `InputSnapshotCache::capture`,
  `estimate_fee`) acquire a `Pool::reads` heavy-read permit (`MAX_CONCURRENT_HEAVY_READS = 2`),
  clone `Snapshot` and owner `Arc<Entry>` handles under `state.read()`, and
  release the lock before running off-lock aggregation, sorting, or input-set
  construction.

Recent-reject database reads retain their provider's blocking boundary, and
cancellation or shutdown while waiting on `Pool::rank_rebuild` or `Pool::reads`
wakes cleanly and retains neither a permit nor captured owners.
Optional fee overflow leaves transaction status visible.

The sole [template driver](../../src/runtime/template.rs)
captures accepted owners, builds outside Store guards, pre-converts the
`JsonBlockTemplate` once on publication, and validates selected-owner,
lifecycle (`accepted_detach_revision` O(1) fast-path when no accepted owner
was removed since capture) and uncle sources before publication to
BlockAssembler. Unrelated additions need not invalidate output; selected-owner
replacement and same-tip clear do. Mandatory base bytes are checked before
optional fitting. Each template request creates one absolute 30-second deadline at controller
entry and threads it through `wait_ready`, cache validation (`read_template_at`),
refresh waits, JSON response materialization (`materialize_response`), and final
delivery. Every public `get_block_template` call acquires its bounded
`RequestGate` permit (`Ordinary` for external callers, isolated `CallbackRead`
for nested callbacks) and spawns one bounded executor task that retains that
permit until work completes. The caller awaits the oneshot reply independently
under `timeout_at(deadline, reply_rx)` and rechecks the deadline before
delivering success; if the caller times out while construction is still running,
the executor keeps the permit until construction finishes (preserving shutdown
drain and lane isolation) and silently discards the late template.

The driver coalesces same-lifecycle membership changes for 100 ms. A
shorter positive `update_interval_millis` shortens that window. Zero
disables miner delivery while preserving background batching. Explicit
reader and uncle requests bypass that wait. Lifecycle changes, stop and fault
interrupt it through Store's state notification; maintenance-only wakes recheck
the state without renewing the deadline. Subscriptions established before capture
retain notifications arriving during construction. The driver checks terminal
state before starting a new synchronous build; work already started retains its
existing completion boundary.

`BlockAssembler::new` validates an empty template and consumes its initial work
ID before startup succeeds. It retains no current output until the driver first
publishes. Every prepared or published `CurrentTemplate` carries its required
source. Readers wait for publication and wake on stop or fault. Configured
miner endpoints with a nonzero interval share one delivery worker. The first
publication is delivered immediately. Subsequent deliveries observe the full
configured interval and use the latest published template. HTTP recipients
share one encoded body. Script commands receive the same JSON as an argument.

Each uncle cleanup plan (`CandidateUnclePrune`) carries its version tag. Under
the candidate lock, `CandidateUncles::try_prune` validates that version before
applying cleanup; an obsolete plan is returned intact for destruction outside
Store guards.
Uncle delivery uses an independent lock, so a changed version requires recapture
even if the chain and selected owners still match. A selected transaction outside
its own captured candidates is instead an internal fault.

On a rebuild, the driver reuses cellbase and extension payloads within the same
lifecycle view. It computes DAO for the final selection and assigns each attempt
a fresh work ID and time. An unpublished stale attempt therefore leaves a gap
in the monotonically increasing work IDs. DAO cell-liveness memoization is a
separate, block-size-bounded LRU keyed by compact outpoints; a tip change clears
it, and unknown results are cached too. Hits refresh recency. This preserves hot
entries through same-tip churn but adds LRU maintenance to full scans.

Before publishing, the driver attempts to refresh the shared script cache with
the retained proofs of the final DAO-selected transactions. Proposal-only and
filtered owners contribute no proofs. This temporary collection is bounded by
the selected block contents and is released during publication. Cache contention
skips the refresh without waiting or holding Store guards. A later block verifier
still derives and checks the full semantic key; a miss or a changed origin/rule
executes canonical verification. An unpublished stale template can leave valid
proofs in this bounded cache, just as an admission attempt can.

[Packing](../../src/policy/packing/mod.rs) borrows the immutable accepted owners
from that capture. One [compiled causal graph](../../src/policy/packing/graph.rs)
supplies numeric parents, children, a topological order and exact ancestor totals.
Construction validates endpoints, cycles, ancestor limits and arithmetic for all
captured entries, including Gap and Pending. Merged ancestors are deduplicated
with reusable traversal scratch rather than a retained closure per entry.

Repeated package and descendant walks use a borrowed traversal pass. Starting
the pass advances its checked epoch; `push` marks each index on first discovery
before queueing it, keeping the DFS stack strictly `O(V)`.
Each algorithm retains its own adjacency, filtering and aggregation rules.

Candidate phases come from the current `ProposalView`, with Proposed taking
precedence over Gap. A temporary sorted lookup is used only when it has no more
entries than the declared query count, and is released after capture. Selection
orders a heap by exact ancestor fee rate and weight, then arrival, hash and local
index. Fee estimates consume only the needed score prefix. Only causal parents constrain proposal eligibility,
package membership and ancestor fees.

Proposals start with the highest-scoring Pending candidate and emit its Pending
prerequisites first via `Selection::proposals(budget.proposal_slots())`, bounded
once by `OptionalContentBudget`. An iterative post-order walk crosses Gap and Proposed
members without re-proposing them, since an earlier prerequisite may still be
Pending. One visited mask covers all candidates; shared prerequisites are walked
once. A closure larger than the available slots contributes its dependency-first
prefix, so even low-fee parents can advance before their consumers.
Tentative uncles provide no proposal coverage: `OptionalContentBudget::fit_uncles`
gives selected proposals byte priority, verifies their count stays within
`proposal_slots()`, and selects compatible uncles in order up to the remaining
byte budget. It needs a proposal lookup set only when an uncle can be included.

For `N` owners and `P` causal edges, this additional proposal walk
visits at most `N` nodes and `P` edges, uses `O(N)` scratch and emits at most the
proposal limit. Its heap still ranks at most `N` candidates. Each DFS frame holds
one node and its remaining parents, so wide rows do not queue an edge-sized stack;
there is no recursive call stack or retained closure per candidate. Zero proposal
slots skip the heap and walk; an empty Pending heap needs no traversal storage.

Each call owns its budgets and candidate states, copying ancestor totals on the
first adjustment. The initial heap and modified-score set each hold at most the
captured population. Selected packages leave the queue together; score changes
reach remaining descendants through selected intermediates. Retirement visits
each child use once, but this does not bound all score-update work linearly.
After the first successful package, remaining bytes below the smallest initially
queued transaction's own size stop selection; using own size keeps residual
children eligible. Near integer limits this shortcut is disabled to preserve overflow
checks. The consecutive-failure bound applies from the first attempt.

[Packing precedence](../../src/policy/packing/ordering.rs) separates conflict
checking and conditional reader-before-spender ordering by caller responsibility:
- **Admission:** `AuthorityState::preflight_owner_conflicts` rejects any input
  conflict before a transaction can enter the accepted population, and
  `membership::validation::validate_order` checks `(causal ∪ read-before-spend)`
  executability over the candidate's ancestor closure.
- **Block template packing (`Selection::order_selected`):** derives
  conditional reader-before-spender pairs (including expanded dependency
  groups), verifies no duplicate inputs exist among the selected transactions,
  and builds the induced local execution graph lazily over only the final
  selected subset (`0..selected.len()`), skipping the pass entirely in O(1)
  when `no_spent_deps` holds. A transaction reading its own input introduces no
  self-edge.
- **Persistence replay (`replay_transactions`):** orders all accepted bodies
  across every proposal phase, deriving conditional reader-before-spender pairs
  and checking for duplicate inputs across the full accepted population via
  `conditional_edges` in `replay_order`, and likewise skips that scan in O(1)
  when `no_spent_deps` holds (relying on `AuthorityState`'s disjoint-input
  invariant).

A spender can enter the block without a reader. When both are selected,
the reader must execute first. If the selected order already satisfies every
pair, it stands. Otherwise a topological pass combines causal edges and
conditional pairs within the selected population (recording the per-row split
so causal descendants reuse the same CSR adjacency without building a second
graph), preferring selection order among ready transactions. When a cycle
remains, `CycleBreaker` restricts Kosaraju SCC discovery to the monotonically
shrinking unemitted residual: singleton SCCs and the sole survivor of any
2-node SCC immediately leave the cycle search while remaining eligible for
packing and causal-closure removal. In each cyclic component, the last selected
member and its causal descendants leave the block. After 64 rounds, each
remaining cyclic component keeps only its first member, subject to causal
closure, and stops immediately. Dropped transactions leave space unused in this
template. On confirmation of a spend, reconciliation removes remaining readers
and their descendants. Persistence orders all accepted bodies separately.

The sole template loop caches three independent layers in
[packing/cache.rs](../../src/policy/packing/cache.rs):

- `CachedProposals`: maintains a hash-indexed projection of `ProposalView`
  across same-tip captures and updates incrementally via
  `ProposalView::status_changes_all_raw` on direct successor transitions
  (rebuilding from scratch when the proposal window jumps outside the bounded
  delta or becomes non-successor).
- `CachedGraph`: reuses one compiled causal graph when the ordered
  accepted-owner identities and ancestor limit match exactly; parent-free
  captures (`no_pool_parents == true`) skip `CachedGraph` entirely and use the
  direct `pack_independent` fast path. Weak identities prevent allocation reuse
  from masquerading as a hit; they retain retired `Arc<Entry>` control blocks
  without keeping transaction or resolved payloads alive.
- `CachedPacked`: reuses the packed proposed `Vec<Weak<Entry>>` selected owner
  handles across pure `Pending`/`Gap` churn whenever
  `(view, proposed_revision, max_ancestors)` matches, every cached owner is
  still live, and the packing algorithm's `PackingCompleteness` proof holds:
  - `AllEligiblePacked { used_bytes, used_cycles }`: every eligible `Proposed`
    transaction was packed before conditional ordering, so any `limits` with
    `used_bytes <= limits.serialized_bytes && used_cycles <= limits.cycles`
    produces the identical initial heap, zero capacity failures, and identical
    output across proposal-count or uncle-driven limit changes.
  - `ExactLimitsOnly`: at least one eligible `Proposed` transaction was excluded
    by entry filtering, remaining capacity, or failure/tail bounds, so reuse is
    permitted only when `limits == built_limits` exactly (guaranteeing
    `CacheHit(state, limits) == FreshPacking(state, limits)`).
  Packing produces only ordered candidate positions (`PackOutcome`), so no
  `TxEntry` or `ResolvedTransaction` is allocated during selection. Inside
  `PackingSession::pack_with_dao`, when in-place `BlockAssembler::calc_dao`
  retains all packed transactions, `CachedPacked` also records private
  `ValidatedDao { cellbase_hash, dao }` so subsequent `Pending`-only refreshes
  or unchanged cellbase rebuilds skip redundant `TransactionsChecker` and
  `DaoCalculator` work without retaining retired transactions.
  `TemplateSource::from_selected` records selected owners and script proofs
  directly from the final `&[Arc<Entry>]` slice without cloning the full
  accepted pool or hash-scanning owners.

Proposal phases come from the new snapshot on every call, and publication still
validates original selected owners, lifecycle (`accepted_detach_revision` O(1)
fast path when no accepted owner left) and uncle sources. A mismatch drops the
old graph and identities before construction; an empty capture clears the old
contents. Stop/fault releases the loop's cache. One-time queries build only the
numeric graph and retain no weak source identities. Admission maintains no
packing cache and takes no additional lock.

For `N` captured owners and `E` direct causal edges, retained graph/cache storage
is `O(N + E)`; accepted item, byte and ancestry limits bound its producers. A cache
miss temporarily overlaps the previous cache with fresh borrowed-candidate metadata,
including the temporary proposal lookup, then replaces it. Selection scratch,
output ownership and separately bounded read
handlers add to that cost. The driver already serves valid complete templates from
BlockAssembler, so repeated RPC reads do not establish graph-cache hit traffic.

## Startup and shutdown

```mermaid
flowchart TB
    A["Validate configuration<br/>Load and dependency-order bodies"] --> B["Replay through verification<br/>Reserved reads and publisher live"]
    B --> C["Open RequestGate"]
    C --> D["Cancellation: close RequestGate and stop workers"]
    D --> E["Await gate.wait_drained() and background task joins"]
    E --> F["Close and join publisher"]
    F --> G["Save eligible, fully drained generation"]
```

[Builder](../../src/service/builder.rs) (`RunningGeneration`) owns startup replay, serving, and both drain phases. Each has a 30-second
grace period; expiry faults the generation, aborts and joins service tasks, and
skips save. Dropping a worker interrupts its VM slice, but a slice already inside
synchronous provider work may outlive these joins and retains its own resources
until it returns. Runtime shutdown still waits for that work, so the grace periods
are not total shutdown bounds.
`stop()` signals cancellation and wakes suspended work; it remains terminal for
that service generation, including if the block consumer later requests Resume.
`service_started() == false` precedes complete joins.

[RequestGate](../../src/service/gate.rs) bounds ordinary requests (512),
external reads (16) and callback reads (16). It handles startup readiness and
graceful shutdown draining directly on caller tasks without intermediate
`Message` channels or dedicated `RequestWorker` OS threads. Before startup
replay finishes, nested publisher reads use the callback lane while external
requests wait on `permit.wait_ready()`. Every direct
request runs inside unwind containment (`catch_unwind`), so a handler panic
records `HandlerUnwind`, faults the generation, closes `RequestGate` and cancels
the service signal. Dropping an unstarted builder closes `RequestGate` through
`ClosingGate`. During normal shutdown, the builder closes `RequestGate`,
cancels the service signal, stops `Pool`, awaits both `gate.wait_drained()` and
all `background` task joins, then closes and joins the publisher before saving
persistence. The publisher runs callbacks and waits for them to return.

The publisher task reports the service result. A separate one-shot channel
tracks the lifetime of the native thread, including release of its endpoints.
If the generation is cancelled or a drain times out, cancelling the task
signals failure without joining the thread. After closing intake, the builder
hands an unfinished lifetime wait to the runtime. It occupies no blocking
slot while the runtime is running. Normal runtime destruction waits for any
entered callback to release its endpoints, even if the wait never polled.
A callback that never returns can therefore delay runtime destruction.

A submitter can borrow the publisher lease only to drain a non-blocking
in-memory prefix. If the dedicated thread cannot start, the fallback task
signals cancellation before reclaiming the lease on an abnormal exit.

Chain updates remain reliable during normal startup, before public readiness.
The unstarted builder owns the capacity-one receiver: chain callers wait for
the builder to start or be dropped. Calling `stop()` signals cancellation but
does not release a receiver still held by an unstarted builder; its owner must
start or drop it. During shutdown, an admitted command can complete or fail
because the receiver closes. A successful response still establishes that its
required publication completed. These ownership boundaries are exercised by
the [builder lifecycle tests](../../src/tests/service/lifecycle.rs).

Offline import and replay consume [SharedPackage](../../../shared/src/shared_builder.rs)
through `into_chain_services_builder()` to release unused pool receivers before
processing blocks. Replay owns a [ChainServiceScope](../../../chain/src/init.rs)
that joins chain threads before deleting the temporary database.

Loading and dependency ordering finish before workers start; preparation failure
is logged and startup uses an empty replay set. `PreparedReplay` is the consumed
result of that preparation, preserving accepted order and sorting/deduplicating
recovery before the background service starts. Saving uses the captured accepted
graph to order resolved parents and readers before spenders, across all proposal
phases. Conditional cycles retain the remaining bodies in causal order.
Saving also checks optional replacement history against the same chain snapshot
outside the pool lock. A missing cell proves a spend only when its producer
is recorded on chain. The save follows missing outputs from a pruned producer
to dependent history using both the raw body and recorded blockers, including
expanded group members. A live chain output stops propagation. Only optional
history enters this temporary index. Active recovery stays in the file,
and a save leaves live history intact for subsequent reorgs. Loading
preserves the accepted prefix. Raw bodies cannot reconstruct every expanded
dependency. Recovery bodies and v1 migration use
[dependency ordering](../../src/dependency_sort.rs), preferring earlier input
among ready entries and preserving original order for a cyclic cohort. Every
body passes normal admission. A faulted
generation preserves the prior file; [maintenance](../MAINTENANCE.md#integrating-callers-and-stored-data)
describes file compatibility and durability limits.
