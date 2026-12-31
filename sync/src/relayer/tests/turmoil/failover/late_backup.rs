//! A replacement peer joins after the original header source has gone away.
use super::*;
use crate::synchronizer::TIMEOUT_EVICTION_TOKEN;

async fn exchange_headers(client: &mut Node, server: &mut Node, peer: PeerIndex) -> usize {
    client.context.wait_for_sent_messages(1).await;
    let requests = client.context.take_sent_messages();
    assert_eq!(requests.len(), 1);
    let (id, to, data) = &requests[0];
    assert_eq!((*id, *to), (client.context.protocol_id(), peer));
    server.deliver(peer, data.to_vec()).await;
    server.context.wait_for_sent_messages(1).await;
    let replies = server.context.take_sent_messages();
    assert_eq!(replies.len(), 1);
    let (id, to, data) = &replies[0];
    assert_eq!((*id, *to), (server.context.protocol_id(), peer));
    let packed::SyncMessageUnionReader::SendHeaders(headers) =
        packed::SyncMessageReader::from_compatible_slice(data)
            .unwrap()
            .to_enum()
    else {
        panic!("expected SendHeaders")
    };
    client.deliver(peer, data.to_vec()).await;
    headers.headers().len()
}

#[test]
fn late_backup_with_matching_tip() {
    run(7);
}

pub(in crate::relayer::tests::turmoil) fn run(seed: u64) {
    progress(|| format!("seed={seed} late-backup"));
    let consensus = fixture_consensus();
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .tick_duration(Duration::from_millis(10))
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(2200))
        .build();
    sim.client("sync", async move {
        let mut client = Node::new(consensus.clone(), 0).await;
        let mut primary = Node::new(consensus.clone(), SYNC_BLOCKS).await;
        let mut backup = Node::new(consensus, SYNC_BLOCKS).await;
        let shared = Arc::clone(client.sync.shared());
        let nc: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&client.context) as _;
        let [a, b] = [0, 1].map(PeerIndex::from);
        client.connect(a).await;
        primary.connect(a).await;
        client
            .sync
            .notify(Arc::clone(&nc), SEND_GET_HEADERS_TOKEN)
            .await;
        assert_eq!(
            exchange_headers(&mut client, &mut primary, a).await,
            SYNC_BLOCKS as usize
        );
        let tip = shared.state().shared_best_header().hash();
        assert_eq!(backup.sync.shared().active_chain().tip_header().hash(), tip);
        client
            .sync
            .notify(Arc::clone(&nc), NOT_IBD_BLOCK_FETCH_TOKEN)
            .await;
        client.context.wait_for_sent_messages(1).await;
        client.check_inflight(a, &expected_hashes(&shared, &tip), 0);
        assert_eq!(client.context.take_sent_messages().len(), 1);
        client.disconnect(a).await;
        primary.disconnect(a).await;
        assert_eq!(
            shared.state().read_inflight_blocks().total_inflight_count(),
            0
        );
        client.connect(b).await;
        backup.connect(b).await;
        let timers = client.context.take_notifications();
        let period = |token| timers.iter().find(|(_, t)| *t == token).unwrap().0;
        let fetch = period(NOT_IBD_BLOCK_FETCH_TOKEN);
        let poll = period(SEND_GET_HEADERS_TOKEN);
        assert_eq!(poll, period(TIMEOUT_EVICTION_TOKEN));
        let mut empty = 0;
        let start = tokio::time::Instant::now();
        let mut next = Duration::ZERO;
        let mut extended = false;
        let mut tick = start;
        loop {
            let elapsed = start.elapsed();
            if !extended && elapsed >= Duration::from_secs(2000) {
                assert!(empty > 1);
                assert_eq!(shared.active_chain().tip_header().number(), 0);
                assert!(shared.state().peers().get_best_known_header(b).is_none());
                progress(|| format!("stalled tip=0 empty={empty} elapsed={elapsed:?}"));
                let source = backup.sync.shared();
                crate::tests::util::generate_blocks(
                    source.shared(),
                    backup.chain.chain_controller(),
                    SYNC_BLOCKS + 1,
                );
                extended = true;
            }
            if elapsed >= next {
                next += poll;
                client
                    .sync
                    .notify(Arc::clone(&nc), SEND_GET_HEADERS_TOKEN)
                    .await;
                client
                    .sync
                    .notify(Arc::clone(&nc), TIMEOUT_EVICTION_TOKEN)
                    .await;
                // A GetHeaders send can be spawned. Give it part of this tick
                // before driving the next block fetch notification.
                if tokio::time::timeout(fetch / 2, client.context.wait_for_sent_messages(1))
                    .await
                    .is_ok()
                {
                    let count = exchange_headers(&mut client, &mut backup, b).await;
                    if extended {
                        assert_eq!(count, 1);
                    } else {
                        assert_eq!(count, 0);
                        empty += 1;
                    }
                }
            }
            client
                .sync
                .notify(Arc::clone(&nc), NOT_IBD_BLOCK_FETCH_TOKEN)
                .await;
            tick += fetch;
            tokio::time::sleep_until(tick).await;
            if client.context.sent_messages_len() > 0 {
                assert!(extended);
                break;
            }
            assert_eq!(
                shared.state().read_inflight_blocks().total_inflight_count(),
                0
            );
        }
        let messages = client.context.take_sent_messages();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1, b);
        backup.deliver(b, messages[0].2.to_vec()).await;
        backup
            .context
            .wait_for_sent_messages((SYNC_BLOCKS + 1) as usize)
            .await;
        let mut updates = shared
            .shared()
            .notify_controller()
            .watch_new_block("late")
            .await;
        for (_, to, bytes) in backup.context.take_sent_messages() {
            assert_eq!(to, b);
            client.deliver(b, bytes.to_vec()).await;
        }
        let target = backup.sync.shared().active_chain().tip_header().hash();
        wait_for_tip(
            &client.context,
            &mut updates,
            || shared.active_chain().tip_header().hash() == target,
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(
            shared.state().read_inflight_blocks().total_inflight_count(),
            0
        );
        progress(|| format!("recovered tip={target} elapsed={:?}", start.elapsed()));
        client.disconnect(b).await;
        backup.disconnect(b).await;
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}
