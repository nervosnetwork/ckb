# Commit and concurrency

[Architecture overview](../ARCHITECTURE.md) introduces the core. This page explains
how [Store::commit_with](../../src/core/store/mod.rs) and
[AuthorityState](../../src/core/state/mod.rs) validate off-lock premises,
preflight invariants and commit coupled mutations atomically under a strict
acyclic lock hierarchy. [Execution](EXECUTION.md) owns the surrounding job and
effect lifetimes.

## Off-lock premises and live-state decisions

Heavy work (dependency resolution, canonical VM verification, compact resolved
payload construction) runs concurrently off-lock, including transactions that
share read-only `cell_deps`. Read-only admission previews (`test_accept_tx`)
validate completely under `state.read()` without acquiring the writer lock.
Final in-memory state commits intentionally serialize under `Store`'s
single-writer `RwLock<AuthorityState>` without multi-shard locking or
optimistic cross-shard retry cascades. Under the write lock, cached
descendant-aggregate lookups (`AuthorityState::descendants`) are $O(1)$ per
root, while full-pool eviction still scans bounded candidate bounds, removes
victim closures, and reconciles late-producer relationships; ordinary leaf
admissions complete in microseconds on warm single-entry paths, whereas large
batch evictions or fork reconciliations scale with the affected subgraph.
During off-lock resolution,
[Premises](../../src/core/entry/mod.rs) records the exact facts that authorized
that work:

| Observation | Why it is needed |
|---|---|
| Paired lifecycle view | Reorg or same-tip clear invalidates work even when a tip identifier alone looks unchanged |
| Positive owner identity (`Weak<Entry>`) | The same transaction hash can leave and reenter; an old worker must not act on its successor, and retained weak control blocks prevent pointer-reuse ABA without pinning retired payloads |
| Owner absence | A missing producer or predecessor can appear before commit |
| Observed input spender | RBF and backing validation must see whether an input's pool spender changed since resolution |

Inside `Store::commit_with`, `AuthorityState::validate_premises` checks those
off-lock observations first. Once they hold, policy decisions (`membership`,
`eviction`, `ingress`, `chain`, `waiting`) inspect the live, coherent
`AuthorityState` directly—there is no second multi-shard read-set cache or
optimistic conflict-retry loop for in-memory relations.

Indexes over transaction digests, proposal short IDs, and stack-owned 36-byte
`OutPointKey`s (`AuthorityState::spenders`, `cell_deps`, `waiters`, off-lock
`Premises`, and internal membership/packing lookup tables) share `FastHashMap` /
`FastHashSet` (`HashKeyBuildHasher`), which mixes up to 128 bits of key bytes
(plus Fibonacci-multiplied 32-bit output indices for 36-byte outpoints) with a
per-process CSPRNG-initialized key via 128-bit folded multiplication so offline
cross-node collision grinding cannot target either wire inputs or accepted
indexes. Neither representation retains any transaction buffer. Resolution
batches initial inputs, cell deps and static `SYSTEM_CELL` members under a single
`Store::observe_resolution` read lock (skipping redundant RocksDB lookups on
cached system cells and copying all pool cell payloads off-lock), and admission
precomputes accepted base charges off-lock before entering `Store::commit_with`
(initializing the detached compact relay hash lazily on `Commit` only so
`preview` and `plug` never allocate it). Single-owner commits pass through stack-allocated
`EditBatch::One` and `AccountUsage::plan_edits` (`UsageTransition`), while P2P
and proposal batches commit fresh prefixes in chunks of up to 32 transactions
(`INGRESS_BATCH_CHUNK`) under a single write lock via
`Commit::commit_fresh_resolve_prefix`.

## Reorganization planning and commit

`Store` pairs `RwLock<AuthorityState>` with a lock-free fast-path `ReorgGate`
(`pending: AtomicUsize` + `Mutex<()>` + `Condvar`). Normal writes
(`commit_with`), heavy full-pool captures (`capture`) and rank installs yield
before contending for `state` whenever `reorg.pending > 0`, while fast point
reads (`observe_resolution`, `read_template_at`, `capture_summary`,
`live_cell`, `compact_lookup`, `try_detail_without_rebuild`) never block on `ReorgGate`.

`chain::commit_reorg` runs in three phases via `PreparedReorg` / `PreparedFork`
and `Store::commit_reorg_retry`:

1. Build `PreparedReorg` (validating the fork and compacting detached
   transactions once outside the lock, shared across outbox retries and any
   bounded recovery fallback).
2. Under a shared read lock, `plan_reconcile` computes owner edits, wake keys,
   proposal updates and effects ([proposal callbacks](EXECUTION.md) see the
   graph after those edits), then packages the notice into a `PreparedBatch`
   outside the lock.
3. Under the write lock, `Store::commit_reorg_retry` borrows `&mut plan`,
   validates `ReconcilePlan::validate`, and commits via
   `Commit::commit_lifecycle` (preflighting edits and reserving the prepared
   notice before consuming the plan). On `Stale` or capacity retry, the write
   lock drops before the discarded plan is deallocated, and a stale plan retries
   under reorg priority.

A forward block with unchanged script rules and no preaccepted owners may
tolerate concurrent admissions. A new leaf that wakes an existing waiter
invalidates the plan. Unrelated recovery records do not. `AuthorityState::record_mutation`
retains the last 256 consecutive independent leaf insertions. Every other
mutation clears the log. The difference between the observed and current
epochs tells `leaf_inserts_since` how many records the plan needs. A shorter
log means a missing or incompatible change, so the writer retries. Otherwise
it checks each new owner against the block's transactions, spends and proposal
statuses. Even a full log can prove a plan valid if all intervening changes fit.

If reconciliation runs out of capacity, `commit_recover_bounded_fork` reuses the
already-built `PreparedFork`, prepares its critical `PreparedBatch` outside the
lock, captures candidates under a read guard, and acquires reorg priority only
on a stale retry. Detached bodies supersede matching owners. Priority sorting,
dependency sorting and arrival-number entry construction
(`build_recovery_entries`) all run after releasing that guard. Under the write
lock, `Store::commit_reorg_retry` borrows `&mut plan`, checks the view and
mutation epoch again, and executes `Commit::replace_generation_for_recovery`
(checking expiring peer bans, proposal short-ID uniqueness and `AccountUsage`
limits in a single in-place order-preserving pass over `plan.entries`,
bulk-installing the surviving `Phase::Resolve` prefix while preserving active
per-peer pacing via `Queues::take_lanes()`, and retiring previous state, queues,
and unselected tail payloads off-lock). Full generation resets
(`ClearScope::All` / `ClearScope::ResetTo` / `PreparedReorg::Reset`) instead
call `Queues::take()` to clear peer pacing as well. On `Stale`, the discarded
recovery plan drops outside the write lock; a writer that had already passed the
gate can force a fresh capture.

### Example: replacing an input spender

Suppose candidate B spends the same input as accepted A, and C depends on A.
Off-lock resolution and VM verification produce `Verified` plus its `Premises`,
and compact `AcceptedResolution::from_resolved` off-lock. Inside `Store::commit_with`:

1. `state.validate_premises` confirms the chain view, observed owners and spenders still match.
2. `evaluate_admission` inspects live `state.spenders`, `state.children` and `state.cell_deps` to compute the complete RBF victim closure `{A, C}`, validate backing, check producer ancestry and late-producer readers, and run unified capacity eviction if needed.
3. `plan_replacement_history` fits the whole group against history and pipeline capacity, crediting the previous candidate reservation. It retires older records only if the new group fits within the remaining mutation budget.
4. `state.preflight_edits` checks revision arithmetic, proposal short-ID uniqueness, peer bans, accepted-spender uniqueness, exact inline `AccountUsage` quotas and wake-pass bounds.
5. `outbox.commit` reserves the complete ordered notice batch.
6. `state.apply_edits` updates ownership, indexes, queues and resource charges together.
7. The write guard drops; `Store::commit_inner` marks the outbox batch ready, runs the commit's post-lock publication action (background `TxPoolPublisher` wake by default, or cooperative inline non-blocking prefix draining via [`Publisher::drain_nonblocking_or_defer`](../../src/runtime/publisher/mod.rs) on local fast-path admissions), notifies waiters/template driver, drops displaced `Arc<Entry>` payloads and retired `RankedPriorities` outside the lock, and propagates any publication fault to the initiating caller.

If any step in 1–5 returns `Stale`, `Rejected` or `Full`, nothing is mutated
and no partial victim removal becomes visible.

## Preflight, atomic mutation and lock hierarchy

The writer acquires `Store.state` before queue or outbox bookkeeping. The
following arrows show nested acquisitions, including the two paths that run
independently of the writer.

```mermaid
flowchart LR
    S["Store.state"] --> Q["Queue lanes (resolve -> verify)"]
    S --> P["Paced peers (DeadlineCache)"]
    S --> O["Outbox.state"]
    S --> C["Budget cooldown (DeadlineCache)"]
    S --> U["BlockAssembler.candidate_uncles"] --> T["BlockAssembler.current"]
    Q --> A["Active budget"]
    Q --> P["Paced peers (DeadlineCache)"]
    L["Publisher lease"] --> O
    L --> R["Callback read"] --> S
```

- `Queues::pop` reserves active memory before removing the selected entry.
  It releases the lane before looking up the owner. Clearing both lanes takes
  resolve before verify.
- The publisher releases `Outbox.state` before invoking a callback. A nested
  read can take `Store.state` under the publisher lease, so a writer must
  release `Store.state` before attempting inline publication. Callback mutation
  is rejected.
- No state or bookkeeping guard spans an await, database access, VM execution
  or callback. Displaced owners in `CommitOutcome::retired` drop after unlock.

```mermaid
flowchart TB
    W["Off-lock work<br/>Resolve · VM verify · Compact resolution"] --> L["Acquire state.write()"]
    L --> V{"Premises, policy &amp; preflight valid?"}
    V -->|No| X["Release lock; no state mutation"]
    V -->|Yes| O["Reserve complete Outbox batch"]
    O -->|Full| X
    O -->|Reserved| M["AuthorityState::apply_edits<br/>Owners, waiter registration, wakes"]
    M --> U["Release state.write()<br/>Activate Outbox · Notify · Drop retired payloads"]
```

`AuthorityState::apply_edits` has three passes.

1. For each changed owner, detach the old entry and attach its replacement.
   Update resource charges, graph indexes, queues and accepted revisions.
   Finish descendant updates against the resulting graph and invalidate ranks
   if a surviving descendant may need repricing.
2. Register new `Waiting` and `Replaced` rows against the final spender table.
   This makes creation-event deferral independent of edit order. New rows
   start at the `wake_epoch` high-water mark to avoid stale wake passes.
3. Start a wake pass for each distinct affected key with eligible waiters.

`preflight_edits` checks quotas, uniqueness and counter bounds before
`outbox.commit`. Applying the edits still checks internal invariants. A
structural fault closes the generation, wakes waiters and prevents persistence.
Allocation follows Rust's abort-on-OOM contract.

For lifecycle transitions (`apply_lifecycle`), owner edits install against the
old view first, then `gap_count` and `proposed_count` advance against the new
snapshot using `LifecycleProposals` (either bounded `ProposalView` raw deltas or
the pre-collected changed owner subset, never scanning all owners under the
write lock), and committed transaction hashes record into the bounded LRU cache
keyed by proposal short ID.

## Dependency, replacement and eviction decisions

[Jobs](../../src/runtime/jobs/mod.rs) resolve against the chain snapshot and accepted
overlay while recording producer/spender premises. A pool spend does not make
chain backing dead; [membership](../../src/policy/membership/mod.rs) and
[admission validation](../../src/policy/membership/validation.rs) decide RBF
and graph feasibility.
Admission requires every resolved cell that was observed spent as an input
during resolution to have its spender retired by this replacement, and every
pool-backed cell to retain a live producer after replacement. Non-ancestor
`cell_dep` readers may coexist symmetrically with a spender in the accepted pool
regardless of arrival order: a reader may arrive either before or after a
spender of the same live cell, and [packing](../../src/policy/packing/mod.rs)
orders a reader before the spender whenever both enter a block. A reader does
not contribute to the spender's ancestor score or proposal requirements.
Confirmation of the spend invalidates remaining readers and their descendants.

To prevent unexecutable transactions from entering the pool, admission checks
the combined `(causal ∪ read-before-spend)` graph and rejects any candidate
whose inclusion would form a cycle (such as a join depending on two mutually
read-before-spend parents). Admission also enforces an anti-pinning bound on
every surviving causal ancestor family (`MAX_POOL_MUTATION_CANDIDATES = 100`) so
no accepted transaction can become un-evictable or un-replaceable, and prices
post-verification `min_fee_rate` and RBF fee increments using cycle-aware
`get_transaction_weight`.

RBF counts shared descendants once, validates complete backing, and commits
candidate plus victims atomically. Replacement victims, late-producer
descendants and capacity victims share one 100-entry admission limit
(`MAX_POOL_MUTATION_CANDIDATES`), counting their union and excluding the new
candidate. Retiring old recovery records uses the remaining slots.
Self-eviction rejects the candidate with `Reject::Full` without
evicting incumbents.

### Unified capacity eviction

[Eviction](../../src/policy/eviction.rs) maintains one global ascending
`BTreeSet<EvictionKey>` index (`AuthorityState::eviction_bounds`). A key
stores only the owner's fee rate, arrival and hash. At a fixed status and
descendant count, this is exactly the order of the corresponding ranks.
Proposal changes and changes to descendants never move a key.

`select_victims` scans until the next lower bound reaches the best exact rank.
Protected ancestors include the candidate and surviving late descendants
in their score.

A pending candidate cannot evict a gap or proposed owner. In a mixed view,
the first pending key encountered proves that no earlier key is pending.
The scan records this key before applying candidate-specific exclusions.
Only a committed batch installs the inclusive lower bound. Deleting owners
preserves it, inserting an earlier pending key lowers it, and replacing the
chain view discards it. Gap and proposed candidates start at the beginning.

Within an admission the lowest remaining proposal status bounds every
surviving rank. The scan accounts for replacements and each newly removed
family member once. A candidate below that status cannot evict anyone.
A leaf at that status attains the bound, even after the last pending
or gap owner has been removed. These counts never change the live view.

Later rounds can skip removed owners and families that cannot fit the
mutation budget. These exclusions stay local to the admission. A surviving
family can change rank when it loses a shared descendant.

### Chunked unproposed priority ranks

[RankedPriorities](../../src/core/ranks.rs) (`AuthorityState::unproposed_ranks`)
orders pending and gap transactions by `AncestorRank` (ancestor fee rate and
weight derived from `Aggregate`, with a direct `AncestorRank::from_leaf`
shortcut for parentless leaves), then earlier arrival and smaller hash. Sorted
chunks target 128 entries, and a hash index locates the priority to remove.

`Pool::detail_blocking` splits `get_tx_detail` into two cost tiers:

1. **Fast path** (`Store::try_detail_without_rebuild`): unknown/unaccepted
   hashes, hot rank-cache hits (inline under `try_state_read()` when
   `fits_inline()`, or via `block_offload` under `state.read()`), and `Proposed`
   entries with a certified ancestor bound return immediately without acquiring
   `Pool::rank_rebuild` or `Pool::reads`.
2. **Cold rebuild** (`Pool::rank_rebuild` single-flight mutex + `Pool::reads`
   heavy-read permit -> `Store::rebuild_detail_permitted`): acquires the
   single-flight `rank_rebuild` lock outside all `Store` locks, re-checks the
   fast path (so concurrent cold callers share a just-installed ranking without
   touching `Pool::reads`), and only if still cold acquires a heavy-read permit
   before capturing accepted owners, rebuilding `RankedPriorities` off-lock, and
   calling `install_unproposed_ranks` when `view` and `accepted_revision` still
   match. Ordinary insertions and removals maintain the index incrementally.

A rebuild visits **all** accepted owners, including Proposed. The `longest`
field bounds their ancestor counts while the index is current. Removing an
owner can leave the bound conservatively high. A lower requested limit must
still be checked before reusing the graph.
