use super::*;
use crate::relayer::tests::helper::MockProtocolContext;
use crate::synchronizer::{GetHeadersProcess, HeadersProcess, Synchronizer};
use crate::tests::util::build_chain;
use ckb_network::SessionType;

fn receive_message(context: &MockProtocolContext) -> packed::SyncMessage {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let messages = context.take_sent_messages();
        if !messages.is_empty() {
            assert_eq!(messages.len(), 1);
            return packed::SyncMessage::from_slice(&messages[0].2).unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a sync message"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn near_tip_retries_lost_getheaders_and_accepts_response() {
    run_isolated(
        "near_tip_retries_lost_getheaders_and_accepts_response",
        SessionType::Inbound,
        false,
        false,
    );
}

#[test]
fn near_tip_outbound_retries_before_chain_sync_timeout() {
    run_isolated(
        "near_tip_outbound_retries_before_chain_sync_timeout",
        SessionType::Outbound,
        false,
        false,
    );
}

#[test]
fn near_tip_retry_empty_response_finishes_sync() {
    run_isolated(
        "near_tip_retry_empty_response_finishes_sync",
        SessionType::Inbound,
        true,
        false,
    );
}

#[test]
fn near_tip_retry_throttled_waits_for_next_probe() {
    run_isolated(
        "near_tip_retry_throttled_waits_for_next_probe",
        SessionType::Inbound,
        false,
        true,
    );
}

fn run_isolated(
    test_name: &str,
    direction: SessionType,
    empty_response: bool,
    initially_throttled: bool,
) {
    const CHILD: &str = "CKB_NEAR_TIP_RECOVERY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("types::near_tip_recovery_tests::{test_name}"))
            .env(CHILD, "1")
            .output()
            .expect("run isolated recovery test");
        assert!(
            output.status.success(),
            "recovery test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let (follower, follower_chain) = build_chain(0);
    let (leader, leader_chain) = build_chain(u64::from(!empty_response));
    let tip = follower.active_chain().tip_header().timestamp();
    let clock = ckb_systemtime::faketime();
    let now = tip + 1_000;
    clock.set_faketime(now);
    let follower = Arc::new(follower);
    let leader = Arc::new(leader);
    let sync = Synchronizer::new(
        follower_chain.chain_controller().clone(),
        Arc::clone(&follower),
    );
    let leader_sync =
        Synchronizer::new(leader_chain.chain_controller().clone(), Arc::clone(&leader));
    let peer = PeerIndex::from(0);
    follower
        .state()
        .peers()
        .sync_connected(peer, direction.is_outbound(), false, false);
    leader
        .state()
        .peers()
        .sync_connected(peer, false, false, false);
    follower
        .state()
        .n_sync_started()
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let mut controller = HeadersSyncController::new(now, tip, now, tip, true);
    controller.last_near_tip_probe = Some(Instant::now() - Duration::from_secs(61));
    follower
        .state()
        .peers()
        .state
        .get_mut(&peer)
        .unwrap()
        .start_sync(controller);
    // Simulate a lost request, with either a recent or an expired throttle entry.
    let pending_at = if initially_throttled {
        Instant::now()
    } else {
        Instant::now() - Duration::from_secs(61)
    };
    let key = (
        peer,
        follower.active_chain().tip_header().hash(),
        GetHeadersRequestKind::Regular,
    );
    follower
        .state()
        .pending_get_headers
        .write()
        .put(key.clone(), pending_at);
    let follower_context = Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
    let leader_context = Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
    let follower_nc: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&follower_context) as _;
    let leader_nc: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&leader_context) as _;
    sync.eviction(&follower_nc);
    if direction.is_outbound() {
        // The near-tip probe must send the request while the separate outbound
        // chain-sync timer is still pending.
        let state = follower.state().peers().state.get(&peer).unwrap();
        assert!(state.peer_flags.is_outbound);
        assert!(state.chain_sync.timeout > now);
        assert!(!state.chain_sync.sent_getheaders);
    }
    if initially_throttled {
        assert_eq!(
            follower.state().pending_get_headers.write().get(&key),
            Some(&pending_at)
        );
        assert_eq!(follower_context.sent_messages_len(), 0);
        let attempted_at = follower
            .state()
            .peers()
            .state
            .get(&peer)
            .unwrap()
            .headers_sync_controller
            .as_ref()
            .unwrap()
            .last_near_tip_probe
            .unwrap();
        // An immediate second sweep must not schedule another probe.
        sync.eviction(&follower_nc);
        assert_eq!(
            follower
                .state()
                .peers()
                .state
                .get(&peer)
                .unwrap()
                .headers_sync_controller
                .as_ref()
                .unwrap()
                .last_near_tip_probe,
            Some(attempted_at)
        );
        assert_eq!(follower_context.sent_messages_len(), 0);
        // Advance both independent clocks to the next eligible attempt.
        follower
            .state()
            .peers()
            .state
            .get_mut(&peer)
            .unwrap()
            .headers_sync_controller
            .as_mut()
            .unwrap()
            .last_near_tip_probe = Some(Instant::now() - Duration::from_secs(61));
        follower
            .state()
            .pending_get_headers
            .write()
            .put(key, Instant::now() - Duration::from_secs(61));
        sync.eviction(&follower_nc);
    }
    let request = receive_message(&follower_context);
    let packed::SyncMessageUnion::GetHeaders(request) = request.to_enum() else {
        panic!("expected GetHeaders")
    };
    assert!(
        GetHeadersProcess::new(request.as_reader(), &leader_sync, peer, &leader_nc)
            .execute()
            .is_ok()
    );
    let response = receive_message(&leader_context);
    let packed::SyncMessageUnion::SendHeaders(headers) = response.to_enum() else {
        panic!("expected SendHeaders")
    };
    assert_eq!(headers.headers().len(), usize::from(!empty_response));
    assert!(
        HeadersProcess::new(headers.as_reader(), &sync, peer, &follower_nc)
            .execute()
            .is_ok()
    );
    assert_eq!(
        follower.state().shared_best_header().hash(),
        leader.active_chain().tip_header().hash()
    );
    assert!(
        !follower
            .state()
            .peers()
            .state
            .get(&peer)
            .unwrap()
            .sync_started()
    );
    assert_eq!(
        follower
            .state()
            .n_sync_started()
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}
