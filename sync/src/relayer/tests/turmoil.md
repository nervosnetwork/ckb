# Turmoil integration experiment

For the architecture review, proposed P2P testing boundary, and outstanding
assessment of simulation-specific adaptations, see [the DST runner README](../../../../dst/README.md#architecture-review-and-proposed-direction).

Run the focused tests with `cargo test -p ckb-sync --lib relayer::tests::turmoil::`.
The scenarios exercise the real Relay and Sync handlers over Turmoil TCP, including
transaction announcements, requests and replies, held links, and a three-block
exchange between independent Sync states. Two tests compare selected event traces
from fresh processes with the same seed, including timer firings and hashes of
inbound and outbound protocol messages. Their genesis timestamp and simulated
epoch are fixed so the block locator is comparable across processes. The
cross-process trace comparisons use a 30-second real-time watchdog per child;
a timeout terminates and reaps the child and reports its captured output.

`recorded_sync_relay_session_replays_in_new_process` also records one controlled
single-peer session, a two-peer disconnect scenario, and a send-failure retry
scenario as JSON and replays each in a fresh process. In the disconnect scenario,
the first peer disconnects before the second announces the transaction. The
scripted peer and a single test socket do not model two real Tentacle connections
or stale queued announcements. At this branch's current base, the queued
transaction selection does not include the disconnected-peer change from
[#5422](https://github.com/nervosnetwork/ckb/pull/5422); this scenario does not
verify that change and an observed old-peer request must not be reported as a new
Turmoil finding. Each case stores
its fixture version, scenario, seed, epoch, connection and disconnection, timed inputs,
timer firings, exact expected output bytes and the Relay known marker. Replay drives the real Sync
and Relay handlers with the simulated protocol context, checks timer order,
output bytes and final transaction state, and rejects an altered timer or output,
a missing connection, or a timer omitted during a recorded event-loop idle interval.
Focused negative tests also reject a modified hash in the Relay known marker, a
modified failed-send payload, duplicate peer connections, non-monotonic event
times, and traces truncated before the Relay known marker. These checks validate
the replay oracle. The Relay wire name `Accepted` means Relay marked the hash
known and removed its request. The asynchronous pool submission can still fail.
The closed/full queue tests check that distinction. Two-node tests separately
record `transaction-verified` after fetching the transaction with cycles from the pool.
Version 3 and 5 Relay recordings include a state checkpoint on each LoopReady marker.
Replay compares connected peer IDs, the active header sync count, best header
height, in-flight block count, transaction queue membership and request owner,
and whether the next send is set to fail. These are observations between
callbacks. They do not cover intermediate states inside a handler.
Version 5 also compares per-peer header state, GetHeaders cooldowns and the
transaction retry delay. The block download fixture checks header state
alongside each block checkpoint in version 5 and accepts version 4 without it.
A missing checkpoint fails replay. Version 1 and 2 inputs remain readable.

Version 2 records when the loop becomes ready to wait: callbacks and writes may
cross a timer deadline while the loop is busy, so their duration is not treated as
an idle interval. Version 1 remains readable but cannot validate timer omissions
this way. Version 2 also requires a readiness marker before each event-loop dispatch and
validates nested duplicate announcements against the preceding input. An input
at the exact timer deadline can precede the callback, matching the biased event loop.
Timers are initialized before the first connection but dispatched only after its
callbacks complete; after the Relay known marker the recorder stops driving timers. For each of the controlled scenarios and seeds 7 and 19,
the test also compares two recordings generated in separate processes byte for byte. It does not replay Tentacle, sockets, arbitrary node scheduling or
all chain-service behavior.
The case records delivery times after the initial link hold; replay injects the
recorded messages at those times rather than reproducing the hold itself.

To keep a test-generated case for inspection and replay it separately:

```sh
CKB_DST_RECORD_CASE=/tmp/ckb-relay-case.json CKB_DST_REPLAY_SEED=7 cargo test -p ckb-sync --lib recorded_sync_relay_session_replays_in_new_process -- --nocapture
CKB_DST_REPLAY_CASE=/tmp/ckb-relay-case.json cargo test -p ckb-sync --lib recorded_sync_relay_session_replays_in_new_process -- --nocapture
```

Set `CKB_DST_REPLAY_SCENARIO=disconnect-before-announcement` or `failed-send-retry` on the recording command; the default is `initial-link-hold`. The retry scenario injects a single send error in the test context and records the failed message before the request to the second peer. It does not simulate Tentacle backpressure.

The case contains the test fixture's complete protocol message bytes. The format
is versioned for this fixture and is not a stable interchange format across CKB
versions.
The pinned test-generated cases in `fixtures/` are replayed by the suite; they contain no live-node data.

`relay_ignores_late_response_from_previous_request_peer` exercises the real
Relay handler with a simulated context and virtual time. Two modeled peers
announce a synthetic transaction; an additional announcement from the first peer
during its pending request does not trigger an early request. After the request
advances to the second peer, the first peer's late response is ignored. When the second peer does not reply,
the queued entry expires, and a later injected announcement schedules a new
request whose response is accepted by the Relay state machine. The test does not
exercise sockets, verify the synthetic transaction in the pool, establish an
incident, or imply that reannouncement is automatic.

`relay_retries_only_the_missing_transaction_from_a_partial_batch` has two
modeled peers announce two synthetic transactions. The first peer returns one;
after the timeout the second receives a request only for the missing hash. The
test checks Relay's known and queued state, not tx-pool verification or sockets.

The Relay retry and GetHeaders dedup scenarios enable a node clock backed
by the current Tokio runtime. Advancing Turmoil time drives the unknown-transaction
request queue and GetHeaders dedup deadlines. The hook must be installed before
either state is populated, and all accesses to that simulated node must remain on
the same simulated runtime. Production and ordinary tests use the system clock.

`sync_headers_moves_to_another_peer_after_disconnect` exercises Sync callbacks
with two modeled IBD-eligible peers. Once one peer starts headers synchronization,
its disconnect releases the started-sync slot and a subsequent notification sends
GetHeaders to the other peer. It checks peer selection and state accounting, not
Tentacle disconnection, header responses, or block download.

The block in-flight tracker has a separate simulated millisecond clock.
The three-block scenario drops one response and verifies that the request remains
in flight at the exact timeout and is retried after the boundary. This clock also
requires accesses on the same simulated runtime; it does not virtualize wall-clock
reads in real chain-service threads.

The `ckb-systemtime` simulation feature additionally installs a scoped, thread-local
Unix clock around each simulation run, following Fiber's simulation-clock approach.
Calls made inside a Turmoil host observe its virtual epoch and elapsed time; calls
outside a host fall back to the normal clock. This lets block selection check the
two-second pending compact-block deadline with simulated time. The hook is not
propagated to other threads and does not cover direct `SystemTime` reads. The
separate in-flight clock and monotonic node clock are still required.

This is a protocol-level experiment, not a full node simulator. A recording protocol
context forwards outgoing messages through a bounded queue to a Turmoil TCP writer;
the test routes inbound messages to protocol handlers.
The combined Sync/Relay scenario uses length-delimited test frames carrying the
protocol ID, so receivers no longer need the expected message size to delimit
messages. Frames are capped at 16 MiB by the test adapter; this is not a claim
about Tentacle's production limits. The adapter reports full or closed queues
immediately; it does not model Tentacle framing, backpressure or handshake. Tests explicitly call
the real protocol `connected` callbacks after creating simulated peer metadata;
the actual Tentacle connection lifecycle is not exercised.

`cargo test -p ckb-network --features turmoil-transport --lib protocols::tests::turmoil::` uses
Tentacle `raw_session` with Turmoil TCP to exercise the real encrypted handshake,
Identify, Discovery address exchange, peer registry, CKB framing, notifications, Identify timeout and disconnect
callbacks. The Identify timeout case reconnects the same peer identity using a
healthy Identify handler after its silent session is removed; it checks that the
new session ID differs and Identify data is registered. The silent and healthy
handlers run in separate service instances with the same test identity.
Discovery address exchange checks that a peer-ID-bearing address arrives with
its advertised flags as an unverified address and is eligible for Feeler
selection. It is also checked after an initial two-second link hold: it must remain incomplete while held and finish after release. This is
a delayed reliable link, not packet loss or a Discovery send-error test. A
three-node scenario separately has a source advertise a target, then verifies
that a seeker receives the address over Discovery, the real outbound service
selects it for a Feeler, and the resulting Identify connection refreshes the
seeker's address record and clears the pending Feeler state. The outbound service
then dials the verified address as a normal connection; the test checks Identify
and Discovery on that connection. It does not independently observe the Feeler
protocol callback. The source's prior knowledge
of the target is seeded by the fixture; transport uses Turmoil TCP, not real
network sockets, and local-address discovery is enabled for virtual IPs. The
scenario runs with seeds 7 and 19, both with an immediately available target
and with an initial dial failure followed by target startup and retry. A
separate two-peer test negotiates the real HolePunching protocol and checks its
registration on both peers; it does not exercise NAT traversal or real socket
hole punching. A Feeler scenario first checks cleanup after a simulated dial
failure, then observes the real Feeler connected/disconnected callbacks and checks
that the successful probe refreshes the address's connection time, resets its
attempt count, and clears dial state. The
listener uses `NetworkService`; the dialer uses a Tentacle service with real
Identify and a test wrapper around the real Feeler handler. The real outbound
peer service selects the unverified address and schedules the successful probe;
the test supplies the simulated transport. It also fails the first scheduled
probe for that address, starts the listener, checks that no retry occurs before
or at the 60-second deadline, and observes a successful retry. Another scenario reconnects the same two network services and checks
that both endpoints receive a new session and exchange messages again.
`tentacle_event_trace_replays_across_processes` compares the events observed by
the test clients for both endpoints (connection, received message, timer and
disconnection) across fresh processes with fixed identities and seeds. Network
trace, discovery-filter, and eviction child processes also use a 30-second
real-time watchdog. The
event trace test runs with and without an initial link hold. This is
a selected test-observer trace, not a complete transport or node event log.
`tentacle_reconnect_trace_replays_across_processes` compares the observed event
order and session IDs for two successive connections and checks that the new
connection uses a different session on each endpoint.
`tentacle_wire_bytes_are_not_seeded` hashes bytes written by the dialer and
checks that two same-seed runs differ, without logging the bytes. Tentacle's
secio handshake uses an unseeded nonce and system-generated ephemeral keys;
the test compares the entire outbound stream, not a particular handshake field.
The selected event traces above therefore do not establish byte-for-byte replay.
`cargo test -p ckb-sync --lib relayer::tests::tentacle_turmoil::`
connects real Identify, Ping, Discovery, Time, Sync, Relay, Filter and LightClient server handlers and transaction pools through the same
Tentacle/Turmoil TCP path; two nodes synchronize blocks and relay a verified
transaction, exchange a valid time message and answer a scripted light-client
`GetLastState` request with the source tip, including with a temporarily held link. A separate held-link case
checks disconnection after the virtual Ping timeout. Another case keeps a link
held until both peers disconnect, asserts the follower has not reached the
source tip, then releases it and checks that the real outbound service reconnects
with new session IDs and completes Sync and transaction Relay. It uses a short Ping timeout but observes peer disconnection rather than its reason, so it
does not independently prove Ping caused the disconnect. A long hold after a block
request checks that the actual request is retried after the virtual download
timeout before releasing the link. These timing scenarios use the inline block
fetch adapter described below. A restart case instead uses the real block-download
thread, checks that it exits when its queue closes, reopens a real RocksDB and
continues synchronization; its thread scheduling and clock are not simulated.
Another scenario starts the follower on a distinct shorter fork and checks that
the real chain service reorganizes to the source tip before transaction relay.
The initial fixture blocks are inserted with verification disabled; downloaded
blocks use the normal Sync processing path.
The filter client requests the genesis filter and checks its hash and bytes
against data produced by the real block-filter builder. The builder's initial
work runs on a real blocking thread, outside deterministic scheduling. The
scenario then adds blocks after registering the watcher and waits for the builder
to store the tip filter. On the simulation host, the watcher runs synchronous
filter building inline; production keeps its normal `block_in_place` behavior.
Both nodes also start the real transaction-pool block assembler; the source's
template is checked against its current chain tip after adding blocks. The
blocking template request runs on a real thread, while synchronous assembler
computations on the simulated host run inline.
The header-map spill path also runs inline when the simulation clock is active.
`cargo test -p ckb-shared --features simulation --lib spills_headers_in_single_thread_simulation`
checks that excess headers reach the real Sled backend and remain readable.
Another case disconnects before the follower reaches the tip, reconnects the same
running services, and waits for the follower to synchronize and receive a
transaction submitted after both replacement sessions open. The harness initiates
the reconnect in that case. A further case configures the leader as a whitelist
peer and lets the production outbound peer service initiate both connections via
the injected virtual transport. The first dial is explicitly failed; the case
checks a retry, a successful connection and a later reconnect. Its listener
remains supplied by the harness.
The simulation entry point runs the protocol and network background services;
the harness supplies the listener. The network test also routes the real outbound
peer service's selected dial through an injected simulation transport, including
failure cleanup and duplicate-dial checks. The reusable `ckb_network::simulation`
adapter provides the dial queue and Turmoil/Tentacle connect and accept operations;
the harness owns the loops and their lifetimes. A dropped or failed dial releases
its pending state. The real protocol checker is separately exercised against
an incomplete peer with virtual time. The Sync/Relay fixture uses fixed test-only
node identity keys, genesis timestamp and Turmoil epoch. Some Discovery randomness, handshake randomness, chain threads and
storage are not controlled by the simulation seed, so this is not whole-node
deterministic replay.
Set `CKB_DST_SEEDS=1,2,3` to select seeds for real-network Sync/Relay scenarios
that normally run seeds 7 and 19. A failing test prints its current seed. This
is a seed sweep, not a guarantee of complete replay.
Peer-store shuffles, bootnode selection, network address selection, peer eviction
sampling and Discovery shuffles use the scoped simulation seed on the simulated
thread. Discovery's simulation-only Bloom filter also uses seeded randomness,
and its timer processes sessions in session-ID order. Identify checks timeouts
in session-ID order in seeded simulations as well; Ping also orders broadcast
targets and timeout checks. Inbound peer eviction
orders equally ranked candidates and tied network groups before seeded selection.
Ordinary nodes retain the
dependency's filter and existing iteration order. Other hash iteration and real OS threads remain
uncontrolled; `StdRng` also does not promise replay across dependency versions.
Turmoil 0.7.2 drops TCP segments during `partition` without retransmission;
after repair, subsequent segments can remain blocked behind the missing sequence.
`turmoil_partition_does_not_retransmit_tcp_data` demonstrates this directly.
Therefore a stalled existing stream after partition is not by itself evidence of
a CKB bug, and `hold`/`release` should be used to model a temporary delay on a
reliable stream. Test reconnection explicitly when modeling a broken connection.
The event-driven scenario dispatches incoming frames, outbound messages and all
Relay-registered timers in one event loop; one variant also drives all Sync
timers and exchanges GetHeaders/SendHeaders before the Relay transaction exchange.
Its transaction-pool async service
uses the simulated runtime; the network controller, chain threads and storage still
use real services. A dedicated reader keeps partial frames across timer ticks, and
the simulated connection calls the real disconnect callbacks on shutdown. Timer
removal leaves already scheduled callbacks in flight, as in Tentacle. Its other
endpoint remains a scripted peer.

A separate two-node scenario drives the actual Sync and Relay handlers, their
registered timers and transaction pools on both simulated runtimes. Set
`CKB_DST_SEEDS=7 CKB_DST_TWO_NODE_TRACE=/tmp/two-node.trace` when running
`cargo test -p ckb-sync --lib two_simulated_nodes_sync_real_blocks` to record
selected handler input, output, timer, connection and tip-observation events.
This diagnostic uses a fixed genesis and virtual epoch. It records message hashes,
not payloads or every callback or chain-thread event; it is not a replay file.
The real chain worker remains uncontrolled, and repeated same-seed traces have
shown tip observation and subsequent timer events at different virtual times.

`seeded_two_nodes_replay_across_processes` is a narrower deterministic baseline:
two real Sync and Relay handlers start with the same fixed three-block chain and
exchange GetHeaders/SendHeaders in both directions over simulated TCP. A startup
barrier waits for both real databases to initialize before protocol timers begin;
the chain does not change during the run. For seeds 7 and 19, fresh processes
compare the selected message, timer, connection and observed-tip trace including
virtual times. A second variant starts with a longer fixed chain, submits a real
transaction to the leader's pool, and checks the hash announcement, transaction
request, reply, and verification in the follower's pool. This exercises real Relay
handlers and transaction pools while the chain remains unchanged. A two-transaction
variant checks that both hashes are announced, requested, returned and verified in
the same batches. Only in simulation, the receiver's deduplicated hashes and the
sender's fetched reply transactions are ordered by hash; production's unspecified
order remains unchanged. Fixed sorting covers one permissible ordering and does
not test every possible production order. A batch-and-reconnect variant checks
that both verified transactions remain in the follower's pool after reconnecting.
A further batch variant drops the initial request and explicitly reannounces
both hashes after reconnecting; it requires both transactions to be verified.
A held-link
variant checks that the leader emits its transaction announcement while the link
is held, the follower receives it only after release, and relay succeeds; it also
compares the recorded traces across processes. `hold` models delay, not packet
loss. Another variant discards one complete `GetRelayTransactions` message at the
adapter and records the subsequent events through the retry window. With one
announcing peer and no reannouncement, the test checks that the leader never
receives the request, the queued request expires, and the transaction remains
unavailable through the end of this scenario. This captures the current scenario,
not a requirement to discard future announcements. It is application-message
loss, not TCP packet loss.
A further variant sends disconnect callbacks to both nodes, then reconnects their
existing protocol state with a new session ID. It checks that the verified
transaction remains in the follower's pool and both sides exchange GetHeaders
after reconnecting. The test adapter closes the old simulated TCP stream and
opens a new one, then models the session callbacks; it does not exercise Tentacle
handshake or its real reconnection lifecycle. A combined fault case drops the
first transaction request, reconnects, and explicitly injects a second announcement
from the leader. It checks eventual transaction verification and compares traces;
the reannouncement is supplied by the test, not a claim that production sends one
automatically.
The same drop-and-reconnect case also runs after an initial link hold, checking
that the delayed announcement is delivered before the dropped request and that
the selected trace repeats across fresh processes. The hold is a reliable delay;
the dropped request is an application-message fault.
These cases do not reproduce a live chain worker's scheduling or Tentacle behavior.

`controlled_block_sync_replays_across_processes` covers dynamic block download
with a test-only chain boundary. Real Sync handlers enqueue received blocks; the
adapter waits until a block's parent is stored, then synchronously submits it to
the real chain service and invokes the original verification callback. It runs
with and without a transaction-pool workload; the Sync-only variant does not
run Relay timers. The loss scenario drops the first SendBlock, checks that later
children wait, and verifies that retrying the parent allows all three blocks to
be processed in order. For seeds 7 and 19, independent
processes compare the selected timed protocol and chain trace. Synchronous
submission blocks the simulated world and serializes verification; the queue does
not implement the production orphan pool's limits, eviction or timing. This is a
restricted model, not replay of production chain-thread interleavings. The regular
two-node tests below retain the real asynchronous path.

Starting from independent chain states, the follower downloads and verifies three blocks. A
second case discards one outbound SendBlock at the adapter and verifies a later
GetBlocks request contains that block's hash before the follower reaches the tip.
This is application-message loss, not TCP packet loss. Chain verification still
runs on real OS threads, so these cases do not establish deterministic replay of
all node behavior. The older scripted three-block scenario triggers its block fetch
notifications explicitly and separately checks exact timeout boundaries.

A further case synchronizes enough blocks for a spendable cellbase, submits a real
transaction to the leader's tx pool, and checks that the follower's tx pool contains
it after the Relay hash, request and transaction messages. Another holds the link
for two virtual seconds and checks that the two nodes resume synchronization and
relay after release. The persistence case uses a separate real RocksDB directory,
then closes the simulation and reopens the database to check the stored tip and
block. It starts a fresh simulated follower from that database and verifies it
continues to synchronize a new block. This tests normal shutdown and restart, not
a simulated disk crash or fault.
For the synchronous tx
verification branch, the tx-pool simulation feature runs the verifier inline only
inside a simulated host; this can block the simulated world and does not reproduce
production thread scheduling. Node initialization also uses real blocking threads
for chain setup.
The fixtures still use real chain service threads, storage and other system time. The relay
transaction assertion checks that the requested transaction becomes known to Sync;
it does not assert successful tx-pool verification or persistence. These real-world
components can introduce nondeterminism that the selected trace cannot observe.

Sync handlers normally call `block_in_place`, which panics in Turmoil's current-thread
runtime. The simulation feature's `inline_blocking_for_simulation` switch executes those same
synchronous functions inline. Block selection first obtains an asynchronous snapshot
of pending compact blocks; the normal path locks per comparison. This changes
scheduling and can observe a different state if other real threads mutate the map.
Inline database operations may block the simulated world. The default and non-simulation
path retain `block_in_place` and the normal pending-block lock behavior.

The seeded trace comparisons cover the listed scenarios and recorded events only.
Further integration needs a controlled clock and network adapter at the actual
protocol boundary, broader block download and failure/recovery coverage, and
an audit of real threads and I/O before claiming whole-node replay.
