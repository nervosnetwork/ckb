# Turmoil integration experiment

Run the focused tests with `cargo test -p ckb-sync --lib relayer::tests::turmoil::`.
The scenarios exercise the real Relay and Sync handlers over Turmoil TCP, including
transaction announcements, requests and replies, held links, and a three-block
exchange between independent Sync states. Two tests compare selected event traces
from fresh processes with the same seed.

The Relay retry and GetHeaders dedup scenarios enable a test-only node clock backed
by the current Tokio runtime. Advancing Turmoil time drives the unknown-transaction
request queue and GetHeaders dedup deadlines. The hook must be installed before
either state is populated, and all accesses to that simulated node must remain on
the same simulated runtime. Production and ordinary tests use the system clock.

The block in-flight tracker has a separate test-only simulated millisecond clock.
The three-block scenario drops one response and verifies that the request remains
in flight at the exact timeout and is retried after the boundary. This clock also
requires accesses on the same simulated runtime; it does not virtualize wall-clock
reads elsewhere in Sync or the real chain service.

This is a protocol-level experiment, not a full node simulator. A recording protocol
context forwards outgoing messages through a bounded queue to a Turmoil TCP writer;
the test routes inbound messages to protocol handlers.
The adapter uses test framing and reports full or closed queues immediately; it
does not model Tentacle framing, backpressure or handshake. Tests explicitly call
the real protocol `connected` callbacks after creating simulated peer metadata;
the actual Tentacle connection lifecycle is not exercised.
The fixtures still use real chain service threads, storage and other system time. The relay
transaction assertion checks that the requested transaction becomes known to Sync;
it does not assert successful tx-pool verification or persistence. These real-world
components can introduce nondeterminism that the selected trace cannot observe.

Sync handlers normally call `block_in_place`, which panics in Turmoil's current-thread
runtime. The test-only `inline_blocking_for_simulation` switch executes those same
synchronous functions inline. Block selection first obtains an asynchronous snapshot
of pending compact blocks; the normal path locks per comparison. This changes
scheduling and can observe a different state if other real threads mutate the map.
Inline database operations may block the simulated world. The default and non-test
path retain `block_in_place` and the normal pending-block lock behavior.

The seeded trace comparisons cover the listed scenarios and recorded events only.
Further integration needs a controlled clock and network adapter at the actual
protocol boundary, broader block download and failure/recovery coverage, and
an audit of real threads and I/O before claiming whole-node replay.
