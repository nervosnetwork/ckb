# Commit and concurrency

[Architecture overview](../ARCHITECTURE.md) introduces the core. This page explains
how [Store::commit_with](../../src/authority/store.rs) and
[AuthorityState](../../src/authority/state.rs) validate off-lock premises,
preflight invariants and commit coupled mutations atomically under a strict
two-level lock hierarchy. [Execution](EXECUTION.md) owns the surrounding job and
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
[Premises](../../src/authority/model.rs) records the exact facts that authorized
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

Blake2b-256 digest maps (`owners`, `proposals`, `children`, `preaccepted_owners`,
`ReaderSet::Many`, `Premises::owners`, `RankedPriorities::by_hash`) and compact
stack-owned `OutPointKey` (`[u8; 36]`, `Copy`) maps (`spenders`, `cell_deps`,
`Premises::spenders`, `ChainFacts::spent`) use the zero-dependency
`HashKeyBuildHasher` (mixing `OutPointKey` indices with bijective Fibonacci
hashing), eliminating both SipHash and `compact_packed` heap allocations on hot
indexes while preventing buffer retention by type. Resolution batches initial
inputs, cell deps and static `SYSTEM_CELL` members under a single
`Store::observe_resolution` read lock (skipping redundant RocksDB lookups on
cached system cells and copying all pool cell payloads off-lock), and admission
precomputes accepted base charges and compact relay hashes off-lock before
entering `Store::commit_with`. Single-owner commits pass through stack-allocated
`EditBatch::One` and zero-allocation `AccountUsage::check_single`, while P2P and
proposal batches commit fresh prefixes in chunks of up to 32 transactions
(`INGRESS_BATCH_CHUNK`) under a single write lock.

## Reorganization planning and commit

`Store` pairs `RwLock<AuthorityState>` with a lock-free fast-path `ReorgGate`
(`pending: AtomicUsize` + `Mutex<()>` + `Condvar`). Normal writes
(`commit_with`), heavy full-pool captures (`capture`) and rank installs yield
before contending for `state` whenever `reorg.pending > 0`, while fast point
reads (`point`, `observe_resolution`, `read_template`, `capture_summary`,
`live_cell`, `compact_lookup`) never block on `ReorgGate`.

`chain::commit_reconcile` runs in three phases:

1. **Off-lock preparation**: extracts canonical `ChainFacts` and compacts
   detached block transactions in parallel across threads (`std::thread::scope`)
   for large forks.
2. **Read-phase parallel planning**: under a shared `state.read()` guard (so
   concurrent RPC reads continue uninterrupted), plans conflicts, detached-header
   or rule-change recovery scans (which may scan the live owner table across
   threads when detached blocks or script-rule changes occur), descendant
   closures, `edits`, `effects`, wake hints, and localized connected-component
   proposal callbacks (`collect_surviving_component`, reducing callback
   aggregation from $O(|\text{pool}|)$ to $O(|\text{component}|)$).
3. **Atomic write cutover**: acquires `state.write()` via
   `Store::commit_reorg_releasing`, confirms the base view and either an
   unchanged mutation epoch or a bounded set of disjoint leaf insertions, then
   applies the plan. A conflicting commit triggers a retry under reorg priority.

If reconciliation runs out of capacity, `commit_recover_bounded` takes reorg
priority and captures candidates under a read guard. Detached bodies supersede
matching owners. The priority sort and dependency sort run after releasing that
guard. The writer checks the view and mutation epoch again before allocating
arrival numbers, checking expiring peer bans and retaining the entries that
fit. A writer that had already passed the gate can force a fresh capture.

### Example: replacing an input spender

Suppose candidate B spends the same input as accepted A, and C depends on A.
Off-lock resolution and VM verification produce `Verified` plus its `Premises`,
and compact `accepted_resolution` off-lock. Inside `Store::commit_with`:

1. `state.validate_premises` confirms the chain view, observed owners and spenders still match.
2. `evaluate_admission` inspects live `state.spenders`, `state.children` and `state.cell_deps` to compute the complete RBF victim closure `{A, C}`, validate backing, check producer ancestry and late-producer readers, and run unified capacity eviction if needed.
3. Optional replacement history is decided in **one single pass** against live `state.usage.history` and `limits.history` (no second lock retry).
4. `state.preflight_edits` checks revision arithmetic, proposal short-ID uniqueness, peer bans, accepted-spender uniqueness, exact inline `AccountUsage` quotas and wake-pass bounds.
5. `outbox.commit` reserves the complete ordered notice batch.
6. `state.apply_edits` mutates all owners, indexes, queues, `eviction_bounds` and `pending_ranks` infallibly.
7. The write guard drops; `Store::commit_inner` activates the outbox batch (or flat-combines callback-free in-memory local fast-path batches inline via `Batch::activate_nonblocking`), notifies waiters/template driver and drops displaced `Arc<Entry>` payloads outside the lock.

If any step in 1–5 returns `Stale`, `Rejected` or `Full`, nothing is mutated
and no partial victim removal becomes visible.

## Preflight, atomic mutation and lock hierarchy

The writer acquires `Store.state` before queue or outbox bookkeeping. The
following arrows show nested acquisitions, including the two paths that run
independently of the writer.

```mermaid
flowchart LR
    S["Store.state"] --> Q["Queue lane"]
    S --> O["Outbox.state"]
    S --> C["Budget cooldown"]
    Q --> A["Active budget"]
    Q --> P["Paced peers"]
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
    O -->|Reserved| M["AuthorityState::apply_edits<br/>Two-pass order-independent update"]
    M --> U["Release state.write()<br/>Activate Outbox · Notify · Drop retired payloads"]
```

Inside `AuthorityState::apply_edits`, mutations execute in an order-independent
two-pass sequence:
1. **Pass 1**: Skip no-op `Arc::ptr_eq` edits; detach all `before` entries from
   owners, spenders, `cell_deps`, `children`, waiters, peers, deadlines, queues,
   `eviction_bounds` and `pending_ranks`; attach all `after` owners and accepted
   graph edges; bump `accepted_revision` and `accepted_removal_revision`; bump
   `rank_generation` only when an accepted rewrite or a removal with surviving
   accepted children can reprice descendants.
2. **Pass 2**: Register new `Waiting` and `Replaced` rows against the final
   `spenders` table so `RecoveryTriggers::defer_creation_event(spent)` is
   independent of edit hash order, initializing newly created wait rows from
   the monotonic `wake_epoch` high-water mark so retired/recreated rows cannot
   alias stale wake passes.
3. **Pass 3**: Advance dirty wake rows (skipped in O(1) when `waiters` is empty).

`preflight_edits` checks every fallible condition before `outbox.commit` and
`apply_edits` run, with a zero-allocation fast path for single-edit commits.
Allocation follows Rust's abort-on-OOM contract; any structural integrity fault
sets the shared `faulted` flag, wakes all waiters and prevents persistence.

For lifecycle transitions (`apply_lifecycle`), owner edits install against the
old view first, then `gap_count` and `proposed_count` advance against the new
snapshot using the final owner table (bounded by `ProposalView` deltas when the
window is small, or full scan when large), and committed transaction hashes
record into the bounded LRU cache keyed by proposal short ID.

## Dependency, replacement and eviction decisions

[Jobs](../../src/authority/jobs.rs) resolve against the chain snapshot and accepted
overlay while recording producer/spender premises. A pool spend does not make
chain backing dead; [membership](../../src/authority/membership.rs) decides RBF.
Admission requires every resolved cell that was observed spent during resolution
to have its spender retired by this replacement, and every pool-backed cell to
retain a live producer after replacement. Earlier `cell_dep` readers may coexist
with a later spender in the accepted pool; [packing](../../src/authority/packing.rs)
orders retained earlier readers before the spender across blocks without adding
them to the causal ancestor budget.

RBF counts shared descendants once, validates complete backing, and commits
candidate plus victims atomically. Replacement victims, late-producer
descendants and capacity victims share one 100-entry admission limit
(`MAX_POOL_MUTATION_CANDIDATES`), counting their union and excluding the new
candidate. Self-eviction rejects the candidate with `Reject::Full` without
evicting incumbents.

### Unified capacity eviction

[Eviction](../../src/authority/eviction.rs) maintains one global ascending
`BTreeSet<EvictionRank>` lower-bound index (`AuthorityState::eviction_bounds`).
Each key uses pending status, the owner's fee rate, one descendant (itself),
arrival and hash. Neither proposal changes nor descendant changes require
moving the key. The true status and surviving family can only raise this rank.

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

Later rounds can also skip removed owners and families
that cannot fit the mutation budget. These exclusions stay local to the
admission. A surviving family can change rank when it loses a shared descendant.

### Chunked pending priority ranks

[RankedPriorities](../../src/authority/ranks.rs) lazily maintains pending and gap
transaction priorities in fixed-size sorted chunks (`CHUNK_TARGET = 128`) keyed
by `(AncestorsScoreSortKey, [u8; 32])`, paired with `rank_generation` and
`max_ancestors_bound`:

- A fresh or reset generation starts with `pending_ranks` unbuilt
  (`RankedPriorities::invalid()`), so admission and block-reorg writes incur
  zero rank-index CPU or memory overhead unless `get_tx_detail` is queried.
- Once a `get_tx_detail` query rebuilds and installs the index off-lock,
  independent admissions and removals maintain it incrementally in
  `O(log N + chunk)` inside `apply_edits` using the admission's already-validated
  ancestor aggregate, and subsequent detail queries count higher-priority entries
  in O(chunks) while walking live children directly.
