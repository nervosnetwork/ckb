use super::*;
use crate::component::tests::chunk::service;
use ckb_types::core::TransactionBuilder;
use std::future::Future;

fn controller_with_receiver() -> (TxPoolController, mpsc::Receiver<Message>) {
    let (sender, receiver) = mpsc::channel(1);
    let (reorg_sender, _) = mpsc::channel(1);
    let (chunk_tx, _) = watch::channel(ChunkCommand::Resume);
    let controller = TxPoolController {
        sender,
        reorg_sender,
        chunk_tx: Arc::new(chunk_tx),
        handle: Handle::new(tokio::runtime::Handle::current(), None),
        started: Arc::new(AtomicBool::new(true)),
    };
    (controller, receiver)
}

async fn assert_fast_error<T>(future: impl Future<Output = Result<T, AnyError>>, reason: &str) {
    let mut future = std::pin::pin!(future);
    let std::task::Poll::Ready(Err(err)) = futures_util::poll!(&mut future) else {
        panic!("expected immediate error: {reason}");
    };
    assert!(err.to_string().contains(reason), "{err}");
}

#[tokio::test]
async fn async_network_controller_calls_fail_fast_when_channel_is_full() {
    let (controller, receiver) = controller_with_receiver();
    controller.notify_local_txs(Vec::new()).unwrap();
    assert_eq!(receiver.capacity(), 0);
    let full = "no available capacity";
    assert_fast_error(
        controller.notify_remote_txs_async(Vec::new(), 1.into()),
        full,
    )
    .await;
    assert_fast_error(controller.fresh_proposals_filter(Vec::new()), full).await;
    assert_fast_error(controller.fetch_txs(HashSet::new()), full).await;
    assert_fast_error(controller.fetch_txs_with_cycles(HashSet::new()), full).await;

    let tx = TransactionBuilder::default().build();
    let peer = 1.into();
    let check_submission = async |reason: &str| {
        let Err(err) = controller.try_enqueue_remote_tx(tx.clone(), 0, peer) else {
            panic!("unexpected admission");
        };
        assert!(err.to_string().contains(reason), "{err}");
        assert_fast_error(controller.submit_remote_tx(tx.clone(), 0, peer), reason).await;
    };
    check_submission(full).await;
    drop(receiver);
    check_submission("closed").await;
}

#[tokio::test(flavor = "current_thread")]
async fn remote_submission_waits_for_acknowledgement_without_blocking() {
    let (controller, mut receiver) = controller_with_receiver();
    let tx = TransactionBuilder::default().build();
    let peer = 1.into();
    let mut submit = std::pin::pin!(controller.submit_remote_tx(tx.clone(), 42, peer));
    assert!(futures_util::poll!(&mut submit).is_pending());
    let Message::SubmitRemoteTx(request) = receiver.try_recv().unwrap() else {
        panic!("expected remote transaction");
    };
    assert_eq!(request.arguments, (tx, 42, peer));
    request.responder.send(()).unwrap();
    submit.await.unwrap();
}

#[tokio::test]
async fn receipt_outlives_controller_and_reports_lost_acknowledgement() {
    let (controller, mut receiver) = controller_with_receiver();
    let tx = TransactionBuilder::default().build();
    let receipt = controller.try_enqueue_remote_tx(tx, 0, 1.into()).unwrap();
    drop(controller);
    // Spawning also checks that the receipt is Send + 'static.
    let task = tokio::spawn(receipt);
    drop(receiver.try_recv().unwrap());
    assert!(task.await.unwrap().is_err());
}

#[tokio::test]
async fn cancelled_receipt_does_not_cancel_service_processing() {
    let (controller, mut receiver) = controller_with_receiver();
    let tx = crate::component::tests::util::build_tx(vec![(&Byte32::zero(), 1)], 1);
    let receipt = controller
        .try_enqueue_remote_tx(tx.clone(), 0, 1.into())
        .unwrap();
    drop(receipt);
    let service = service();
    process(service.clone(), receiver.try_recv().unwrap()).await;
    assert!(
        service
            .verify_queue
            .read()
            .await
            .contains_key(&tx.proposal_short_id())
    );
}
