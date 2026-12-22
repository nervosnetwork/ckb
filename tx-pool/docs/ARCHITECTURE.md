# Transaction-pool architecture

Verification runs in parallel. One writer commits a change to the pool.
Notifications follow commit order after the writer releases the lock.

For example, a replacement may finish verification after another transaction
has joined the family it would remove. The writer checks the original spender
and chain view, then evaluates the family that exists **at commit time**.
A changed premise requires a retry. A changed family can change the eviction
decision without repeating script verification.

## The architectural core

```mermaid
flowchart TB
    R["Parallel work outside the lock<br/>Resolve cells and verify scripts"] --> C["Acquire the writer lock<br/>ReorgGate gives stale chain plans priority"]
    C --> P["Validate observations and evaluate live policy<br/>Replacement, ancestry, eviction and capacity"]
    P --> A["Reserve notifications in commit order<br/>Update owners, indexes, budgets and queues"]
    A --> U["After unlock<br/>Activate the batch, wake waiters and drop retired payloads"]
    Q["Direct requests<br/>TxPoolController and RequestGate"] -.-> C
```

| Concept | Responsibility |
|---|---|
| `Premises` | Retains the original off-lock observations (chain view, owner `Weak<Entry>` identities, input spenders) checked inside `commit_with` before mutating live state |
| `AuthorityState` | Single authoritative in-memory store holding owners, per-process-seeded `FastHashMap` digest and outpoint (`spenders`, `cell_deps` with exact O(1) `spent_deps_count`, `waiters`) indexes, child/peer/eviction indexes, inline account usage, compact `RankedPriorities` (`unproposed_ranks`), `proposed_revision`, `accepted_detach_revision` and the paired chain snapshot |
| `Store::commit_with` and `ReorgGate` | Serialize preflight, notice reservation and mutation. A stale chain plan gets priority on retry. After unlock the store activates the batch, wakes waiters and releases displaced owners. |
| `Outbox` & `TxPoolPublisher` | Publishes committed batches in order, separating request rejections (`Reject`) from accepted-member announcement withdrawals (`Withdraw` on explicit local removal). The publisher runs callbacks, database writes, bans and block updates. Only non-blocking in-memory effects may run inline under the same lease. |
| Direct `TxPoolController` & `RequestGate` | Executes reads and mutations directly against `Weak<Pool>` under bounded ordinary, external-read and isolated callback-read atomic lane counters plus a shutdown drain barrier—spawning admitted remote batches onto the service runtime and keeping one ordered `ChainControl` lane for chain/admin transitions |
| Sharded `TxVerificationCache` | Partitions verified `ScriptVerificationProof` entries into 64 hash shards so concurrent pool workers, template refreshes and parallel block verification never contend on a global cache write lock |

A transaction has one current immutable owner. Raw hash is its lookup key; the
`Arc<Entry>` instance distinguishes successive owners at that key. Witness hash
identifies VM payload. Expensive resolution, verification, template packing and
external calls stay outside `AuthorityState` locks.

A queued transaction crosses this boundary more than once: ingress installs its
first owner, resolution commits Verify or Waiting, and admission commits Accepted.
Queue selection and computation themselves do not change owner phase.

For replacement and capacity eviction, membership evaluates RBF, backing,
ancestry, late-producer edges and victim selection directly against live
`AuthorityState` inside the single-writer cut, after verifying that off-lock
`Premises` still match. If an observed spender, producer or chain view changed,
commit returns `Stale` without mutating state or reserving effects. Publication
is ordered, but never executes while `AuthorityState` is locked.

## Facts, owners and projections

```mermaid
flowchart TB
    S["Store.state: RwLock&lt;AuthorityState&gt;"] --> E["Immutable Entry<br/>Transaction · Arrival · Source · Phase"]
    S --> V["Paired chain view<br/>Snapshot + view counter + committed cache"]
    E -.-> I["Inline derived indexes<br/>Spenders · CellDeps · Children · Descendants · Waiters · EvictionBounds · RankedPriorities"]
    S --> Q["Leaf bookkeeping mutexes<br/>Queues · ActiveBudget · Outbox · DeadlineCache"]
```

The owner is the retained transaction fact; indexes locate and classify it.
Source records permissions/provenance, while phase records its current work or
accepted/recovery state. A phase change creates a new owner instance. The paired
view supplies chain context and invalidation. Public pending/gap/proposed position
is a projection against that view, distinct from the owner's admission phase.
Gap is the proposal-to-commit delay of the two-phase protocol. Missing dependencies
never assign Gap: Waiting owners count as orphans and have no accepted pool status.
[Entry and Source](../src/authority/model.rs) define these facts.

Policy modules (`ingress`, `membership`, `chain`, `waiting`) make atomic
decisions under the store's writer lock. `AuthorityState::apply_edits` updates
owners and their indexes together. A full clear replaces the entire generation.

`Pool` owns jobs, computation
admission, scoped verification pauses and request coordination. Block verification
pauses background workers across a chain backlog and pauses local RPCs only when
a block contains uncached scripts needing parallel VM execution, while
reconciliation and publication remain live. The builder owns startup and task
joins. Jobs, suspended VM state, active reservations and publisher endpoints have
their own lifetimes, explained in [execution](architecture/EXECUTION.md).
Consensus and VM truth remain in the canonical verification crates.

## Responsibilities in code

| Change or review target | Entry point |
|---|---|
| Direct request controller, execution context, local request ownership, admission gate and chain-control boundary | [controller](../src/service/controller.rs), [direct context](../src/service/controller/direct.rs), [local submission](../src/service/controller/local.rs), [gate](../src/service/gate.rs), [message](../src/service/message.rs) |
| Dedicated compute worker pool, compute permits and scoped pause control | [compute](../src/compute.rs) |
| Generation coordinator, background workers, submission, reads and persistence | [Pool](../src/authority/pool.rs), [execution](../src/authority/pool/execution.rs), [submission](../src/authority/pool/submission.rs), [reads](../src/authority/pool/reads.rs), [persistence](../src/authority/pool/persistence.rs) |
| Policy decisions | [ingress](../src/authority/ingress.rs), [membership](../src/authority/membership.rs), [graph aggregates](../src/authority/membership/graph.rs), [admission validation](../src/authority/membership/validation.rs), [eviction](../src/authority/eviction.rs), [chain](../src/authority/chain.rs), [chain recovery](../src/authority/chain/recovery.rs), [chain proposals](../src/authority/chain/proposals.rs) |
| Single-writer state, edits, descendants, waiters, commit boundary and budgets | [state](../src/authority/state.rs), [edits](../src/authority/state/edits.rs), [descendants](../src/authority/state/descendants.rs), [waiters](../src/authority/state/waiters.rs), [Store](../src/authority/store.rs), [commit](../src/authority/store/commit.rs), [ranks](../src/authority/ranks.rs), [budget](../src/authority/budget.rs), [charges](../src/authority/budget/charges.rs), [usage](../src/authority/budget/usage.rs), [active budget](../src/authority/budget/active.rs), [collections](../src/util/collections.rs) |
| Low-cardinality operational metrics | [metrics](../src/metrics.rs), [workspace metrics](../../util/metrics/src/lib.rs) |
| Retained representation and runnable work | [model](../src/authority/model.rs), [residency](../src/authority/residency.rs), [queues](../src/authority/queue.rs), [waiting](../src/authority/waiting.rs) |
| Resolution, canonical checks and sharded proof cache | [jobs](../src/authority/jobs.rs), [bounded resolution provider](../src/authority/jobs/resolution.rs), [verification](../src/verification.rs), [cache](../../verification/src/cache.rs) |
| Committed effects, endpoints and relay reconstruction | [notice](../src/authority/notice.rs), [effects](../src/authority/notice/effect.rs), [endpoints](../src/authority/notice/endpoints.rs), [relay](../src/authority/relay.rs) |
| Queries and mining output | [query](../src/authority/query.rs), [template](../src/authority/template.rs), [packing](../src/authority/packing.rs), [packing cache](../src/authority/packing/cache.rs), [compiled causal graph](../src/authority/packing/graph.rs), [packing run](../src/authority/packing/run.rs), [conditional ordering](../src/authority/packing/ordering.rs), [block assembler](../src/block_assembler/mod.rs) |
| Startup, shutdown and disk format | [builder](../src/service/builder.rs), [persistence](../src/persisted.rs) |

## Read the details

- [Commit and concurrency](architecture/COMMIT.md): premise validation, preflight,
  atomic single-writer mutation, lock order, unified eviction
  and chunked pending ranks.
- [Execution and lifecycle](architecture/EXECUTION.md): owner phases, scheduling
  and scoped block priority, resource lifetimes, publication, reorg, templates
  and shutdown.
- [Maintenance](MAINTENANCE.md): configuration, caller migration and diagnosis.
