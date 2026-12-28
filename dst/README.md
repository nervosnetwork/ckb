# CKB simulation runner

## Goal and scope

The goal of this experiment is deterministic simulation testing of CKB's P2P
behavior: peer connections and protocol lifecycle, Sync and Relay messages,
timeouts, retries, disconnections, reconnections and recovery under network
faults. Chain and transaction services may be used to drive and check those
paths; they do not imply full-node deterministic simulation.

The P2P work should exercise real protocol handlers, check fault injection and
recovery, support seed sweeps with actionable failure information, and document
which clocks, randomness and scheduling remain uncontrolled. A seed alone does
not guarantee replay. Real Tentacle lifecycle tests remain valuable integration
tests, but do not need to have identical internal schedules to validate the
deterministic protocol model. The existing RPC, mining, indexer and storage
scenarios remain useful integration experiments, but comprehensive coverage of
those subsystems is not a completion criterion for the P2P goal.

The P2P suite covers encrypted Tentacle sessions and protocol negotiation,
Identify and Ping deadlines, Discovery address exchange, Sync and Relay,
block and transaction retries, peer failover, and connection recovery. Tests
exercise both individual protocol handlers with a simulated context and real
Tentacle services over Turmoil TCP. The former do not test Tentacle framing or
backpressure. Seed and selected-trace checks cover the recorded outcomes only.

## Rust CLI

From the workspace root, run `cargo run --locked -p ckb-dst -- --help`.
The CLI accepts `replay`, `explore`, `sweep`, `report` and `check-isolation`.
The positional node simulation and soak commands still work.

For repeated runs, build with `cargo build --locked -p ckb-dst` and call
`target/debug/ckb-dst` directly. The simulation handlers live in test crates.
Before a campaign, the CLI runs `cargo test --locked --no-run` once to
resolve the appropriate test executable from Cargo's JSON output. It looks
up `cargo` on PATH from the workspace root so rustup can select the
repository toolchain even when the CLI runs from another directory. Every
step in that campaign reuses the executable with fresh worker processes
and temporary databases. The CLI tests reuse one build per worker type
through `CKB_DST_SYNC_BIN` and `CKB_DST_RUNNER_BIN`. Leave these unset in
normal use so Cargo checks that the worker matches the current sources.
Run `make test-dst-p2p-replay` for the CLI integration tests. They run
serially in a dedicated test process so they can share the worker builds.
The default workspace test run skips these expensive end-to-end cases.

Existing session files, schedules, corpus cases and reports remain readable.
Exploration uses Rust's seeded RNG. The same seed can generate different
mutations from older campaigns. Keep the recording to replay a particular
schedule. Keep the Git revision fixed while comparing session recordings.

## Production isolation

Run `cargo run --locked -p ckb-dst -- check-isolation` to check the default node and the production
build with `with_sentry,with_dns_seeding`. The check walks normal and build
dependencies for the host target. It rejects Turmoil, the DST runner and CKB
simulation features. Development dependencies are intentionally excluded.

Building the entire workspace can unify features with the runner. Even then,
remote transaction submission keeps the native blocking reply outside an active
simulation clock. A single-threaded simulation needs an asynchronous reply so
the pool can run. Only seeded simulations stabilize address sampling. When
the peer store fills, they order expired addresses before removal and break
ties between equal-sized network groups using the first sampling position
in each group. This keeps the next shuffle repeatable for the same insertion
and sampling history. Native nodes retain their original eviction order.
`make test-dst-p2p-fast` checks the dependency graph and runs the controller
tests both with and without the simulation feature.

## Architecture review and proposed direction

The current branch explores both a controlled protocol boundary and real
Tentacle/chain-service integration. Combining the latter with a demand for complete
deterministic replay has required simulation-specific scheduling and behavior:
seeded ordering, a controlled block queue, and adapters around blocking work. These
can make particular tests reproducible while changing which production
interleavings they exercise. A passing simulated trace alone does not establish
that the production execution has the same schedule.

Some limits come from the simulation boundary. Turmoil controls its simulated
network and runtime time; it does not automatically control OS threads, RocksDB,
system randomness, or every background task. Its TCP partition model also does
not reproduce normal TCP retransmission. Other difficulties come from our choice
to combine real Tentacle, chain service and transaction pool in the same virtual
world. In particular, Tentacle's encrypted handshake uses randomness outside the
seed, and real chain workers can make same-seed observations differ.

Chain fixtures run outside Turmoil on a dedicated two-worker Tokio runtime.
Keep its owner alive until the fixture chain and relayer have dropped. Some
services wait for process-wide shutdown, so releasing a handle alone can leave
tasks running across scenarios. Simulated nodes pass their current runtime to
`SharedBuilder` to avoid starting another thread pool. The standalone runner
owns a fresh database directory for each round. Restart stages share only the
follower database. Supervisors own worker scratch directories so they can
remove RocksDB files after normal exit or forced termination. Replay inputs
and failure journals live outside those scratch directories.
Run `cargo test -p ckb-sync --lib simulated_node_cleans_up_fixture_runtime`
to check that pending fixture tasks are cancelled at teardown.

The proposed next direction is to keep the deterministic P2P main path focused on
real Sync/Relay handlers with controlled messages, connections, timers, and an
explicit chain-state boundary. Define which behaviors are real and which are
modeled before adding more adapters. Keep real Tentacle and real chain-service
scenarios as separate integration tests for behaviors that the model cannot cover;
they need not reproduce every internal event byte for byte. Fiber's
[local-reference DST design](https://github.com/nervosnetwork/fiber/blob/88beda96586bbdb5a31c741b37d91eefaa8b8905/tests/fiber-dst/README.md)
is a useful comparison: it runs real business actors with a simulated peer adapter
and mock chain. Its boundary and guarantees should not be assumed to apply to CKB
without verification.

The [controlled block queue](../sync/src/relayer/tests/turmoil/two_nodes.rs)
remains experimental. It serializes verification and waits for stored parents,
so it cannot reproduce production orphan handling or chain worker scheduling.
The driver waits for a chain callback on a blocking worker. Tokio inhibits
automatic time advancement during this wait and the host can service the
transaction pool. The driver checks that virtual time stays fixed for every
block. The regular two-node tests retain asynchronous block processing.

## Current P2P test boundaries

| Layer | What runs | What it establishes |
| --- | --- | --- |
| Controlled protocol | Real Sync and Relay handlers with a simulated protocol context, messages, peers and timers; selected sessions can be recorded and replayed. | Protocol behavior for the recorded inputs and the explicitly controlled event loop. The scripted peer and chain boundary are models. |
| Network integration | Real Tentacle services and protocol handlers over Turmoil TCP, plus the standalone runner with chain and transaction services. | Handshake, protocol lifecycle and end-to-end behavior for selected faults. Real threads, storage and handshake randomness prevent complete deterministic replay. |
| Experimental scheduling | Controlled block submission and the combined chain/transaction-pool waiting experiment. | Restricted interleavings only; these adapters serialize or alter scheduling and are not a substitute for the production asynchronous path. |

This classification describes the current branch, not a completed separation into
independent test packages. `make test-dst-p2p` runs tests from these layers; a
passing run does not guarantee byte-for-byte replay or cover every peer schedule.

## Record and replay P2P cases

From the repository root, choose a new filename and run:

```sh
cargo run --locked -p ckb-dst -- replay /tmp/session.json --record failed-send-retry --seed 7
cargo run --locked -p ckb-dst -- replay /tmp/session.json
cargo run --locked -p ckb-dst -- replay sync/src/relayer/tests/fixtures/corpus
```

The Sync/Relay scenarios are `initial-link-hold`,
`disconnect-before-announcement` and `failed-send-retry`.
The Sync fixture checks exact GetHeaders and GetBlocks messages in three
scenarios.

- `sync-block-download` delivers all three blocks from one peer.
- `sync-block-retry` withholds block 3, polls at the download deadline and
  again 1 ms later.
- `sync-block-failover` connects two peers, disconnects the first after
  block 1 and requests only blocks 2 and 3 from the remaining peer.

Each Sync input has a checkpoint
with the verified tip height, best header height and in-flight requests
(height, peer and virtual request time in milliseconds). The simulation waits
for verification after each delivered block. This fixes the observation
boundary without recording chain-thread scheduling. The peer replies and
timer polls follow an explicit script.
The command refuses to overwrite files. Replay selects only the supplied file
or directory. A failure directory uses its verified reduction if available.
Pass the original JSON file directly to bypass reduction. All cases carry
`version` and `seed`. New files identify their payload with `kind`; older
untagged files remain readable.

| Kind | Input | What replay checks |
| --- | --- | --- |
| session | Fixed fixture, epoch and timed actions | Protocol outputs, deadlines, final state and versioned checkpoints |
| relay | Peer and transaction events | Request ownership, retry timing and recovery |
| sync | Session and message faults | Header progress, block retries and final tip |
| mixed | Two link holds | Six milestones across two Tentacle processes |

Only session cases contain the recorded protocol messages. Runner logs and
worker progress files are diagnostic output and cannot be replayed.

Version 5 adds per-peer header sync phases, suspension or tip deadlines,
best known heights and chain timeouts to both fixtures. The GetHeaders
cache records peer, locator hash and remaining cooldown in virtual
milliseconds. A zero cooldown means an entry can be retried even if the LRU
still contains it. Relay also records the queued transaction retry delay.
Older sessions check the fields available in their format.

### Compare protocol traces across processes

Use a single JSON object per input file. These examples exercise a delayed
backup announcement and a late pool result after disconnect.

```sh
echo '{"scenario":"failover","seed":19,"delay_ms":100,"drop_backup":false}' > failover.json
echo '{"scenario":"unknown-parents","seed":7,"disconnect":true}' > parents.json
cargo run --locked -p ckb-dst -- replay --trace failover.json
cargo run --locked -p ckb-dst -- replay --trace parents.json
```

Each command compares two fresh workers. The failover case loses the first
request to A and disconnects A. Set `sync_first` to run the Sync disconnect
callback before Relay. Set `delay_ms` to 0–250 to delay B's first announcement.
`drop_backup` discards that announcement. With `repeat_backup`, B sends a
second copy on the same connection. Dropping the only copy is a negative
control that should fail recovery.

For `unknown-parents`, `reconnects` adds up to eight transient sessions after
A disconnects. Set `pressure` to fill B's queue to one below its limit before
Relay consumes the result. All new flags default to false and counts to zero.

A worker panic or different observations save both journals in
`p2p-trace-*/failure.json` and the resolved input in the adjacent `case.json`
under `CKB_DST_FAILURE_DIR` (default system temporary directory). A watchdog
timeout retains the journal and stops the run.

```sh
cargo run --locked -p ckb-dst -- replay --reproduce-trace path/to/failure.json
cargo run --locked -p ckb-dst -- replay --minimize-trace reduced.json path/to/failure.json
cargo run --locked -p ckb-dst -- replay --reproduce-trace reduced.json
```

Reproduction requires both ordered observations, including timestamps.
For repeatable panics, the reducer tries smaller fault sets or fewer
reconnects. The panic text and protocol checkpoints must match.
Virtual times and optional fault markers can change. The reducer reruns the
final case twice before saving. It does not search every possible delay.

For `interrupted` failures it also tries removing either partition, reducing
a partition to one second, removing the fork and leaves together, simplifying
delays, ordering and duplicates, and dropping optional failovers and losses.
It tries whole groups and individual rounds. The restart boundary and round
order stay fixed. The comparison retains work identifiers, observed request
owners, deliveries, session IDs, reopened tips and pool counts. A different
owner with identical panic text is rejected. This greedy reduction need not
find the smallest possible case.

After a fix, promote the input into the checked-in trace directory. Promotion
requires two matching successful runs and refuses to overwrite a file.
`make test-dst-p2p-traces` runs these JSON files in filename order.

```sh
corpus=sync/src/relayer/tests/fixtures/traces
cargo run --locked -p ckb-dst -- replay --promote-trace "$corpus/recovery.json" reduced.json
cargo run --locked -p ckb-dst -- replay --trace "$corpus"
```

`make test` keeps all other ignored tests enabled. The P2P workflow runs the
DST CLI suite serially with `make test-dst-p2p-replay` and reserves the runner
load test, ten-node soak and protocol stress tests for dedicated runs.
Use `make test-dst-p2p-matrix` for the full Sync and Relay failover matrix.

Run `make test-dst-p2p-trace-load` to compare eight fresh processes for each
of four concurrent fixed cases. Run `make test-dst-p2p-trace-soak` to explore
16 consecutive seeds starting at 7. Each round runs failover and delayed
pool callbacks concurrently in separate simulations, twice per case.
Override `CKB_DST_TRACE_FIRST` and `CKB_DST_TRACE_ROUNDS` (1–1024) for a
different sweep. The separate same-process soak checks resource growth.

### Continuous Sync and Relay recovery

```sh
echo '{"scenario":"continuous","seed":42,"rounds_per_stage":16,"nodes":10}' > continuous.json
CKB_DST_TRACE_TIMEOUT_SECS=120 cargo run --locked -p ckb-dst -- replay --trace continuous.json
```

The optional `nodes` field accepts 3–10 and defaults to 3 for older inputs.
All nodes run Sync and Relay. Each downstream node downloads the new blocks
over a per-round Sync session and receives transactions from the follower
over a separate Relay connection that can span multiple rounds. With at
least five nodes, the second downstream node switches to the first as its
backup block source on odd rounds (zero-based). The example
allows up to 120 seconds per worker on a busy host.

Each worker runs two stages with 1–16 rounds per stage. Within each stage the
same follower alternates between one and two source connections. A round
downloads two blocks, relays a distinct transaction and checks all transactions
from that stage against the live pool. The seed selects sources, response loss,
block delivery order, delay and duplicate announcements. Between stages the
simulation starts fresh and the follower reopens its chain database. The
second stage verifies the stored tip and continues on the same chain.

`make test-dst-p2p-traces` includes four rounds per stage for seeds 7 and 19
by default. Seed 7 also covers five nodes with persistent links and six
nodes with six rounds per stage. In intermediate rounds, four or five nodes
exercise permanent announcement loss. With six to ten nodes, the harness
explicitly reannounces the missing hash on the same link or a replacement
connection. Use at least four rounds per stage to exercise both paths.
Replay compares the ordered
round inputs, verified tips, transaction hashes, request owners, downstream
deliveries and session IDs, pool counts and reopen checkpoint. The real pool and
chain use background work, so elapsed times and internal scheduling are
excluded. A seed-only case uses the generator in the tested revision.
For continuous failures the reducer can trim each stage while keeping its
original prefix of actions and checking that the failure still matches.

### Save a round schedule and checkpoints

```sh
cargo run --locked -p ckb-dst -- replay --record-trace saved.json continuous.json
cargo run --locked -p ckb-dst -- replay --trace saved.json
```

Recording accepts a single continuous or interrupted input and writes a
new file only after two independent runs agree. Schedule version 1 stores
source choice, failover, block order, delays, duplicate dispatch, downstream
delivery, reconnects, backup switches and fork placement. The worker uses
these explicit actions even if the generator changes. Replay compares both
new runs with each other and with the saved ordered checkpoints. Failure
artifacts also carry the expanded schedule.

The seed still drives Turmoil transport. Recordings depend on compatible
fixture construction, protocol semantics and checkpoint formatting. Keep
the original revision for diagnosing differences across versions.

See the [protocol fixture](../sync/src/relayer/tests/turmoil.md#continuous-downloads-and-restart)
for transport and restart boundaries.

### Interrupted Sync download

```sh
echo '{"scenario":"interrupted","seed":7}' > interrupted.json
cargo run --locked -p ckb-dst -- replay --trace interrupted.json
```

A three-node worker completes four rounds. It exits without normal teardown
when both responses for the next round have arrived but are still in flight
in Sync. A fresh worker reopens the same temporary chain database, retries
that round and completes the second group of four rounds. Replay compares
two independent pairs of workers, each with its own database.

To combine this interruption with fork switches and Relay reconnects, use
the six-node variant.

```sh
echo '{"scenario":"interrupted","seed":19,"fork":true}' > mixed.json
cargo run --locked -p ckb-dst -- replay --trace mixed.json
```

In the third round of each stage the follower accepts a local one-block
branch and then syncs the longer branch from its peers. The same round
withholds one downstream announcement and replays it on a new session.
The checkpoints include the replaced block hashes and the receiving peers.

### Recording environment

New session and failure files include the Git revision and tracked-change
flag, local Rust version, architecture and OS, selected ckb-sync features,
debug assertions, Cargo.lock digest and locked versions of Tokio, Tentacle,
Turmoil and rand. The versions describe the workspace lockfile, including
multiple versions of the same crate. Missing tools or a source archive can
leave fields empty. Untracked files and the contents of local edits are not
saved. Replay warns on environment drift and still runs the case. Legacy
inputs without this metadata remain valid.

### Rerun a standalone runner failure

The integration tests in `dst/tests/runner.rs` save each workload in a
unique `runner-*/` directory under `CKB_DST_FAILURE_DIR` (default system
temp). They write `runner.json` before launch and keep the directory if a
child fails, exceeds the 50-second wall-clock limit, misses its success
marker, or fails a trace or cross-process comparison. Successful cases
remove their own directories. Direct `cargo run` invocations do not use
this test supervisor.

```sh
cargo run --locked -p ckb-dst -- replay --runner /path/to/runner-XXXXXX
cargo run --locked -p ckb-dst -- replay --runner /path/to/runner-XXXXXX/runner.json
```

Version 1 records the seed, starting height, fault and workload. The
supervisor repeats the scenario's checks, including both launches for
scenarios with cross-process checkpoints. A successful rerun exits zero. Another failure
creates a separate directory. Inspect `failure.txt`, numbered stdout and
stderr files and, when the scenario produced one, `protocol.trace`.
To check whether the original failure recurs, use the original revision and
keep the saved directory intact.

```sh
cargo run --locked -p ckb-dst -- replay --reproduce-runner /path/to/runner-XXXXXX
```

This command accepts a directory or its `runner.json`. It exits zero only
when the runner error or recognized supervisor assertion, launch count and
ordered `DST_CHECKPOINT` lines per launch match. It ignores diagnostic output
before the runner error and the Rust backtrace. A successful scenario reports
`not reproduced`. A different failure keeps its own directory. Timeouts,
unexplained exits and unrecognized assertions are inconclusive. All three
outcomes exit nonzero. Matching evidence does not establish identical callback
order or root cause. Use the session commands below for recorded events.

### Reduce a mixed fork or churn worker error

Run `cargo run --locked -p ckb-dst -- replay --minimize-runner OUTPUT FAILURE_DIR` with a new
output directory. This requires the `relay` workload, recorded checkpoints
and a comparable worker error. It first reproduces the original, then searches strict subsets
in order of increasing fault count. For mixed forks, bits 0 through 2 enable the link holds
at heights 14 through 16. Bit 3 enables the seeded session replacement.
For example, `multi-peer-mixed-5` keeps the holds at 14 and 16.

For `multi-peer-churn` and `multi-peer-seeded-churn`, each bit keeps one
replacement in its original position. For `multi-peer-long-churn`, each bit
keeps one batch of eight replacements and holds. Mask 0 still tests the
final outage, backup advancement and recovery. For example,
`multi-peer-long-churn-9` keeps the first and fourth batches.

The reducer keeps the seed, retained peer order, delays and mandatory switches.
It removes only the disabled fault checkpoints and updates the mask and
command name. The worker error and all remaining checkpoints must match
twice. Use `cargo run --locked -p ckb-dst -- replay --reproduce-runner OUTPUT` to check the
saved result. Timeouts without a worker error, parent assertions and other
scenario families are outside this search. The input directory is preserved.

### Reproduce a failed session

The parent process supervises each controlled session for 30 seconds of wall
time. A worker panic, unsuccessful exit or timeout leaves a unique
`session-*/` directory under `CKB_DST_FAILURE_DIR` (default system temp).
CI uploads this directory on failure. The parent prints its path. Successful
workers clean up their temporary files. Negative replay tests also keep
the session directory if the worker exits without the expected panic
diagnostic. Check `status.txt` for the exit status even if `stderr.log`
is empty.

```sh
cargo run --locked -p ckb-dst -- replay /path/to/session-XXXXXX/failure.json --reproduce
```

The file contains the input, failure signature and complete journal entries
through the last attempted action. For a failed recording, `--reproduce`
dispatches the saved events directly to the protocol handlers in a fresh
worker. It checks available outputs and checkpoints, stopping at the last
journal entry even if that entry is mid-step. For a failed replay it consumes
the saved complete session, including the expected outputs. No original file
is needed.

Use `--rerun` in place of `--reproduce` to repeat the original worker job.
For a recording this regenerates the scenario from its seed and checks the
observed events against the journal. This can help when the failure occurred
in the recorder, transport or an unrecorded wait after the last event.
Both commands report a clean run as a failure to reproduce.
The directory also retains worker output and the raw journal, including
any unfinished last line. In `context.log`, `>` marks the last attempted
action. Up to two nearby entries on either side show the recorded context.
Entries after the marker have not run. Checkpoint diagnostics report the
first different field and both values. For example, `inflight[0][2]` is the
first in-flight block's request time. A partial recording cannot be used as a complete
session.

The command exits successfully only for a matching nonempty action sequence
and the same panic site and first message line, or another timeout at that
point. Use the same revision for comparisons because source locations can
move. A matching timeout identifies the same observed stall boundary. It
cannot establish a common cause, especially under host load. Completion,
a different failure and insufficient evidence all exit unsuccessfully with
distinct diagnostics. This check covers the session worker only. Build
errors and failures of the supervising process are outside its scope.

### Minimize a session failure

```sh
cargo run --locked -p ckb-dst -- replay failure.json --minimize short.json
cargo run --locked -p ckb-dst -- replay short.json --reproduce
```

The reducer verifies the original, drops unexecuted trailing events when
possible and tries deleting contiguous groups before individual events. Each
candidate must reproduce the same failure in a fresh worker with the same
terminal event. The diagnostic action index can move. A final independent
check must pass before publishing a smaller file. The command refuses to
overwrite files and leaves no output for an unstable or irreducible input.
The search allows 24 deletion attempts for panics and four for timeouts.
This bounds the work without guaranteeing a globally minimal example.
A reduced failure can be incomplete. Keep the original session for regression
testing after a fix.

### Promote a fixed session to the regression corpus

After fixing a failure, use the original artifact and choose a descriptive
filename under the checked-in corpus.

```sh
cargo run --locked -p ckb-dst -- replay failure.json --promote sync/src/relayer/tests/fixtures/corpus/peer-recovery.json
```

A failed recording is first recorded again with the original scenario and
seed. A failed replay already contains its input. The complete session must
start with the saved journal and pass two fresh replays before publication.
The output is a normal tagged case picked up by `make test-dst-p2p-replay`.
If a fix intentionally changes earlier outputs, review the changed behavior
and record a new fixture separately.

## Running scenarios

Start with `make test-dst-p2p-replay`. It checks recorded Sync/Relay
sessions, the regression corpus and the CLI across fresh processes. For a
session output mismatch, use the zero-based action index to look up the event
in `actions`. The diagnostic includes virtual time and the first differing
payload byte when the bytes differ. Session checkpoints compare selected
protocol state. Storage and background service scheduling remain outside
the recording.

All six session scenarios run with seeds 7 and 19. Each is recorded twice
in separate workers and every recording is replayed in a fresh process.
Recordings must match byte for byte within a seed. A mismatch preserves both
JSON files in a `drift-*` directory under the failure root. Scheduled and
manual CI also include seeds 0 and 42 and use three repetitions. Run the
same stability check locally with

```sh
CKB_DST_REPLAY_EXTRA_SEEDS=0,42 CKB_DST_REPLAY_RUNS=3 make test-dst-p2p-replay
```

The block fixture uses scripted events. Changing its Turmoil seed checks
repeatability across runtime seeds without generating new fault schedules.

Other targets exercise separate parts of the simulation.

- `make test-dst-p2p-fast` checks local protocol behavior.
- `make test-dst-p2p-traces` compares selected events from independent seeded
  runs without feeding a recorded session back into the handlers.
  It includes [three- and four-node Sync failover](../sync/src/relayer/tests/turmoil/failover.rs)
  over Turmoil TCP. Run `cargo test -p ckb-sync --lib four_node_sync_failover`
  for consecutive disconnects, a reply from the old session after reconnect,
  and the missing-headers control.
  On a busy host, `CKB_DST_TRACE_TIMEOUT_SECS=120 make test-dst-p2p-traces`
  allows each comparison worker up to two minutes of wall time. The default
  is 30 seconds. See [timeout diagnosis](../sync/src/relayer/tests/turmoil.md#trace-worker-timeouts).
- `make test-dst-p2p-explore` generates new Sync and Relay schedules.
- `make test-dst-p2p-integration` exercises real services and Tentacle.
- `make test-dst-p2p-soak` repeats the three-node churn scenario 64 times
  in one process. Scheduled and manual CI run it after integration tests.
  It stays separate from pull request checks and `make test-dst-p2p`.
- `make test-dst-p2p-experimental` isolates the controlled block queue.

New Sync simulation tests default to the fast group unless classified in
the Makefile.

Run `make test-dst-p2p` for the simulation clock and header-storage adapter
checks, network protocol and peer-selection tests, Sync/Relay tests, the public
simulation API check, and standalone P2P scenarios. Set `CKB_DST_SEEDS=1,2,3` to select seeds for the
configurable Sync/Relay and standalone scenarios; some protocol tests use fixed
seeds. The extended standalone scenarios remain in a separate test;
`cargo test -p ckb-dst` runs both. The protocol-level tests and their limits are
described in `sync/src/relayer/tests/turmoil.md`, including how to record and
replay controlled Sync/Relay sessions, including a send-failure retry, at the
simulated protocol-context boundary.

Run `cargo run -p ckb-dst -- 7 3` to synchronize a three-block fixture between
two nodes over Turmoil TCP. The arguments are the seed and the fixture height
(1–100). `cargo test -p ckb-dst` checks the executable in a separate process.
Set `CKB_DST_SEEDS=1,2,3` to run all standalone scenarios for each listed seed;
the default is seed 7. A failure prints the command for the failing scenario.
The same seed and arguments do not guarantee identical scheduling or replay.
To inspect Sync and Relay handler entry events, set a trace file path, for
example `CKB_DST_PROTOCOL_TRACE=/tmp/ckb-p2p.trace cargo run -p ckb-dst -- 7 12 none relay`.
The file includes the scenario, simulated timestamps, connection and timer
events, hashes of received messages, chain notifications and ready markers,
wallet requests and dispatch/completion of simulated blocking RPC calls.
Notifications may be coalesced and are observed after publication. The log
omits outgoing messages, other protocols, task scheduling and wire bytes; it is
an observation log, not a complete replay. Existing OS threads can make the log
differ for the same seed, and enabling observation itself can affect scheduling.
Tracing is not supported for the multi-process restart and crash scenarios.
Add `hold` as a third argument to hold the link for two virtual seconds before
releasing it, then require synchronization to complete. The default is `none`.
Use `hold-connected` to hold an established connection for two virtual seconds;
the relay workload is submitted only after the link is released.
Use `hold-block` to hold an in-flight block response past the download timeout;
the runner requires the block request timestamp to advance before releasing the
link and completing synchronization.
Use `hold-rpc` to hold the established RPC connection after the request is
written, require that it remains incomplete for two virtual seconds, then
release the link and verify the responses.
Use `mine` with the relay workload to build and fully verify blocks from the
source's real templates, submit them through Miner RPC, and require the follower to
adopt the proposal and transaction commitment. The harness waits for the follower
to adopt each block before building the next; it is not a concurrent mining test.
The simulated miner sets each block's timestamp to its parent timestamp plus one
millisecond, removing template generation timing from this workload's outcome.
Pool and Miner RPC requests use Turmoil TCP from a separate simulated wallet
and the production stream handler. Their blocking methods are dispatched to real
blocking threads by a simulation adapter, with the simulated wall-clock time
sampled at dispatch and scoped to that call. Other threads and scheduling are
not fully virtualized.
The harness directs the wallet's requests through an in-process command channel.
Use `mine-hold` to pause the P2P link after the follower adopts the proposal
block, require the next mined block to remain undelivered, then release the link
and complete transaction commitment.
Use `mine-reconnect` to disconnect after the proposal block, wait for the real
outbound service to reconnect, then continue transaction commitment.
Use `mine-wallet-hold` to hold the wallet-to-node link after transaction
submission is written, release it after two virtual seconds, and complete the
relay and mining workload.
Use `mine-crash` to kill the simulation process after the follower commits the
transaction, then open the same database in a new process and check the saved
tip and committed transaction. A further simulation reopens that database,
reconstructs a source from the recovered chain and syncs one additional block.
The recovered blocks are exported to construct a fixture with verification
disabled; the restarted source verifies them before serving the follower. This
does not simulate power loss or disk failures.
Use `mine-indexer` to run the follower's real Indexer with a RocksDB secondary
database, then query its tip and the committed transaction output over RPC. Its
storage operations and blocking sync workers run outside virtual scheduling.
Use `fork-indexer` to wait until the follower's Indexer has indexed a divergent
chain and its unique output, then synchronize the longer chain and check the
Indexer catches up and removes that fork-only output. It requires height 12–99
and constructs the source one block higher than the requested fixture height.
The fork-only output comes from a distinct miner reward script; the fork blocks
are validated during fixture construction and again by the follower.
`mine-rich-indexer` and `fork-rich-indexer` exercise the same transaction and
rollback checks with the real SQLite-backed Rich Indexer. SQLite and the
blocking initialization and sync workers remain outside virtual scheduling;
the PostgreSQL backend is not covered.
`mine-subscription` subscribes to source tip headers and new transactions over
TCP, checks both notifications and unsubscribes. The client accepts both the existing
JSON-string payload and a structured payload; the existing double encoding is
tracked in `CODE_AUDIT.md`. Subscription IDs use randomness outside this runner's
seed and are not part of its compared outcome fingerprints.
Both TCP and WebSocket subscription scenarios also generate another block after
unsubscribe and require no subsequent notification during a short virtual window.
`mine-http` runs the production Axum HTTP RPC router on a Turmoil listener and
checks health, invalid method, invalid JSON and the source chain tip from a
separate simulated client. `mine-websocket`
uses the production WebSocket route to subscribe, receive a mined header and
unsubscribe; WebSocket handshake randomness remains outside the scenario seed.
`mine-reject` first submits a transaction whose output exceeds its input, checks
the RPC rejection and absence from the source pool, then completes the valid
transaction workload.
`mine-future` submits a block too far ahead of simulated time through Miner RPC,
requires a timestamp rejection, and then commits the valid workload.
`mine-epoch` uses a shortened dummy consensus epoch and verifies that the source
and follower synchronize and commit a transaction across epoch boundaries. It
requires height at least 22; the runner test uses height 80 and checks at least
two boundaries. This is not a mainnet consensus configuration.
`fork-epoch-indexer` combines that shortened epoch configuration with a fully
verified fork and checks Indexer rollback after synchronizing the longer chain.
Use `fork` to start the follower on a shorter divergent chain and require it to
reorganize to the source chain. This mode requires height at least 4.
Use `multi-peer` to connect the follower to two equivalent source nodes, remove
the primary connection and suppress its redial, then require the backup peer to
remain connected while the workload completes. With `relay`, the transaction is
submitted after failover. Block synchronization may complete before or during
failover; this scenario does not prove that the backup supplied the remaining
blocks after primary disconnection. `multi-peer-hold` also holds the primary link
while the connection is removed, then releases it before requiring failover and
transaction relay to complete.

Run `cargo run -p ckb-dst -- 7 12 multi-peer-line relay` to sync through
a bridge. The source and follower are partitioned throughout. The bridge
starts at genesis and drains its downloads before the follower starts.
Once both have synced, the source submits a transaction. On each hop the
runner checks the first GetHeaders, headers and block exchange for the tip,
then the announcement, request and response for that transaction. Replay
compares these 14 handler-entry events in order, including full message
digests for SendBlock and RelayTransactions. Other blocks, repeated locator
probes and transport timing are outside this comparison.

Run `cargo run -p ckb-dst -- 7 12 multi-peer-churn relay` for three Tentacle
nodes over Turmoil TCP. The follower disconnects the primary and backup in
turn, twice each. Each redial must negotiate Identify, Sync and Relay on a
new session for the same peer while the other session stays connected.
The runner then suppresses primary redials, disconnects the last source
and checks that the follower has no peers and lacks the target block.
While the backup link is held, the backup alone verifies one additional
fixture block. After release, the follower must reconnect, reach that exact
tip and, for `relay`, accept a transaction. The `sync` workload omits the
transaction. Use a starting height below 100.

The runner test checks the first process's full protocol trace and compares
selected checkpoints and final results with a second process using the same seed.
The four alternating disconnects and final outage are scripted. Session
numbers and the ordering of unrelated callbacks may vary between runs.

Run `cargo run -p ckb-dst -- 7 12 multi-peer-long-churn relay` for 32
session replacements in four batches. Each batch shuffles four disconnects
per source and holds each affected link for 100 to 1,500 virtual milliseconds
during disconnect. This scenario uses a 20 ms simulation tick and a ten-minute
virtual time budget. The unaffected peer must remain connected. The runner
compares the hold durations and retired sessions before the final outage.

Run `cargo run -p ckb-dst -- 7 12 multi-peer-seeded-churn relay` to shuffle the
four disconnects using a separate seeded RNG. Each source disconnects twice.
Seed 7 selects primary, backup, backup, primary. The other session must stay
ready while each disconnected peer reconnects on a fresh session. The final
outage and backup recovery stay fixed. Seeds 0, 1, 2, 5, 7 and 11 cover all
six orders with the current lockfile. The supervisor checks both `sync` and
`relay` cases against the seed in two fresh processes. Use the original
revision and lockfile for replay, since `StdRng` can change across versions.

Run `cargo run -p ckb-dst -- 7 12 multi-peer-fork-partition relay` to test
reorganization after a network partition. The follower starts at genesis.
The primary serves a three-block fork. The backup serves a longer chain
(height 4–100) with the same first two blocks and a different third block.
Turmoil partitions the follower from the backup before the first dial.
The test waits for a failed backup dial and the exact primary tip, disconnects
the primary and suppresses redials. The follower must still be on the short
fork and must lack the backup's third block before the link is repaired.

After repair, the follower must reconnect to the backup, reach its exact tip
and replace the active block at height 3. In the `relay` workload the backup
also submits a transaction spending its tip cellbase. Use `sync` at height 4
to check the smallest fork without requiring a spendable reward. The two
branches are built before the simulation. This exercises a failed connection
during partition and subsequent recovery, not concurrent mining or TCP
retransmission on an established connection.

Use `cargo run -p ckb-dst -- 7 12 multi-peer-growing-forks relay` to grow
both branches during the partition. Both sources start at height 2. After
the follower reaches that common tip and a backup dial fails, the simulation
alternates between the primary and backup. Each builds on its live tip with
a different timestamp increment and submits the candidate over the miner
RPC. Both produce blocks at heights 3 through 11, then the backup adds
block 12. The fixture supplies the expected backup hash and the reward
spent by the relay transaction. No source imports fixture blocks above
height 2.

The follower must adopt the primary's new tip before disconnection and
switch to the longer backup branch after repair. The primary stays offline
from the follower. The test controls the order of submissions and does not
model concurrent proof-of-work races. Use `sync` for heights 5 through 100
or `relay` with a spendable tip reward. To compare both processes, run
`cargo test -p ckb-dst --test runner standalone_runner_exercises_p2p_scenarios`.

Run `cargo run -p ckb-dst -- 7 12 multi-peer-fork-convergence relay` to
reconnect the primary after the follower reorganizes. This scenario uses
the same alternating block submissions as `multi-peer-growing-forks`. It
checks that the primary still has its shorter tip before allowing redial.
The follower must establish a new primary session while keeping its backup
session. The primary then synchronizes through the follower. There is no
direct link between the two miners.

All three nodes must agree on the backup tip and the active block at height
3, with no outstanding block downloads. Only then can the backup submit the
relay transaction. The `sync` workload checks convergence without a transaction.
The relay check verifies acceptance by the follower, not propagation to every
transaction pool.

Run `cargo run -p ckb-dst -- 7 17 multi-peer-fork-tx-pool sync` to check
transaction pools across the same two reorganizations. Height 17 is fixed.
The miners share rewards from heights 12 and 13, propose at 14 and commit
at 16. The primary spends both rewards in separate transactions. The backup
spends only the second reward, with a different output, and advances to 17.

Before failover, both the primary and follower pools must exclude all three
test transactions. Before reconnecting the primary, the follower must have the first spend
back in its pool. After convergence both the primary and follower must have
only that spend among the three test transactions. The conflicting spend
and the backup's committed spend must both be absent. Until the checks finish, the receive adapter drops incoming
`RelayTransactions` on all three nodes. This excludes reinsertion through
ordinary transaction relay while leaving block sync and compact blocks active. Use `relay` to also relay a separate spend of
the height 17 reward after the pool checks.

Run `cargo run -p ckb-dst -- 7 19 multi-peer-mixed relay` to grow two live
branches from height 13. The seed sets the submission order at each height
and the delays on the primary link. The supervisor reconstructs the schedule
from the seed and checks the mask, planned submission order and each enabled
link delay, even when both workers report identical checkpoints. Reduced
cases keep the original random draws. The follower replaces its primary
session at height 13 or 16 based on the same seed. The old session must
release its Sync state and downloads. The follower follows the primary to
16, switches to the backup at 17, returns
to the primary at 18, then follows the backup at 19. The test holds the
backup link during the middle switch. After release, the follower has 30
virtual seconds to adopt the backup tip. The primary can only learn this
branch through the follower. The next check allows 35 virtual seconds
for all three tips to match and all downloads to clear, including the
28-second header polling delay after reaching a tip. Each miner submits a transaction
spending a different common reward between switches. Before final relay,
both transactions must reach the follower pool. The observer requires an
announcement followed by a payload on the same session for each hash.
It compares pairs in submission order, allowing independent deliveries
to race. Scheduled and manual CI builds run four seeds per sweep shard.

Run `cargo run -p ckb-dst -- 7 3 multi-peer-lost-headers sync` to drop the
first nonempty SendHeaders at the follower's Sync handler. The primary has
three blocks and must keep its original session. The backup stays at genesis
and reconnects once per simulated minute for up to ten minutes. Checkpoints
record the drop, reconnect count, whether the follower was still at genesis
after 600 one-second waits and the recovered tip. Faster recovery is allowed.
Seed 7 took about 722 simulated seconds in local runs. This is an injected
message loss on a working TCP connection. It does not establish the cause of
a production stall. This scenario uses a 20 ms simulation tick.

`multi-peer-longer-chain` starts the primary at the requested height and the backup
one block ahead. It holds the backup connection until the primary disconnects,
checks that the follower has not reached the backup tip, then releases the link
and requires the follower to synchronize that tip. This covers block sync from
the backup after failover; the backup already has the extra block before the
scenario starts. It uses the `sync` workload and requires height below 100.
`multi-peer-discovery` gives the backup up to three additional blocks, limited
by the height-100 fixture cap, and configures the follower with only the primary
address. The primary's initial peer store contains
the backup address. The test waits for Discovery and an outbound Feeler selection,
disconnects the primary, then releases the held backup link and requires the
follower to synchronize the backup tip. Local-address discovery is enabled for
the virtual IPs. The peer-store fixture models prior knowledge; real sockets and
whole-node deterministic replay are outside this scenario.
With the `relay` workload, the synchronized follower also receives and verifies
a transaction after the failover.
`multi-peer-discovery-retry` initially leaves the backup offline. It waits for
the discovered Feeler dial to fail and clear its pending state, disconnects the
primary, then starts the backup and requires the retry, synchronization of its
additional blocks, and optional transaction relay to complete.
Use `reconnect` to disconnect an established session and require the outbound
service to reconnect before the workload completes. Both reconnect scenarios
require a different session ID with Identify and Sync connected before the
relay workload proceeds.
Use `message-reconnect` to send a real DisconnectMessage protocol message and
require the remote node to disconnect and the outbound service to reconnect.
Use `dial-failure` to fail the first outbound attempt and require a later retry
to connect and complete the workload.
Use `restart` to run two successive simulation processes against the same
follower RocksDB. The second verifies the saved tip and synchronizes one more
block. This is a normal shutdown and reopen, not a crash or disk fault; its
initial height must be below 100.
Use `crash` to kill the first process after the follower reaches the checked
workload checkpoint, then reopen the same database in a second process and
continue syncing. This tests process termination at that checkpoint only; it
does not simulate power loss, disk write failures or tx-pool persistence.
Add `relay` as the fourth argument to submit a transaction through Pool RPC after
synchronization and require it to appear in the follower's transaction pool. For example,
`cargo run -p ckb-dst -- 7 12 hold relay`. This workload needs a height with a
spendable cellbase; the default fourth argument is `sync`.

The nodes run real Tentacle, Identify, Ping, Discovery, Time, Sync, Relay,
transaction pool and chain services, plus a real LightClient server queried by a
scripted client. Completion requires a Time message and a LightClient response
matching the source tip. Fixture construction inserts blocks with verification
disabled; the source node then verifies them through the normal chain path, and
the follower downloads through normal Sync. Divergent follower fixture blocks
are also fully verified. The runner binds
the virtual listener, and the real outbound peer service initiates the initial
connection through the Turmoil transport adapter. Blocking chain workers, storage,
handshake randomness and some scheduling remain outside Turmoil, so a seed does
not yet guarantee full deterministic replay. For the broader integration tests
and their limits, see `sync/src/relayer/tests/turmoil.md`.
Real Tentacle secio handshakes use system randomness for nonces and ephemeral
keys. Same-seed tests compare selected protocol events; a separate test confirms
that the dialer's full outbound wire bytes differ across processes.
In a seeded simulation Discovery uses a simulation-only stable Bloom filter
whose hashing and bucket decay use seeded randomness. It follows the algorithm
in `bloom-filters` 0.1.2, but is a separate implementation because that crate
does not accept an RNG; ordinary nodes continue to use the production filter.
The two implementations must be kept in sync when the dependency changes.
The runner configures direct simulated connections and does not enable the
HolePunching protocol. A separate network test checks protocol negotiation and
registration over Turmoil; NAT traversal uses real sockets and randomness and is
not covered. DNS seeding currently returns immediately in CKB because its
verification key is empty; the runner does not simulate DNS resolution.
The standalone supervisor compares both the final output and an ordered
sequence of checkpoints in two fresh processes. Each scenario has a required
sequence, so two runs that both omit a checkpoint still fail.

| Scenario | Intermediate checks |
| --- | --- |
| `multi-peer` | Both sources are ready, then the backup remains ready after failover. |
| `multi-peer-mixed` | Compare the fault schedule, branch hashes, three changes of branch, both Relay pairs, pool contents and final convergence. |
| `multi-peer-lost-headers` | The first nonempty reply is discarded. Recovery must preserve the primary session and agree across both runs. |
| `multi-peer-fork-partition` | A failed backup dial and the primary fork tip precede repair. The backup must become the only registered peer and supply the replacement block at height 3. |
| `multi-peer-growing-forks` | Each height before the backup pulls ahead must have two distinct branch hashes. Both processes must agree on the ordered rounds, the tips and the post-repair reorganization. |
| `multi-peer-fork-convergence` | After the follower reorganizes, the isolated primary must still have its shorter tip. Both sessions must be ready and all three active chains must converge with no outstanding downloads. |
| `multi-peer-fork-tx-pool` | Check both branches' committed transactions, then check the follower pool before reconnect and both reorganized nodes' pools after convergence. |
| `multi-peer-longer-chain` | Only the primary is ready initially. After it disconnects, the follower still lacks the extra block. The backup becomes the sole registered peer. |
| `multi-peer-discovery` | The follower selects the discovered backup for a Feeler probe. Before link release, each run must lack exactly the extra blocks up to the height-100 cap. The backup must be the only peer at failover. |
| `multi-peer-discovery-retry` | The failed probe must also clear its Feeler state before primary disconnection and backup startup. |
| `multi-peer-long-churn` | Check every seeded hold, peer replacement, retired download count and the final backup recovery. |
| `multi-peer-line relay` | Both Sync and Relay must reach the follower via the bridge with stable sessions on each hop. |
| `multi-peer-churn relay` | The primary and backup alternate twice. Retired sessions must leave Sync and release their downloads. Both sources go offline before the backup advances. Only the backup reconnects. |
| `multi-peer-seeded-churn` | The four replaced sessions follow the seeded role order, with the same cleanup and final recovery checks as fixed churn. |
| `mine-reconnect` | The follower's active tip must match the proposal block before disconnection, while offline and after reconnection. |

The last checkpoint compares the verified tip, best header, outstanding
block count and transaction pool membership. Downloads must be clear.
The second churn process keeps full tracing disabled. Both processes emit
`DST_CHECKPOINT` lines in their numbered stderr files, retained on failure.
The comparison excludes session IDs, timestamps and unrelated callbacks.
Use `cargo run --locked -p ckb-dst -- replay --runner /path/to/runner-XXXXXX` to repeat both
processes and their checks.

The source starts the real block-filter builder before receiving new blocks;
the runner waits for the tip filter and checks a scripted genesis-filter query
against the generated bytes. Initial filter construction uses a real blocking
thread, while the simulated watcher performs subsequent builds inline.
Both nodes also start the real block assembler. Before connecting peers, the
source obtains a block template through Miner RPC and verifies that its parent
matches the tip; the synchronous RPC handler runs on a real blocking thread.
For the relay workload, a source must also produce a template proposing the
relayed transaction before the scenario can finish. Only the `mine` mode then
continues through proposal and commitment blocks.
After synchronization a separate simulated client queries the follower's
`get_tip_header`, `get_peers` and `get_deployments_info` over Turmoil TCP and
checks the synchronized tip, deployment tip and connected peer list. It uses the production
TCP RPC framing and handler. The separate `mine-http` and `mine-websocket`
scenarios exercise the production HTTP and WebSocket routes.

### Same-process P2P soak

`cargo run -p ckb-dst -- --soak-mixed 32 7` runs 32 repeated fork scenarios
with consecutive seeds starting at 7. Each round checks the release of all
three network and Sync handles, thread count and resident memory. The
Make target runs the fixed workload first and the mixed workload in a
separate process with its own baseline.

Run `cargo run -p ckb-dst -- --soak 64 7` on Linux or macOS. The arguments
are the number of rounds (at least six) and the seed (default 7). Each
round runs `multi-peer-churn relay` at height 12 with the same seed, then
drops the simulation and chain services. Reusing the process exposes
accumulated resources that process exit would otherwise reclaim.

After a 200 ms settling interval, the runner allows up to two seconds for
all three nodes to release their strong references to `SyncShared` and
`NetworkState`. It reports the process thread count and current resident
memory in KiB using Linux `/proc/self/status` or macOS `ps`. From round six
onward it compares the median of the latest three samples with the median
of the first three. Growth above two threads or 64 MiB fails the run.
These budgets flag sustained changes for investigation. Allocator caches
and host memory pressure affect RSS, and smaller leaks can escape detection.
These measurements use wall time outside Turmoil and are not replay events.
Unset `CKB_DST_PROTOCOL_TRACE` before running to avoid reusing a trace path.

The Linux CI step has a 20-minute timeout. Each round prints `threads` and
`rss_kib` in the workflow log. On failure, download `soak.log` and
`revision.txt` from the `p2p-dst-*` artifact (retained for 14 days).

Run `make test-dst-p2p-fanout-soak` in a dedicated process on Linux or
macOS for a ten-node check. Seeds 7 through 16 each run two four-round
stages with the follower database reopened between stages. After each seed,
all 20 SyncShared weak probes must observe release within five seconds.
After another 200 ms the open descriptor count may exceed the first sample
by at most two. No database LOCK file may remain open. Linux uses procfs
and macOS uses ps and lsof. Starting at sample six, compare the latest
three-sample thread median against the first three samples. An increase
above two threads fails immediately. For RSS, allow two allocator warm-up
rounds and use the median of samples 3–5 as the baseline. All three rolling
medians over samples 6–10 must exceed that baseline by more than 64 MiB
to fail. This tolerates short allocator spikes
and can miss smaller leaks. Scheduled Linux CI runs this check separately
from the three-node workload.

#### Investigating high RSS on macOS

On macOS, the teardown test runs in a child process with `MallocLargeCache=0`
when the variable is unset. This keeps unused large allocations from dominating
RSS without changing the allocator for other tests. To compare with caching
enabled, run `MallocLargeCache=1 make test-dst-p2p-fanout-soak` on the same
host with the same seeds and test binary.

For a breakdown, pause the test after collecting each sample and before the
next seed starts. Run `vmmap -summary PID` on the test process during the
pause. Compare resident bytes in `Malloc Large (empty)` with allocated bytes
in the malloc zone table. Sampling after the next seed starts includes new
node allocations.

In a local arm64 comparison over seeds 7–14, the final default RSS was
979 MiB, including about 844 MiB of resident empty large allocations in the
adjacent snapshot. With large allocation caching disabled, final RSS was
103 MiB. The default malloc zone reported about 21 MiB allocated in both
snapshots. Three further runs without sampling pauses and with the cache
disabled ended at 149, 106 and 120 MiB. Large allocation caching explains
most of the difference on that host. Small retained
allocations can still grow, so also inspect the per-seed samples, reference
checks, descriptors, threads and database locks.

### Seeded Relay exploration

Run `CKB_DST_SEEDS=0,1,2,3 make test-dst-p2p-explore` to exercise a single
transaction across three logical peers. Each reconnect creates a new session.
The driver invokes the real Sync/Relay connection handlers, injects announcements,
advances virtual time between explicit Relay polls, and drops or delivers queued
replies. It checks session registration, request ownership, retry spacing and
Relay queue state after transitions. Requests to closed sessions receive no
reply. The driver discards outstanding replies at the end of the fault window
and introduces a fresh announcing peer if the hash is still unknown. Recovery
must complete within a bounded number of retries.

These are application events. This model does not drive all background timers,
simulate TCP retransmission or check transaction validity. Seeds default to 7
and 19. Keep the generated input when comparing different dependency versions.

Set `CKB_DST_FAILURE_DIR` to a directory for Relay exploration artifacts.
The default is the system temporary directory. Each run saves its versioned
`original.json` before execution and removes it on success. If the run returns
an error, the driver keeps `failure.txt`, checks reproducibility and tries up
to 48 event deletions or contiguous chunk deletions. It saves `reduced.json`
only after a shorter input reproduces the same diagnostic again, ignoring the
event index. Panics and forced exits leave the original input without reduction.

Replay either file in a fresh process with an absolute path:

```sh
CKB_DST_RELAY_CASE=/tmp/relay-example/original.json cargo test -p ckb-sync --lib seeded_relay_faults -- --nocapture
```

This replays input events with the same recovery rule. It does not compare
every output byte or guarantee a globally minimal reproducer.

### Concurrent replay under load

Run `CKB_DST_SEEDS=0,7,19,42 make test-dst-p2p-load` to start four scenarios
together for each seed. Two-hop relay, long churn, mixed forks and transaction-pool recovery
each run twice in fresh processes. Each pair must agree on its required
checkpoints and final result. Workers use independent scratch databases and
retain the usual 50-second wall-clock deadline per process. This tests replay
under host contention without requiring identical interleaving across nodes.
The load test runs separately from the default serial suite. If both
workers succeed but their checkpoints differ, `failure.txt` identifies the
first mismatch by zero-based index, expected stage and both observed values.
Compare `1.stderr` and `2.stderr` for the surrounding events.

Scheduled and manual sweep jobs run two load seeds per shard. If a case
fails, keep the artifact and repeat the load command with its seed. A single
`--runner` replay does not recreate concurrent load. A timeout alone does
not establish a protocol failure.

### Continuous checks

The P2P simulation workflow runs fast checks, replay and default Sync and Relay seeds on relevant pull
requests. Scheduled and manual runs also explore 128 seeds in four independent jobs derived from the
workflow run number and exercise Tentacle and real services. The controlled
block queue experiment stays local. Scheduled runs use the default branch.
On failure, download the workflow artifact for the revision, toolchain and
available worker journals, runner inputs or Relay cases. Journals contain diagnostic progress,
not a complete replay case. The workflow retains artifacts for 14 days.

### Sync recovery during session churn

`CKB_DST_SEEDS=4,6,8 cargo test -p ckb-sync --lib seeded_sync_faults -- --nocapture`
exercises the non-IBD follower with a healthy peer three blocks ahead.
The handler sees up to three additional logical sessions. The harness drops
their GetHeaders requests and disconnects them while the healthy request waits
for delivery. It checks the remaining session and started-sync counter after
each disconnect. Once delivery resumes, the follower must reach the exact
source tip with no outstanding block downloads within one download timeout
plus six virtual seconds. This allowance covers the compact-block protection
interval, simulated transport delay and polling. Chain validation also has
a separate wall-clock guard. The driver delays headers and block responses
and may drop one SendBlock. Only the healthy peer uses the simulated TCP link.
One in eight generated schedules on average also drops the initial healthy reply as described below.
Half of those schedules also enable `churn_during_retry`. This optional flag
defaults to false for existing recordings and requires `lose_first_headers`.
The `sustained_churn` flag requires `churn_during_retry`.

Every seed keeps its original schedule. Seeds with `seed % 8 == 7` also run
a second schedule that combines sustained churn with a lost header reply,
one randomly selected missing block and the original request losses and
delays. A separate seeded RNG selects the block and whether to set
`reverse_blocks`. When enabled, the follower buffers the surviving initial
SendBlock messages and hands them to Sync in reverse order. The retry still
arrives separately. This models out-of-order replies above TCP.

Run `CKB_DST_SEEDS=7,15 make test-dst-p2p-explore` to include two combined
schedules. Each has a no-churn control with identical losses and delivery
order. Replaying a saved JSON file runs just the recorded plan and its
control when applicable. It never generates additional plans from the seed.

The integration test `seeded_protocol_delays_preserve_discovery_and_relay`
holds the real Tentacle link over Turmoil after protocol negotiation and
again during transaction submission. It checks the follower's tip, pool
contents after release, Ping RTT and a Discovery address initially known
only to the source. Seeds choose the two hold durations. This is a behavioral
check and does not require identical handshake bytes or task schedules.

Run `cargo run --locked -p ckb-dst -- sweep --first 0 --count 128` to scan the same schedules
locally. Each eight-seed batch runs the Sync and Relay drivers serially. A
failed test stops its own loop early, so the batch log marks that range failed
and the sweep proceeds to the next batch. Build or runner errors stop the
sweep. Results go to `target/dst-failures` or `CKB_DST_FAILURE_DIR`.
Use distinct directories for concurrent scans with the same starting seed.

### Regression corpus

Run `cargo test -p ckb-sync --lib replay_regression_corpus -- --nocapture`.
The checked-in schedules under `sync/src/relayer/tests/fixtures/corpus` run
in filename order. They cover a delayed reply from a superseded Relay peer
and Sync recovery with three disconnects and a missing middle block.
Two additional cases compare a lost header response with and without churn
while waiting for the retry.

- `relay-aged-first-request.json` waits 30,001 ms before the first request.
  `ExpectKnown` checks that the reply resolved the transaction and cleared
  the queue entry before the harness introduces its recovery peer.
- `sync-outbound-lost-headers.json` loses the first response on an outbound
  session during transient peer churn. The stable peer must retry within
  723 virtual seconds. This upper bound captures the observed delay and
  allows faster retries. Schedules without `outbound` still use inbound
  sessions.

For a downloaded sweep artifact, set `CKB_DST_CORPUS` to its absolute
directory, a single failure directory or a JSON file. The test also runs the
checked-in cases. Each failure directory contains `original.json` and may
contain `reduced.json`, which takes precedence. Sync saves the concrete
fault parameters before execution. On a repeatable Sync test panic, isolated
workers try removing each fault and reducing session churn. A candidate must
reproduce the first panic location and message on a final rerun before it is
saved. Worker timeouts, crashes without a test panic and intermittent failures
keep the original input. Reduction is bounded and may leave redundant faults.
To keep a confirmed regression, copy its JSON file into the corpus under a
descriptive name and commit it with the fix. Test runs never modify the
checked-in corpus.

Run `cargo test -p ckb-sync --lib lost_headers_retry_by_session_direction -- --nocapture`
to compare the same lost reply with an inbound or outbound stable session,
each with and without ten transient connections. Only the stable session
changes direction. Seed 7 produced retries after 1,919 and 722 virtual seconds
respectively. The test bounds the delays and allows faster recovery. The
outbound case has an extra chain-sync timeout probe outside IBD.

The separate `sync-lost-first-headers.json` case discards the first valid
SendHeaders response before dispatch. A single inbound session remains
connected, with no unsolicited announcements. The driver dispatches the
registered header and eviction timers every virtual second. On the current
implementation the next request arrived about 1,919 seconds after the drop.
The 15-second GetHeaders deduplication window only permits a new request.
It does not schedule one. Near the tip, the header controller waits for the
estimated lag to exceed its inspection threshold.

`sync-churn-during-retry.json` uses the same seed and lost reply. Once per
virtual minute for up to ten minutes, a fresh logical session connects,
receives GetHeaders, returns empty SendHeaders and disconnects. These peers
model the follower's current height. Only the original peer can advance the
chain. Each empty reply must release just its own started-sync slot. The
disconnect must leave the original session active with the same local tip
and best header. Both seed 7 cases retried after 1,919 virtual seconds and
then caught up. The test permits faster recovery and stops injecting churn
once the original peer retries.

`sync-sustained-churn.json` adds a fresh logical Sync session on every
one-second header tick until the stable peer retries. Sessions alternate
between returning empty headers and disconnecting while still syncing.
The replay runs a second time with the same seed and losses but no transient
sessions. Churn must not delay the stable peer's GetHeaders retry relative
to that control.

The case also drops block 2. During the download timeout, a new session
connects and disconnects each second around a fetch notification. The
missing block must keep its original peer and timestamp through the timeout
boundary. Both runs must recover the source tip and clear in-flight downloads.
Only the stable peer uses Turmoil TCP. Transient sessions exercise the Sync
callbacks directly.

This reproduces a previously observed delay in the model. It does not identify
the cause of a particular live stall. The 33-minute watchdog bounds the
experiment and allows earlier retries. The block recovery budget starts again
when the retry is sent. Run the corpus with `--nocapture` to see the delay.

Mixed-protocol integration runs the same serialized seed and hold durations in
two fresh processes. It compares six milestones in order: Sync hold and release,
the observed chain tip, Relay hold and release, and the final transaction hash
and learned address. Completion also requires a Ping RTT. Failure artifacts
contain a mixed `original.json` that the same `CKB_DST_CORPUS` command accepts.
Worker journals include virtual times for diagnosis. They are excluded from
the comparison. This is input replay with selected observations, not a replay
of Tentacle frames, encryption randomness or background thread scheduling.

### Replay a multi-node partition and fork switch

```sh
CKB_DST_TRACE_TIMEOUT_SECS=180 cargo run --locked -p ckb-dst -- replay --trace sync/src/relayer/tests/fixtures/traces/partitioned-forks.json
```

This six-node recording isolates the follower from both upstream sources
for 120 virtual seconds before the worker restart and 600 seconds after it.
To record another pair of durations, use an interrupted input with
`"fork":true` and `"partition_secs":[900,0]`. A zero disables that stage's
partition. Each value is bounded to 0–1800 seconds.

### Compare the same recordings on different hosts

The Ubuntu simulation job and the macOS replay job read the same trace
directory. Each runner compares two independent executions against each
recording's saved checkpoints. The corpus includes a macOS recording
(`partitioned-forks.json`, 120 and 600 seconds) and a Debian recording
(`partition-before-restart.json`, 900 and 0 seconds). Run the same check
from the repository root on another host with the same checkout.

```sh
CKB_DST_TRACE_TIMEOUT_SECS=180 cargo run --locked -p ckb-dst -- replay --trace sync/src/relayer/tests/fixtures/traces
```

Preserve the original recording when investigating a mismatch. Regenerating
it separately on each runner would discard the shared expected results.

### Explore six-node schedules with protocol feedback

```sh
cargo run --locked -p ckb-dst -- explore target/guided-7 --seed 7 --count 8
```

Use a new directory for each campaign (1–100 schedules). The first input
comes from the partitioned fork fixture. The seed controls mutation choices,
while the simulation seed stays fixed in the default interrupted mode.
Use `--mode continuous` for two stages with a clean database reopen,
no competing fork and the supplied seed for both simulation and mutation.
Interrupted runs vary the partition length on each side of the restart.
Each group of five schedules covers 0, 1, 120, 600 and 1800 seconds in
each stage. The first 25 schedules cover all ordered pairs.

To combine scenarios, take a continuous recording with changed upstream
faults and use it as the starting point for interrupted exploration.

```sh
cargo run --locked -p ckb-dst -- explore target/continuous-7 --mode continuous --count 2
cargo run --locked -p ckb-dst -- explore target/mixed-7 --combine target/continuous-7/001/recording.json
```

The driver copies primary selection, failover, block order, duplication
and delay at the same round indices. The interrupted fixture supplies the
downstream events, forks and restart. Each resulting schedule contains all
eight rounds and replays without access to the continuous recording.

Scheduled CI runs both modes on separate shards. Each successful step saves the input,
a recording checked across two runs, and a coverage report with its parent.
Replay a step with `cargo run --locked -p ckb-dst -- replay --trace target/guided-7/001/recording.json`.

The driver counts transitions between verified checkpoints using the request
owner, delivered leaves, session changes and branch replacements. Restart
starts a new sequence. Low-frequency transitions get priority, with a penalty
for repeated selections. The driver changes the corresponding round's
failover, delivery, timing and source selection while preserving required
fork reconnects. These counts measure selected protocol outcomes only.

The campaign stops with a nonzero exit on failure. Matching panics trigger
automatic reduction and reproduction. Keep the entire artifact directory,
including the original failure and the reduced `pending.json`. Divergence,
timeouts and unsuccessful reductions remain diagnostic artifacts.
For divergences and timeouts with a known checkpoint, the driver tries
removing timing, duplicate delivery, reversal, source switching and failover
one class at a time. It requires two matching failures for the original,
each accepted reduction and the final input. A smaller `diagnostic.json`
is for investigation only. A timeout under load alone cannot establish a
protocol fault.

After all schedules pass, the driver records two additional cases.
`late-backup` checks GetHeaders retries and eventual recovery.
`protocol-checks` checks IBD peer reassignment, orphan connection after
the parent arrives and duplicate transaction rejection. The last two
checks use local chain and pool services directly. The campaign
writes `report.json`. Run `cargo run --locked -p ckb-dst -- report target/guided-7` to rebuild
it or pass a parent directory to combine campaigns. A rebuild removes the
previous `report.json` in the selected directory before scanning and publishes
the replacement atomically. If validation fails, fix the inputs and rebuild
before running `--trend`.

Reports count observed
edges and verified outcomes, including inflight cleanup, transaction queue
drain, block request ownership, delivery order and peer replacement.
Counts refer to completed checkpoints. Interrupted partial rounds are
excluded from the block delivery counts.
The report checks each recording against `case.json` and verifies the
journal seed and block order. It shares the replay worker's checks for
rounds, restarts, fork switches, partition durations and completion.
A fork with no partition duration counts as `fork`. Rebuilding a report
from older coverage files corrects the previous `partitioned-fork` label
for these rounds.
New campaigns record the planned step count in `campaign.json` before
launching workers. Missing numbered steps and missing final checks appear
in `incomplete` and prevent trend comparisons. The scan skips symlinked
case directories and `case.json` files. A symlinked `campaign.json` is
rejected so the scan cannot silently drop the plan. Steps outside the planned
range, mismatched recordings and incomplete journals fail the report
command. Keep independent campaigns in sibling directories. A case nested
under a planned step or backup directory would double-count coverage, so
the report rejects it. For older campaigns without a manifest, the
report can detect gaps up to the last observed step, but cannot infer
missing trailing steps. Rebuild older reports before comparing them.
Failure groups share a scenario and diagnostic signature. They can include
different root causes. The original evidence stays in each case directory.

Compare reports from the same mode and campaign size, oldest first.

```sh
cargo run --locked -p ckb-dst -- report --trend target/run1/report.json target/run2/report.json --baseline target/reference/report.json
```

`counts` lists hits in input order. `lost` lists edges seen earlier and absent
from the latest run. The optional baseline defines which additional edges to
check for `never_seen` across the entire series. A missing edge alone does
not establish a regression.

After a fix, recheck pending cases and export only those passing twice:

```sh
cargo run --locked -p ckb-dst -- explore target/guided-7 --promote sync/src/relayer/tests/fixtures/traces
```

The command replays existing matching entries and refuses conflicting files.
Review new fixtures before committing them. Pending evidence stays intact.

### Deferred P2 work — compare protocol behavior across Git revisions

Replay the same saved schedule and fault timings on a base commit and a
candidate commit. Check repeatability within each revision first, then
report the first differing protocol checkpoint and both commit IDs. For
example, after a lost Headers reply, compare when each revision retries
GetHeaders even if both nodes eventually reach the same tip. Reviewers can
use the difference to verify a fix or spot a regression.
