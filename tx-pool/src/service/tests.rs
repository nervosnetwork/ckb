use super::*;
use ckb_async_runtime::new_background_runtime;
use std::future::Future;

fn controller_with_receiver() -> (TxPoolController, mpsc::Receiver<Message>) {
    let (sender, receiver) = mpsc::channel(1);
    let (reorg_sender, _reorg_receiver) = mpsc::channel(1);
    let (chunk_tx, _chunk_rx) = watch::channel(ChunkCommand::Resume);

    let controller = TxPoolController {
        sender,
        reorg_sender,
        chunk_tx: Arc::new(chunk_tx),
        handle: new_background_runtime(),
        started: Arc::new(AtomicBool::new(true)),
    };
    (controller, receiver)
}

async fn assert_fast_error<F, T>(future: F)
where
    F: Future<Output = Result<T, AnyError>>,
{
    let result = tokio::time::timeout(Duration::from_millis(100), future)
        .await
        .expect("tx-pool controller call should not wait for channel capacity");
    assert!(result.is_err());
}

#[tokio::test]
async fn async_network_controller_calls_fail_fast_when_channel_is_full() {
    let (controller, _receiver) = controller_with_receiver();

    assert!(
        controller
            .sender
            .try_send(Message::NotifyTxs(Notify::new((Vec::new(), None))))
            .is_ok()
    );

    assert_fast_error(controller.notify_remote_txs_async(Vec::new(), 1.into())).await;
    assert_fast_error(controller.fresh_proposals_filter(Vec::new())).await;
    assert_fast_error(controller.fetch_txs(HashSet::new())).await;
    assert_fast_error(controller.fetch_txs_with_cycles(HashSet::new())).await;
    assert_fast_error(controller.submit_remote_tx(
        ckb_types::core::TransactionBuilder::default().build(),
        0,
        PeerIndex::from(0),
    ))
    .await;
}

#[cfg(feature = "simulation")]
#[test]
fn submit_remote_tx_waits_without_blocking_the_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    ckb_systemtime::with_simulation_clock(
        || Some(1),
        || {
            runtime.block_on(async {
                let (controller, mut receiver) = controller_with_receiver();
                let transaction = ckb_types::core::TransactionBuilder::default().build();
                let expected_hash = transaction.hash();
                let responder = tokio::spawn(async move {
                    let Message::SubmitRemoteTxSimulation(AsyncRequest {
                        responder,
                        arguments,
                    }) = receiver.recv().await.unwrap()
                    else {
                        panic!("expected remote transaction request");
                    };
                    assert_eq!(arguments.0.hash(), expected_hash);
                    assert_eq!(arguments.1, 123);
                    assert_eq!(arguments.2, PeerIndex::from(7));
                    responder.send(()).unwrap();
                });
                controller
                    .submit_remote_tx(transaction, 123, PeerIndex::from(7))
                    .await
                    .unwrap();
                responder.await.unwrap();
            })
        },
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_submission_preserves_native_reply_error_outside_simulation() {
    let (controller, mut receiver) = controller_with_receiver();
    let responder = tokio::spawn(async move {
        // Dropping a queued request must preserve the native controller error.
        drop(receiver.recv().await.unwrap());
    });
    let error = controller
        .submit_remote_tx(
            ckb_types::core::TransactionBuilder::default().build(),
            123,
            PeerIndex::from(7),
        )
        .await
        .unwrap_err();
    responder.await.unwrap();
    assert!(error.to_string().contains("RecvError"), "{error}");
}
