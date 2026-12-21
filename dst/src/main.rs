//! Standalone multi-node CKB simulation runner.
mod churn;
mod growing_forks;
mod line;
mod soak;
mod tools;

use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use ckb_app_config::{NetworkConfig, RpcConfig, RpcModule, SupportProtocol};
use ckb_chain::ChainServiceScope;
use ckb_dao::DaoCalculator;
use ckb_network::{
    CKBProtocol, Flags, NetworkService, NetworkState, SupportProtocols, network::TransportType,
    socketaddr_to_multiaddr,
};
use ckb_reward_calculator::RewardCalculator;
use ckb_shared::{Shared, SharedBuilder};
use ckb_store::ChainStore;
use ckb_sync::{Relayer, SyncShared, Synchronizer};
use ckb_test_chain_utils::{
    always_success_cell, always_success_cellbase, always_success_consensus,
};
use ckb_types::{
    core::{
        BlockBuilder, BlockView, Capacity, HeaderView, TransactionBuilder, TransactionView,
        cell::resolve_transaction,
    },
    packed,
    prelude::*,
};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

struct SimulatedHttpListener(turmoil::net::TcpListener);

impl axum::serve::Listener for SimulatedHttpListener {
    type Io = turmoil::net::TcpStream;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok(connection) => return connection,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

async fn http_exchange(request: &str) -> Result<(u16, String)> {
    let mut stream = turmoil::net::TcpStream::connect("leader:8116").await?;
    stream.write_all(request.as_bytes()).await?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    let response = std::str::from_utf8(&bytes)?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .context("invalid HTTP response")?;
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .context("missing HTTP status")?
        .parse()?;
    Ok((status, body.to_owned()))
}

async fn check_http_rpc(
    available: Arc<AtomicBool>,
    mined: Arc<AtomicBool>,
    verified: Arc<AtomicBool>,
    target: Arc<Mutex<packed::Byte32>>,
) -> Result<()> {
    while !available.load(Ordering::Acquire) || !mined.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, body) =
        http_exchange("GET /ping HTTP/1.1\r\nHost: leader\r\nConnection: close\r\n\r\n").await?;
    ensure!(status == 200 && body == "pong", "HTTP health check failed");
    let (status, _) =
        http_exchange("GET / HTTP/1.1\r\nHost: leader\r\nConnection: close\r\n\r\n").await?;
    ensure!(status == 405, "HTTP RPC accepted an unsupported method");
    let malformed = "{";
    let request = format!(
        "POST / HTTP/1.1\r\nHost: leader\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{malformed}",
        malformed.len()
    );
    let (status, body) = http_exchange(&request).await?;
    let error: serde_json::Value = serde_json::from_str(&body)?;
    ensure!(
        status == 200 && error["error"]["code"] == -32700 && error["id"].is_null(),
        "invalid JSON did not return a parse error: {error}"
    );
    let body = r#"{"jsonrpc":"2.0","id":12,"method":"get_tip_header","params":[]}"#;
    let request = format!(
        "POST / HTTP/1.1\r\nHost: leader\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (status, body) = http_exchange(&request).await?;
    ensure!(status == 200, "HTTP RPC failed with status {status}");
    let response: serde_json::Value = serde_json::from_str(&body)?;
    let header: ckb_jsonrpc_types::HeaderView =
        serde_json::from_value(response["result"].clone()).context("invalid HTTP RPC header")?;
    let expected: ckb_types::H256 = target.lock().unwrap().unpack();
    ensure!(
        response["id"] == 12 && header.hash == expected,
        "HTTP RPC returned the wrong tip"
    );
    verified.store(true, Ordering::Release);
    Ok(())
}

async fn follow_ws_tip(
    available: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    verified: Arc<AtomicBool>,
    known_tips: Arc<Mutex<HashSet<packed::Byte32>>>,
    initial_height: u64,
    unsubscribed: Arc<AtomicBool>,
) -> Result<()> {
    while !available.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stream = turmoil::net::TcpStream::connect("leader:8116").await?;
    let (mut socket, _) = tokio_tungstenite::client_async("ws://leader:8116/", stream).await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"jsonrpc":"2.0","id":20,"method":"subscribe","params":["new_tip_header"]}"#.into(),
        ))
        .await?;
    let message = socket
        .next()
        .await
        .context("WebSocket closed before subscription")??;
    let reply: serde_json::Value = serde_json::from_str(message.to_text()?)?;
    ensure!(
        reply["id"] == 20 && reply.get("error").is_none(),
        "WebSocket subscription failed: {reply}"
    );
    let subscription = reply
        .get("result")
        .context("missing WebSocket subscription id")?
        .clone();
    ready.store(true, Ordering::Release);
    let hash = loop {
        let message = socket
            .next()
            .await
            .context("WebSocket closed before notification")??;
        let notification: serde_json::Value = serde_json::from_str(message.to_text()?)?;
        ensure!(
            notification["method"] == "subscribe"
                && notification["params"]["subscription"] == subscription,
            "unexpected WebSocket notification: {notification}"
        );
        let value = &notification["params"]["result"];
        let header: ckb_jsonrpc_types::HeaderView = if let Some(text) = value.as_str() {
            serde_json::from_str(text)?
        } else {
            serde_json::from_value(value.clone())?
        };
        if header.inner.number.value() > initial_height {
            break header.hash.pack();
        }
    };
    while !known_tips.lock().unwrap().contains(&hash) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let request = serde_json::json!({"jsonrpc":"2.0", "id":21, "method":"unsubscribe", "params":[subscription]});
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            request.to_string().into(),
        ))
        .await?;
    loop {
        let message = socket
            .next()
            .await
            .context("WebSocket closed before unsubscribe")??;
        let response: serde_json::Value = serde_json::from_str(message.to_text()?)?;
        if response["id"] == 21 {
            ensure!(
                response["result"] == true,
                "WebSocket unsubscribe failed: {response}"
            );
            break;
        }
    }
    let observed_tips = known_tips.lock().unwrap().len();
    unsubscribed.store(true, Ordering::Release);
    while known_tips.lock().unwrap().len() <= observed_tips {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    ensure!(
        tokio::time::timeout(Duration::from_millis(500), socket.next())
            .await
            .is_err(),
        "WebSocket subscription emitted data after unsubscribe"
    );
    verified.store(true, Ordering::Release);
    Ok(())
}

thread_local! {
    static RPC_WORKER_TIME: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn rpc_worker_time() -> Option<u64> {
    RPC_WORKER_TIME.get()
}

fn with_rpc_worker_time<T>(now: Option<u64>, run: impl FnOnce() -> T) -> T {
    let Some(now) = now else {
        return run();
    };
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RPC_WORKER_TIME.set(self.0);
        }
    }
    let _restore = Restore(RPC_WORKER_TIME.replace(Some(now)));
    ckb_systemtime::with_simulation_clock(rpc_worker_time, run)
}

fn simulation_rpc_handler(
    rpc: &ckb_rpc::IoHandler,
    node: u8,
    trace: Option<ProtocolTrace>,
) -> ckb_rpc::IoHandler {
    let mut handler = ckb_rpc::IoHandler::with_compatibility(jsonrpc_core::Compatibility::V2);
    handler.extend_with(
        rpc.iter()
            .map(|(name, method)| (name.clone(), method.clone())),
    );
    for name in ["send_transaction", "get_block_template", "submit_block"] {
        let Some(jsonrpc_core::RemoteProcedure::Method(method)) = rpc
            .iter()
            .find_map(|(key, method)| (key == name).then_some(method))
        else {
            panic!("missing simulation RPC method {name}");
        };
        let method = Arc::clone(method);
        let trace = trace.clone();
        handler.add_method_with_meta(name, move |params, meta| {
            let method = Arc::clone(&method);
            let trace = trace.clone();
            async move {
                let now = ckb_systemtime::simulation_clock_active()
                    .then(ckb_systemtime::unix_time_as_millis);
                if trace.is_some() {
                    record_trace(&trace, format!("node={node} rpc={name} dispatch"));
                }
                let result = tokio::task::spawn_blocking(move || {
                    with_rpc_worker_time(now, || {
                        futures::executor::block_on(method.call(params, meta))
                    })
                })
                .await
                .map_err(|_| jsonrpc_core::Error::internal_error())?;
                if trace.is_some() {
                    record_trace(
                        &trace,
                        format!("node={node} rpc={name} complete ok={}", result.is_ok()),
                    );
                }
                result
            }
        });
    }
    handler
}

#[cfg(test)]
mod rpc_adapter_tests {
    #[tokio::test]
    async fn pipelined_rpc_matches_out_of_order_replies_by_id() {
        let stream = br#"{"id":6,"result":{"objects":[]}}
{"id":5,"result":{"block_hash":"tip"}}
{"id":1,"result":{"hash":"header"}}
"#;
        let replies = super::read_rpc_responses(&stream[..], &[1, 5, 6])
            .await
            .unwrap();
        assert_eq!(replies[&1]["result"]["hash"], "header");
        assert_eq!(replies[&5]["result"]["block_hash"], "tip");
        assert!(replies[&6]["result"]["objects"].is_array());
    }

    #[tokio::test]
    async fn pipelined_rpc_rejects_invalid_replies() {
        for (stream, expected) in [
            (r#"{"id":5,"result":null}"#, "missing RPC response"),
            (r#"{"id":7,"result":null}"#, "unexpected RPC response"),
            (
                r#"{"id":5,"result":null}
{"id":5,"result":null}"#,
                "duplicate RPC response",
            ),
            (r#"{"id":5,"error":{"code":-1}}"#, "RPC error"),
            (r#"{"result":null}"#, "missing numeric RPC response id"),
        ] {
            let error = super::read_rpc_responses(stream.as_bytes(), &[5, 6])
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn nested_worker_clock_restores_previous_snapshot() {
        assert_eq!(super::rpc_worker_time(), None);
        super::with_rpc_worker_time(Some(123), || {
            assert_eq!(ckb_systemtime::unix_time_as_millis(), 123);
            super::with_rpc_worker_time(Some(456), || {
                assert_eq!(ckb_systemtime::unix_time_as_millis(), 456);
            });
            assert_eq!(ckb_systemtime::unix_time_as_millis(), 123);
            let inner_panic = std::panic::catch_unwind(|| {
                super::with_rpc_worker_time(Some(789), || {
                    assert_eq!(ckb_systemtime::unix_time_as_millis(), 789);
                    panic!("exercise nested clock restoration");
                });
            });
            assert!(inner_panic.is_err());
            assert_eq!(ckb_systemtime::unix_time_as_millis(), 123);
            super::with_rpc_worker_time(None, || {
                assert_eq!(ckb_systemtime::unix_time_as_millis(), 123);
            });
            assert_eq!(ckb_systemtime::unix_time_as_millis(), 123);
        });
        assert_eq!(super::rpc_worker_time(), None);
        assert!(!ckb_systemtime::simulation_clock_active());
    }

    #[test]
    fn worker_clock_restores_after_panic() {
        let result = std::panic::catch_unwind(|| {
            super::with_rpc_worker_time(Some(123), || {
                assert_eq!(ckb_systemtime::unix_time_as_millis(), 123);
                panic!("exercise clock restoration");
            })
        });
        assert!(result.is_err());
        assert_eq!(super::rpc_worker_time(), None);
        assert!(!ckb_systemtime::simulation_clock_active());
    }

    #[test]
    fn blocking_rpc_uses_simulated_time_snapshot() {
        let mut sim = turmoil::Builder::new()
            .epoch(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000))
            .build();
        sim.client("rpc", async {
            let mut rpc = ckb_rpc::IoHandler::default();
            rpc.add_method("send_transaction", |_| async {
                Ok(ckb_systemtime::unix_time_as_millis().into())
            });
            rpc.add_method("submit_block", |_| async { Ok(serde_json::Value::Null) });
            rpc.add_method("get_block_template", |_| async {
                Ok(serde_json::Value::Null)
            });
            let handler = super::simulation_rpc_handler(&rpc, 0, None);
            let expected = ckb_systemtime::unix_time_as_millis();
            let response = handler
                .handle_request(
                    r#"{"jsonrpc":"2.0","id":1,"method":"send_transaction","params":[]}"#,
                    None,
                )
                .await
                .unwrap();
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["result"], expected);
            Ok(())
        });
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| time.as_millis() as u64),
            || sim.run(),
        )
        .unwrap();
    }
    #[tokio::test]
    async fn blocking_method_adapter_preserves_results_and_errors() {
        let mut rpc = ckb_rpc::IoHandler::default();
        rpc.add_method("send_transaction", |_| async {
            Err(jsonrpc_core::Error::invalid_params("rejected"))
        });
        rpc.add_method("submit_block", |_| async { Ok("accepted".into()) });
        rpc.add_method("get_block_template", |_| async { Ok("template".into()) });
        rpc.add_method("get_peers", |_| async { Ok("unwrapped".into()) });
        let wrapped = super::simulation_rpc_handler(&rpc, 0, None);
        for method in [
            "send_transaction",
            "get_block_template",
            "submit_block",
            "get_peers",
        ] {
            let request = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":[]}}"#);
            let expected = rpc.handle_request(&request, None).await;
            let actual = wrapped.handle_request(&request, None).await;
            assert_eq!(actual, expected, "RPC result changed for {method}");
        }
    }
}

type WalletRequest = (
    u8,
    String,
    tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>,
);

#[derive(Default)]
struct WalletHold {
    connected: AtomicBool,
    held: AtomicBool,
    sent: AtomicBool,
    completed: AtomicBool,
}

async fn call_remote_rpc(
    sender: &tokio::sync::mpsc::Sender<WalletRequest>,
    node: u8,
    request: String,
) -> Result<serde_json::Value> {
    let (reply, response) = tokio::sync::oneshot::channel();
    sender
        .send((node, request, reply))
        .await
        .map_err(|_| anyhow::anyhow!("RPC wallet stopped"))?;
    response
        .await
        .context("RPC wallet dropped response")?
        .map_err(anyhow::Error::msg)
}

async fn miner_template(
    sender: &tokio::sync::mpsc::Sender<WalletRequest>,
    node: u8,
) -> Result<ckb_jsonrpc_types::BlockTemplate> {
    let request =
        r#"{"jsonrpc":"2.0","id":15,"method":"get_block_template","params":[]}"#.to_owned();
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        call_remote_rpc(sender, node, request),
    )
    .await??;
    ensure!(
        response["id"] == 15,
        "unexpected block template response: {response}"
    );
    ensure!(
        response.get("error").is_none(),
        "get_block_template failed: {response}"
    );
    serde_json::from_value(response["result"].clone()).context("invalid block template")
}

async fn wallet_request(
    node: u8,
    request: String,
    hold: Option<Arc<WalletHold>>,
) -> Result<serde_json::Value> {
    let address = match node {
        1 => "leader:8115",
        3 => "backup:8115",
        _ => anyhow::bail!("unsupported RPC wallet target {node}"),
    };
    let stream = turmoil::net::TcpStream::connect(address).await?;
    if let Some(hold) = &hold {
        hold.connected.store(true, Ordering::Release);
        while !hold.held.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let (read, mut write) = tokio::io::split(stream);
    write.write_all(request.as_bytes()).await?;
    write.write_all(b"\n").await?;
    if let Some(hold) = &hold {
        hold.sent.store(true, Ordering::Release);
    }
    write.shutdown().await?;
    let mut response = String::new();
    BufReader::new(read).read_line(&mut response).await?;
    let response = serde_json::from_str(&response).context("invalid RPC response")?;
    if let Some(hold) = &hold {
        hold.completed.store(true, Ordering::Release);
    }
    Ok(response)
}

async fn serve_simulated_rpc(
    rpc: Arc<ckb_rpc::IoHandler>,
    ready: Arc<AtomicBool>,
    verified: Arc<AtomicBool>,
) -> Result<()> {
    let listener = turmoil::net::TcpListener::bind("0.0.0.0:8114").await?;
    ready.store(true, Ordering::Release);
    let (stream, _) = listener.accept().await?;
    ckb_rpc::RpcServer::serve_simulation_connection(&rpc, stream).await?;
    while !verified.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

async fn indexer_tip(rpc: &ckb_rpc::IoHandler) -> Result<Option<ckb_types::H256>> {
    let response = rpc
        .handle_request(
            r#"{"jsonrpc":"2.0","id":5,"method":"get_indexer_tip","params":[]}"#,
            None,
        )
        .await
        .context("missing indexer RPC response")?;
    let response: serde_json::Value = serde_json::from_str(&response)?;
    ensure!(
        response.get("error").is_none(),
        "indexer RPC error: {response}"
    );
    ensure!(response["id"] == 5, "unexpected indexer RPC response id");
    let result = response
        .get("result")
        .context("missing indexer RPC result")?;
    if result.is_null() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_value(result["block_hash"].clone())
            .with_context(|| format!("invalid indexer tip while polling: {response}"))?,
    ))
}

fn indexer_cells_request(tx: &TransactionView, id: u64) -> Result<String> {
    let script: ckb_jsonrpc_types::Script = tx
        .outputs()
        .get(0)
        .context("indexed transaction output missing")?
        .lock()
        .into();
    Ok(serde_json::json!({"jsonrpc":"2.0", "id":id, "method":"get_cells", "params":[{"script":script, "script_type":"lock", "script_search_mode":"exact"}, "asc", "0x64"]}).to_string())
}

fn indexer_contains_transaction(
    response: &serde_json::Value,
    tx: &TransactionView,
    id: u64,
) -> Result<bool> {
    ensure!(
        response["id"] == id && response.get("error").is_none(),
        "indexer cell query failed: {response}"
    );
    let cells = response["result"]["objects"]
        .as_array()
        .context("missing indexer cells")?;
    let hash = format!("{:#x}", tx.hash());
    Ok(cells
        .iter()
        .any(|cell| cell["out_point"]["tx_hash"] == hash))
}

struct IndexerChecks {
    enabled: bool,
    indexed_transaction: Option<TransactionView>,
    fork_transaction: Option<TransactionView>,
}

// The TCP server processes pipelined requests concurrently. A cell query
// can finish before the preceding indexer tip query.
async fn read_rpc_responses(
    mut read: impl tokio::io::AsyncBufRead + Unpin,
    ids: &[u64],
) -> Result<BTreeMap<u64, serde_json::Value>> {
    let mut replies = BTreeMap::new();
    let mut line = String::new();
    for _ in ids {
        line.clear();
        ensure!(
            read.read_line(&mut line).await? != 0,
            "missing RPC response for ids {ids:?}, received {:?}",
            replies.keys()
        );
        let response: serde_json::Value = serde_json::from_str(&line)?;
        let id = response["id"]
            .as_u64()
            .context("missing numeric RPC response id")?;
        ensure!(ids.contains(&id), "unexpected RPC response id {id}");
        ensure!(
            response.get("error").is_none(),
            "RPC error for id {id}: {response}"
        );
        ensure!(
            response.get("result").is_some(),
            "missing RPC result for id {id}"
        );
        ensure!(
            replies.insert(id, response).is_none(),
            "duplicate RPC response id {id}"
        );
    }
    Ok(replies)
}

async fn query_simulated_rpc(
    ready: Arc<AtomicBool>,
    verified: Arc<AtomicBool>,
    target: Arc<Mutex<packed::Byte32>>,
    expected_peer: String,
    checks: IndexerChecks,
    hold: Option<(Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicBool>)>,
) -> Result<()> {
    let IndexerChecks {
        enabled: indexer,
        indexed_transaction,
        fork_transaction,
    } = checks;
    while !ready.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stream = turmoil::net::TcpStream::connect("follower:8114").await?;
    if let Some((connected, held, _)) = &hold {
        connected.store(true, Ordering::Release);
        while !held.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let (read, mut write) = tokio::io::split(stream);
    write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"get_tip_header\",\"params\":[]}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"get_peers\",\"params\":[]}\n{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"get_deployments_info\",\"params\":[]}\n")
        .await?;
    let mut ids = vec![1, 2, 3];
    if indexer {
        ids.push(5);
        write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"get_indexer_tip\",\"params\":[]}\n",
            )
            .await?;
    }
    if let Some(tx) = &indexed_transaction {
        ids.push(6);
        write
            .write_all(indexer_cells_request(tx, 6)?.as_bytes())
            .await?;
        write.write_all(b"\n").await?;
    }
    if let Some(tx) = &fork_transaction {
        ids.push(7);
        write
            .write_all(indexer_cells_request(tx, 7)?.as_bytes())
            .await?;
        write.write_all(b"\n").await?;
    }
    if let Some((_, _, sent)) = &hold {
        sent.store(true, Ordering::Release);
    }
    write.shutdown().await?;
    let replies = read_rpc_responses(BufReader::new(read), &ids).await?;
    let header_response = &replies[&1];
    let header: ckb_jsonrpc_types::HeaderView =
        serde_json::from_value(header_response["result"].clone())
            .context("invalid get_tip_header response")?;
    let expected: ckb_types::H256 = target.lock().unwrap().unpack();
    ensure!(
        header.hash == expected,
        "RPC tip differs from synchronized chain tip"
    );
    let peers = &replies[&2];
    ensure!(
        peers["result"]
            .as_array()
            .is_some_and(|peers| peers.iter().any(|peer| peer["node_id"] == expected_peer)),
        "RPC did not report the expected connected peer"
    );
    let deployments = &replies[&3];
    let deployment_tip: ckb_types::H256 =
        serde_json::from_value(deployments["result"]["hash"].clone())
            .context("invalid deployments tip")?;
    ensure!(
        deployment_tip == expected,
        "deployment RPC tip differs from synchronized chain tip"
    );
    if indexer {
        let indexed = &replies[&5];
        let hash: ckb_types::H256 = serde_json::from_value(indexed["result"]["block_hash"].clone())
            .with_context(|| format!("invalid indexer tip over TCP: {indexed}"))?;
        ensure!(hash == expected, "indexer RPC tip differs from chain tip");
    }
    if let Some(tx) = &indexed_transaction {
        let cells = &replies[&6];
        ensure!(
            indexer_contains_transaction(cells, tx, 6)?,
            "indexer did not return the committed transaction output"
        );
    }
    if let Some(tx) = &fork_transaction {
        let cells = &replies[&7];
        ensure!(
            !indexer_contains_transaction(cells, tx, 7)?,
            "indexer retained the reverted fork output"
        );
    }
    verified.store(true, Ordering::Release);
    Ok(())
}

async fn follow_new_tip(
    available: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    verified: Arc<AtomicBool>,
    known_tips: Arc<Mutex<HashSet<packed::Byte32>>>,
    initial_height: u64,
    transaction_hash: packed::Byte32,
    unsubscribed: Arc<AtomicBool>,
) -> Result<()> {
    while !available.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stream = turmoil::net::TcpStream::connect("leader:8115").await?;
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"subscribe\",\"params\":[\"new_tip_header\"]}\n").await?;
    let mut line = String::new();
    read.read_line(&mut line).await?;
    let reply: serde_json::Value = serde_json::from_str(&line)?;
    ensure!(
        reply["id"] == 8 && reply.get("error").is_none(),
        "subscription failed: {reply}"
    );
    let subscription = reply
        .get("result")
        .context("missing subscription id")?
        .clone();
    write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"subscribe\",\"params\":[\"new_transaction\"]}\n").await?;
    line.clear();
    read.read_line(&mut line).await?;
    let reply: serde_json::Value = serde_json::from_str(&line)?;
    ensure!(
        reply["id"] == 10 && reply.get("error").is_none(),
        "transaction subscription failed: {reply}"
    );
    let tx_subscription = reply
        .get("result")
        .context("missing transaction subscription id")?
        .clone();
    ready.store(true, Ordering::Release);
    let mut header_hash = None;
    let mut transaction_seen = false;
    while header_hash.is_none() || !transaction_seen {
        line.clear();
        ensure!(
            read.read_line(&mut line).await? > 0,
            "subscription closed before notification"
        );
        let notification: serde_json::Value = serde_json::from_str(&line)?;
        ensure!(
            notification["method"] == "subscribe",
            "unexpected subscription notification: {notification}"
        );
        let id = &notification["params"]["subscription"];
        // Existing CKB notifications encode the JSON value as a string. Accept a
        // structured value too, so this test permits a wire-format fix.
        let result = &notification["params"]["result"];
        let value: serde_json::Value = if let Some(text) = result.as_str() {
            serde_json::from_str(text)?
        } else {
            result.clone()
        };
        if *id == subscription {
            let header: ckb_jsonrpc_types::HeaderView = serde_json::from_value(value)?;
            if header.inner.number.value() > initial_height {
                header_hash = Some(header.hash.pack());
            }
        } else if *id == tx_subscription {
            let entry: ckb_jsonrpc_types::PoolTransactionEntry = serde_json::from_value(value)?;
            let expected: ckb_types::H256 = transaction_hash.unpack();
            if entry.transaction.hash == expected {
                transaction_seen = true;
            }
        } else {
            anyhow::bail!("unknown subscription id: {notification}");
        }
    }
    let hash: packed::Byte32 = header_hash.expect("observed mined header");
    while !known_tips.lock().unwrap().contains(&hash) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for (id, subscription) in [(9, subscription), (11, tx_subscription)] {
        let request = serde_json::json!({"jsonrpc":"2.0", "id":id, "method":"unsubscribe", "params":[subscription]});
        write.write_all(request.to_string().as_bytes()).await?;
        write.write_all(b"\n").await?;
        loop {
            line.clear();
            ensure!(
                read.read_line(&mut line).await? > 0,
                "subscription closed before unsubscribe"
            );
            let response: serde_json::Value = serde_json::from_str(&line)?;
            if response["id"] == id {
                ensure!(response["result"] == true, "unsubscribe failed: {response}");
                break;
            }
        }
    }
    let observed_tips = known_tips.lock().unwrap().len();
    unsubscribed.store(true, Ordering::Release);
    while known_tips.lock().unwrap().len() <= observed_tips {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    line.clear();
    ensure!(
        tokio::time::timeout(Duration::from_millis(500), read.read_line(&mut line))
            .await
            .is_err(),
        "subscription emitted data after unsubscribe: {line}"
    );
    verified.store(true, Ordering::Release);
    Ok(())
}

fn spend_reward(
    block: &BlockView,
    consensus: &ckb_chain_spec::consensus::Consensus,
    capacity: usize,
) -> Result<TransactionView> {
    let previous = block.transactions()[0]
        .output_pts()
        .into_iter()
        .next()
        .context("relay workload needs a spendable tip cellbase; increase height")?;
    let dep = consensus.genesis_block().transactions()[0].output_pts()[0].clone();
    Ok(TransactionBuilder::default()
        .input(packed::CellInput::new(previous, 0))
        .output(
            packed::CellOutput::new_builder()
                .capacity(Capacity::bytes(capacity)?)
                .build(),
        )
        .output_data(ckb_types::bytes::Bytes::new())
        .cell_dep(packed::CellDep::new_builder().out_point(dep).build())
        .build())
}

fn make_block(shared: &Shared, parent: &HeaderView, step: u64) -> Result<BlockView> {
    make_candidate(shared, parent, step, &[], &[])
}

fn make_candidate(
    shared: &Shared,
    parent: &HeaderView,
    step: u64,
    proposals: &[TransactionView],
    commits: &[TransactionView],
) -> Result<BlockView> {
    let snapshot = shared.snapshot();
    let next = parent.number() + 1;
    let epoch = snapshot
        .consensus()
        .next_epoch_ext(parent, &snapshot.borrow_as_data_loader())
        .context("next epoch")?
        .epoch();
    let (reward_lock, reward) = RewardCalculator::new(snapshot.consensus(), snapshot.as_ref())
        .block_reward_to_finalize(parent)?;
    let mut cellbase = always_success_cellbase(next, reward.total, snapshot.consensus());
    if let Some(output) = cellbase.outputs().get(0) {
        let output = output.as_builder().lock(reward_lock).build();
        cellbase = cellbase
            .as_advanced_builder()
            .set_outputs(vec![output])
            .build();
    }
    let transactions: Vec<_> = std::iter::once(cellbase)
        .chain(commits.iter().cloned())
        .collect();
    let mut seen = HashSet::new();
    let resolved = transactions
        .iter()
        .map(|tx| resolve_transaction(tx.clone(), &mut seen, snapshot.as_ref(), snapshot.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    let dao = DaoCalculator::new(shared.consensus(), &snapshot.borrow_as_data_loader())
        .dao_field(resolved.iter(), parent)?;
    let root = snapshot.chain_root_mmr(parent.number()).get_root()?;
    Ok(BlockBuilder::default()
        .parent_hash(parent.hash())
        .number(next)
        .timestamp(parent.timestamp() + step)
        .epoch(epoch.number_with_fraction(next))
        .compact_target(epoch.compact_target())
        .dao(dao)
        .set_proposals(
            proposals
                .iter()
                .map(TransactionView::proposal_short_id)
                .collect(),
        )
        .set_transactions(transactions)
        .extension(Some(root.calc_mmr_hash().as_bytes().into()))
        .build())
}

fn fixture_builder(
    path: std::path::PathBuf,
    handle: ckb_async_runtime::Handle,
    consensus: &ckb_chain_spec::consensus::Consensus,
) -> Result<SharedBuilder> {
    let db = ckb_app_config::DBConfig {
        path,
        ..Default::default()
    };
    SharedBuilder::new("ckb", &db.path, &db, None, handle, consensus.clone())
        .map_err(|e| anyhow::anyhow!("fixture database initialization: {e:?}"))
}

fn fixture(
    root: &std::path::Path,
    height: u64,
    fork: bool,
    late_fork: bool,
    short_epoch: bool,
    pool_reorg: bool,
) -> Result<(
    ckb_chain_spec::consensus::Consensus,
    Vec<BlockView>,
    Vec<BlockView>,
)> {
    let mut consensus = always_success_consensus();
    if short_epoch {
        let epoch = &consensus.genesis_epoch_ext;
        consensus.genesis_epoch_ext = ckb_chain_spec::consensus::build_genesis_epoch_ext(
            epoch.primary_reward(),
            epoch.compact_target(),
            20,
            240,
            (1, 40),
        );
        consensus.epoch_duration_target = 240;
        consensus.permanent_difficulty_in_dummy = true;
    }
    let (handle, _, _runtime) = ckb_async_runtime::new_global_runtime(Some(2));
    let (shared, mut pack) = fixture_builder(root.join("fixture"), handle, &consensus)?
        .build()
        .map_err(|e| anyhow::anyhow!("shared initialization: {e:?}"))?;
    let chain = ChainServiceScope::new(pack.take_chain_services_builder());
    let mut blocks = Vec::new();
    let mut spends = None;
    for _ in 0..height {
        if pool_reorg && blocks.len() == growing_forks::COMMON {
            spends = Some(growing_forks::Spends::new(&blocks, &consensus)?);
        }
        let block = growing_forks::candidate(
            &shared,
            shared.snapshot().tip_header(),
            1,
            spends.as_ref().map_or(&[][..], |s| &s.backup),
        )?;
        chain
            .chain_controller()
            .blocking_process_block_with_switch(
                Arc::new(block.clone()),
                ckb_verification_traits::Switch::DISABLE_ALL,
            )?;
        blocks.push(block);
    }
    let follower_blocks = if fork && late_fork {
        let (fork_shared, mut fork_pack) =
            fixture_builder(root.join("fork"), shared.async_handle().clone(), &consensus)?
                .build()
                .map_err(|error| anyhow::anyhow!("fork fixture initialization: {error:?}"))?;
        let fork_chain = ChainServiceScope::new(fork_pack.take_chain_services_builder());
        let reward_target = consensus
            .finalize_target(height - 1)
            .context("fork reward target")?;
        ensure!(reward_target > 0, "fork reward target must follow genesis");
        let mut follower = Vec::new();
        for number in 1..height {
            let mut block = make_block(&fork_shared, fork_shared.snapshot().tip_header(), 3)?;
            if number == reward_target {
                let cellbase = block
                    .transactions()
                    .first()
                    .cloned()
                    .context("missing fork cellbase")?;
                let (_, _, lock) = always_success_cell();
                let lock = lock
                    .clone()
                    .as_builder()
                    .args(ckb_types::bytes::Bytes::from_static(b"dst-fork-only").pack())
                    .build();
                let tx = cellbase
                    .as_advanced_builder()
                    .set_witnesses(vec![lock.into_witness()])
                    .build();
                block = block
                    .as_advanced_builder()
                    .set_transactions(vec![tx])
                    .build();
            }
            let inserted = fork_chain
                .chain_controller()
                .blocking_process_block(Arc::new(block.clone()))?;
            ensure!(inserted, "fork fixture block was already known");
            follower.push(block);
        }
        drop(fork_pack);
        drop(fork_chain);
        follower
    } else if fork {
        let mut follower = blocks[..2].to_vec();
        follower.push(make_block(&shared, &blocks[1].header(), 3)?);
        follower
    } else {
        Vec::new()
    };
    drop(pack);
    drop(chain);
    Ok((consensus, blocks, follower_blocks))
}

fn recovery_fixture(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<(
    ckb_chain_spec::consensus::Consensus,
    Vec<BlockView>,
    Vec<BlockView>,
)> {
    let saved: Vec<ckb_jsonrpc_types::Block> = serde_json::from_slice(&std::fs::read(path)?)?;
    ensure!(!saved.is_empty(), "empty recovered chain");
    let consensus = always_success_consensus();
    let (handle, _, _runtime) = ckb_async_runtime::new_global_runtime(Some(2));
    let (shared, mut pack) = fixture_builder(root.join("fixture"), handle, &consensus)?
        .build()
        .map_err(|error| anyhow::anyhow!("recovery fixture initialization: {error:?}"))?;
    let chain = ChainServiceScope::new(pack.take_chain_services_builder());
    let mut blocks = Vec::with_capacity(saved.len() + 1);
    for item in saved {
        let packed: packed::Block = item.into();
        let block = packed.into_view();
        chain
            .chain_controller()
            .blocking_process_block_with_switch(
                Arc::new(block.clone()),
                ckb_verification_traits::Switch::DISABLE_ALL,
            )?;
        blocks.push(block);
    }
    blocks.push(make_block(&shared, shared.snapshot().tip_header(), 1)?);
    drop(pack);
    drop(chain);
    Ok((consensus, blocks, Vec::new()))
}

type NetworkHandle = Arc<Mutex<Option<(Arc<NetworkState>, ckb_network::ServiceAsyncControl)>>>;
type SyncHandle = Arc<Mutex<Option<Weak<SyncShared>>>>;
type ProtocolTrace = Arc<Mutex<Vec<String>>>;

fn record_trace(trace: &Option<ProtocolTrace>, event: String) {
    if let Some(trace) = trace {
        let time = turmoil::since_epoch().map(|time| time.as_millis());
        trace.lock().unwrap().push(format!("{time:?} {event}"));
    }
}

fn checkpoints_enabled() -> bool {
    std::env::var_os("CKB_DST_RUNNER_CHECKPOINTS").is_some()
}

// Both workers expose these observations, including the worker with full
// protocol tracing disabled. Never compare physical session IDs or timestamps.
fn checkpoint(stage: &str, state: std::fmt::Arguments<'_>) {
    if checkpoints_enabled() {
        eprintln!("DST_CHECKPOINT {stage} {state}");
    }
}

fn sync_relay_ready(peer: &ckb_network::Peer) -> bool {
    peer.identify_info.is_some()
        && peer
            .protocols
            .contains_key(&SupportProtocols::Sync.protocol_id())
        && peer
            .protocols
            .contains_key(&SupportProtocols::RelayV3.protocol_id())
}

fn ready_session(state: &NetworkState, id: &ckb_network::PeerId) -> Option<ckb_network::PeerIndex> {
    state.with_peer_registry(|registry| {
        let key = registry.get_key_by_peer_id(id)?;
        sync_relay_ready(registry.peers().get(&key)?).then_some(key)
    })
}

async fn wait_for_reconnect(
    state: &NetworkState,
    source: &ckb_network::PeerId,
    old: ckb_network::PeerIndex,
    stable: Option<(&ckb_network::PeerId, ckb_network::PeerIndex)>,
    trace: &Option<ProtocolTrace>,
) -> turmoil::Result<ckb_network::PeerIndex> {
    let new = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some((other, session)) = stable {
                assert_eq!(
                    ready_session(state, other),
                    Some(session),
                    "other source changed during churn"
                );
            }
            if let Some(new) = ready_session(state, source).filter(|id| *id != old) {
                record_trace(trace, format!("churn reconnected {old:?} -> {new:?}"));
                break new;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("source {source:?} failed to replace {old:?}"))?;
    Ok(new)
}

const LOST_HEADERS: &str = "multi-peer-lost-headers";

#[derive(Clone)]
enum ReceiveFault {
    Line(Arc<Mutex<line::Route>>),
    DropFirstHeaders(Arc<Mutex<Option<Duration>>>),
    // Isolate local re-insertion from Relay until all pool checks finish.
    PauseTransactions(Arc<AtomicBool>),
    ObserveRelay(Arc<Mutex<growing_forks::RelayEvidence>>),
}

impl ReceiveFault {
    fn discard(&self, peer: ckb_network::PeerIndex, data: &[u8]) -> bool {
        match self {
            Self::Line(_) => false,
            Self::DropFirstHeaders(first) => {
                if let Ok(msg) = packed::SyncMessageReader::from_compatible_slice(data)
                    && let packed::SyncMessageUnionReader::SendHeaders(reply) = msg.to_enum()
                    && !reply.headers().is_empty()
                    && let mut first = first.lock().unwrap()
                    && first.is_none()
                {
                    *first = turmoil::since_epoch();
                    return true;
                }
                false
            }
            Self::ObserveRelay(evidence) => {
                evidence.lock().unwrap().observe(peer, data);
                false
            }
            Self::PauseTransactions(done) => {
                !done.load(Ordering::Acquire)
                    && packed::RelayMessageReader::from_compatible_slice(data).is_ok_and(|msg| {
                        matches!(
                            msg.to_enum(),
                            packed::RelayMessageUnionReader::RelayTransactions(_)
                        )
                    })
            }
        }
    }
}

struct TracedProtocol {
    fault: Option<ReceiveFault>,
    node: u8,
    protocol: &'static str,
    inner: Box<dyn ckb_network::CKBProtocolHandler>,
    trace: Option<ProtocolTrace>,
}

impl TracedProtocol {
    fn record(&self, event: String) {
        let time = turmoil::since_epoch().map(|time| time.as_millis());
        let Some(trace) = &self.trace else { return };
        trace.lock().unwrap().push(format!(
            "{time:?} node={} protocol={} {event}",
            self.node, self.protocol
        ));
    }
}

#[ckb_network::async_trait]
impl ckb_network::CKBProtocolHandler for TracedProtocol {
    async fn init(&mut self, context: Arc<dyn ckb_network::CKBProtocolContext + Sync>) {
        self.record("init".into());
        self.inner.init(context).await;
    }

    async fn connected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        version: &str,
    ) {
        self.record(format!("connected peer={peer:?} version={version}"));
        self.inner.connected(context, peer, version).await;
    }

    async fn disconnected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
    ) {
        self.record(format!("disconnected peer={peer:?}"));
        self.inner.disconnected(context, peer).await;
    }

    async fn received(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        data: ckb_network::bytes::Bytes,
    ) {
        if let Some(ReceiveFault::Line(route)) = &self.fault {
            let outbound = context.get_peer(peer).expect("line session").is_outbound();
            route
                .lock()
                .unwrap()
                .observe(self.node, outbound, peer, self.protocol, &data);
        }
        if self
            .fault
            .as_ref()
            .is_some_and(|fault| fault.discard(peer, &data))
        {
            self.record(format!("dropped peer={peer:?}"));
            return;
        }
        if self.trace.is_some() {
            self.record(format!(
                "received peer={peer:?} len={} hash={:?}",
                data.len(),
                ckb_hash::blake2b_256(&data)
            ));
        }
        self.inner.received(context, peer, data).await;
        self.record(format!("received-complete peer={peer:?}"));
    }

    async fn notify(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        token: u64,
    ) {
        self.record(format!("notify token={token}"));
        self.inner.notify(context, token).await;
    }

    async fn poll(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
    ) -> Option<()> {
        self.inner.poll(context).await
    }
}

fn trace_protocol(
    node: u8,
    protocol: &'static str,
    inner: Box<dyn ckb_network::CKBProtocolHandler>,
    trace: &Option<ProtocolTrace>,
    fault: Option<ReceiveFault>,
) -> Box<dyn ckb_network::CKBProtocolHandler> {
    if trace.is_none() && fault.is_none() {
        return inner;
    }
    Box::new(TracedProtocol {
        node,
        protocol,
        inner,
        trace: trace.clone(),
        fault,
    })
}

struct TimeObserver {
    protocol: ckb_sync::NetTimeProtocol,
    received: Arc<AtomicUsize>,
}

#[ckb_network::async_trait]
impl ckb_network::CKBProtocolHandler for TimeObserver {
    async fn init(&mut self, context: Arc<dyn ckb_network::CKBProtocolContext + Sync>) {
        self.protocol.init(context).await;
    }
    async fn connected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        version: &str,
    ) {
        self.protocol.connected(context, peer, version).await;
    }
    async fn received(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        data: ckb_network::bytes::Bytes,
    ) {
        assert!(
            packed::TimeReader::from_slice(&data).is_ok(),
            "invalid time message"
        );
        self.protocol.received(context, peer, data).await;
        self.received.fetch_add(1, Ordering::AcqRel);
    }
}

struct LightClientProbe {
    known_tips: Arc<Mutex<HashSet<packed::Byte32>>>,
    replies: Arc<AtomicUsize>,
}

struct FilterProbe {
    genesis: packed::Byte32,
    expected: Arc<Mutex<Option<packed::Bytes>>>,
    replies: Arc<AtomicUsize>,
}

#[ckb_network::async_trait]
impl ckb_network::CKBProtocolHandler for FilterProbe {
    async fn init(&mut self, _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>) {}
    async fn connected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        _version: &str,
    ) {
        let message = packed::BlockFilterMessage::new_builder()
            .set(
                packed::GetBlockFilters::new_builder()
                    .start_number(0u64)
                    .build(),
            )
            .build();
        context
            .async_send_message_to(peer, message.as_bytes())
            .await
            .unwrap();
    }
    async fn received(
        &mut self,
        _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        _peer: ckb_network::PeerIndex,
        data: ckb_network::bytes::Bytes,
    ) {
        let message =
            packed::BlockFilterMessageReader::from_slice(&data).expect("valid filter message");
        let packed::BlockFilterMessageUnionReader::BlockFilters(filters) = message.to_enum() else {
            panic!("expected block filter response");
        };
        assert_eq!(
            filters.block_hashes().get(0).unwrap().to_entity(),
            self.genesis
        );
        assert_eq!(
            filters.filters().get(0).unwrap().to_entity(),
            self.expected.lock().unwrap().clone().expect("built filter")
        );
        self.replies.fetch_add(1, Ordering::AcqRel);
    }
}

#[ckb_network::async_trait]
impl ckb_network::CKBProtocolHandler for LightClientProbe {
    async fn init(&mut self, _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>) {}
    async fn connected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        _version: &str,
    ) {
        let message = packed::LightClientMessage::new_builder()
            .set(packed::GetLastState::new_builder().build())
            .build();
        context
            .async_send_message_to(peer, message.as_bytes())
            .await
            .unwrap();
    }
    async fn received(
        &mut self,
        _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        _peer: ckb_network::PeerIndex,
        data: ckb_network::bytes::Bytes,
    ) {
        let message = packed::LightClientMessageReader::from_slice(&data)
            .expect("valid light client message");
        let packed::LightClientMessageUnionReader::SendLastState(state) = message.to_enum() else {
            panic!("expected light client tip response");
        };
        let tip = state.last_header().header().to_entity().into_view().hash();
        assert!(
            self.known_tips.lock().unwrap().contains(&tip),
            "unexpected light client tip {tip}"
        );
        self.replies.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
struct NodeConfig {
    receive_fault: Option<ReceiveFault>,
    probes: Option<soak::Probes>,
    consensus: ckb_chain_spec::consensus::Consensus,
    blocks: Vec<BlockView>,
    target: packed::Byte32,
    leader: bool,
    transaction: Option<TransactionView>,
    ready: tokio::sync::watch::Sender<bool>,
    chain_ready: tokio::sync::watch::Receiver<bool>,
    dial_addrs: Vec<ckb_network::multiaddr::Multiaddr>,
    discovered_peer: Option<ckb_network::PeerId>,
    partitioned_peer: Option<ckb_network::PeerId>,
    discovered_feeler: Arc<AtomicBool>,
    discovered_failure: Arc<AtomicBool>,
    seed_discovery_addr: Option<ckb_network::multiaddr::Multiaddr>,
    local_discovery: bool,
    node_key: u8,
    primary_peer: ckb_network::PeerId,
    block_primary: Arc<AtomicBool>,
    reconnect: bool,
    fail_first_dial: bool,
    dial_failed: Arc<AtomicBool>,
    fault_done: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    leader_network: NetworkHandle,
    follower_network: NetworkHandle,
    node_sync: SyncHandle,
    time_messages: Arc<AtomicUsize>,
    light_replies: Arc<AtomicUsize>,
    filter_replies: Arc<AtomicUsize>,
    genesis_filter: Arc<Mutex<Option<packed::Bytes>>>,
    database: std::path::PathBuf,
    expected_tip: Option<packed::Byte32>,
    finished: tokio::sync::watch::Sender<bool>,
    stopped: tokio::sync::watch::Receiver<bool>,
    scope: Arc<Mutex<Option<ChainServiceScope>>>,
    rpc_ready: Arc<AtomicBool>,
    rpc_verified: Arc<AtomicBool>,
    proposal_verified: Arc<AtomicBool>,
    mine: bool,
    relayed: Arc<AtomicBool>,
    mined_tip: Arc<Mutex<Option<packed::Byte32>>>,
    mined_observed: Arc<Mutex<Option<packed::Byte32>>>,
    mine_done: Arc<AtomicBool>,
    proposal_seen: Arc<AtomicBool>,
    mine_gate: Arc<AtomicBool>,
    known_tips: Arc<Mutex<HashSet<packed::Byte32>>>,
    rpc_target: Arc<Mutex<packed::Byte32>>,
    wallet: tokio::sync::mpsc::Sender<WalletRequest>,
    indexer_dir: Option<Arc<tempfile::TempDir>>,
    rich_indexer: bool,
    fork_transaction: Option<TransactionView>,
    subscription_mode: bool,
    subscription_available: Arc<AtomicBool>,
    subscription_ready: Arc<AtomicBool>,
    subscription_verified: Arc<AtomicBool>,
    subscription_unsubscribed: Arc<AtomicBool>,
    http_mode: bool,
    websocket_mode: bool,
    http_available: Arc<AtomicBool>,
    http_verified: Arc<AtomicBool>,
    reject_first: bool,
    reject_future: bool,
    protocol_trace: Option<ProtocolTrace>,
}

async fn node(config: NodeConfig) -> Result<()> {
    let NodeConfig {
        receive_fault,
        probes,
        consensus,
        blocks,
        target,
        leader,
        transaction,
        ready,
        mut chain_ready,
        dial_addrs,
        discovered_peer,
        partitioned_peer,
        discovered_feeler,
        discovered_failure,
        seed_discovery_addr,
        local_discovery,
        node_key,
        primary_peer,
        block_primary,
        reconnect,
        fail_first_dial,
        dial_failed,
        fault_done,
        connections,
        leader_network,
        follower_network,
        node_sync,
        time_messages,
        light_replies,
        filter_replies,
        genesis_filter,
        database,
        expected_tip,
        finished,
        mut stopped,
        scope,
        rpc_ready,
        rpc_verified,
        proposal_verified,
        mine,
        relayed,
        mined_tip,
        mined_observed,
        mine_done,
        proposal_seen,
        mine_gate,
        known_tips,
        rpc_target,
        wallet,
        indexer_dir,
        rich_indexer,
        fork_transaction,
        subscription_mode,
        subscription_available,
        subscription_ready,
        subscription_verified,
        subscription_unsubscribed,
        http_mode,
        websocket_mode,
        http_available,
        http_verified,
        reject_first,
        reject_future,
        protocol_trace,
    } = config;
    let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
    let assembler = ckb_app_config::BlockAssemblerConfig {
        code_hash: Default::default(),
        args: Default::default(),
        hash_type: ckb_jsonrpc_types::ScriptHashType::Data,
        message: Default::default(),
        use_binary_version_as_message_prefix: false,
        binary_version: "DST".into(),
        update_interval_millis: 100,
        notify: vec![],
        notify_scripts: vec![],
        notify_timeout_millis: 800,
        notify_auth_token: None,
    };
    let db_config = ckb_app_config::DBConfig {
        path: database,
        ..Default::default()
    };
    let builder = SharedBuilder::new("ckb", &db_config.path, &db_config, None, handle, consensus)
        .map_err(|e| anyhow::anyhow!("database initialization: {e:?}"))?;
    let (shared, mut pack) = builder
        .block_assembler_config(Some(assembler))
        .build()
        .map_err(|e| anyhow::anyhow!("shared initialization: {e:?}"))?;
    if let Some(expected) = expected_tip {
        ensure!(
            shared.snapshot().tip_header().hash() == expected,
            "restarted follower did not recover its previous tip"
        );
    }
    let chain = ChainServiceScope::new(pack.take_chain_services_builder());
    let controller = chain.chain_controller().clone();
    *scope.lock().unwrap() = Some(chain);
    let shared = Arc::new(SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    if !leader {
        *node_sync.lock().unwrap() = Some(Arc::downgrade(&shared));
    }
    shared.use_simulation_clock(1_000);
    let rpc_config = RpcConfig {
        listen_address: "127.0.0.1:0".into(),
        tcp_listen_address: None,
        ws_listen_address: None,
        max_request_body_size: 20_000_000,
        threads: None,
        rpc_batch_limit: Some(1000),
        modules: vec![
            RpcModule::Chain,
            RpcModule::Net,
            RpcModule::Stats,
            RpcModule::Miner,
            RpcModule::Pool,
            RpcModule::Subscription,
            if rich_indexer {
                RpcModule::RichIndexer
            } else {
                RpcModule::Indexer
            },
        ],
        reject_ill_transactions: true,
        enable_deprecated_rpc: false,
        extra_well_known_lock_scripts: vec![],
        extra_well_known_type_scripts: vec![],
    };
    let mut sync = Synchronizer::new(controller.clone(), Arc::clone(&shared));
    sync.inline_blocking_for_simulation();
    let relay = Relayer::new(controller.clone(), Arc::clone(&shared));
    let dir = tempfile::tempdir()?;
    ckb_app_config::write_secret_to_file(&[node_key; 32], dir.path().join("secret_key"))?;
    let mut support_protocols = vec![
        SupportProtocol::Ping,
        SupportProtocol::Discovery,
        SupportProtocol::DisconnectMessage,
    ];
    if local_discovery {
        support_protocols.push(SupportProtocol::Feeler);
    }
    let network_config = NetworkConfig {
        path: dir.path().to_path_buf(),
        max_peers: 19,
        max_outbound_peers: 5,
        support_protocols,
        discovery_local_address: local_discovery,
        connect_outbound_interval_secs: if dial_addrs.is_empty() { 0 } else { 1 },
        whitelist_peers: dial_addrs.clone(),
        ping_interval_secs: 1,
        ping_timeout_secs: 60,
        ..Default::default()
    };
    if let Some(address) = seed_discovery_addr {
        let mut store = ckb_network::peer_store::PeerStore::default();
        store.add_outbound_addr(address, Flags::SYNC | Flags::DISCOVERY | Flags::RELAY);
        store
            .dump_to_dir(network_config.peer_store_path())
            .map_err(|error| anyhow::anyhow!("seed peer store: {error:?}"))?;
    }
    let state = Arc::new(
        NetworkState::from_config(network_config)
            .map_err(|e| anyhow::anyhow!("network initialization: {e:?}"))?,
    );
    if let Some(probes) = probes {
        probes.watch(node_key, &shared, &state);
    }
    let mut dial_requests =
        (!dial_addrs.is_empty()).then(|| ckb_network::simulation::dial_requests(&state));
    let light: Box<dyn ckb_network::CKBProtocolHandler + Send> = if leader {
        Box::new(ckb_light_client_protocol_server::LightClientProtocol::new(
            shared.shared().clone(),
        ))
    } else {
        Box::new(LightClientProbe {
            known_tips: Arc::clone(&known_tips),
            replies: Arc::clone(&light_replies),
        })
    };
    let filter: Box<dyn ckb_network::CKBProtocolHandler + Send> = if leader {
        Box::new(ckb_sync::BlockFilter::new(Arc::clone(&shared)))
    } else {
        Box::new(FilterProbe {
            genesis: shared.consensus().genesis_hash(),
            expected: Arc::clone(&genesis_filter),
            replies: Arc::clone(&filter_replies),
        })
    };
    let protocols = vec![
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::Sync,
            trace_protocol(
                node_key,
                "sync",
                Box::new(sync),
                &protocol_trace,
                receive_fault.clone().filter(|f| {
                    matches!(f, ReceiveFault::DropFirstHeaders(_) | ReceiveFault::Line(_))
                }),
            ),
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::RelayV3,
            trace_protocol(
                node_key,
                "relay",
                Box::new(relay),
                &protocol_trace,
                receive_fault.filter(|f| !matches!(f, ReceiveFault::DropFirstHeaders(_))),
            ),
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::Time,
            Box::new(TimeObserver {
                protocol: ckb_sync::NetTimeProtocol::default(),
                received: Arc::clone(&time_messages),
            }),
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::LightClient,
            light,
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::Filter,
            filter,
            Arc::clone(&state),
        ),
    ];
    let service = NetworkService::new(
        Arc::clone(&state),
        protocols,
        vec![
            SupportProtocols::Identify.protocol_id(),
            SupportProtocols::Sync.protocol_id(),
            SupportProtocols::RelayV3.protocol_id(),
            SupportProtocols::Time.protocol_id(),
            SupportProtocols::LightClient.protocol_id(),
            SupportProtocols::Filter.protocol_id(),
            SupportProtocols::DisconnectMessage.protocol_id(),
        ],
        (
            "dst".into(),
            "ckb-dst".into(),
            Flags::SYNC | Flags::DISCOVERY | Flags::RELAY,
        ),
        TransportType::Tcp,
    );
    let (network, control, service_task) = service.start_simulation();
    let rpc_shared = Arc::clone(&shared);
    let rpc_network = network.clone();
    let rpc_controller = controller.clone();
    let rpc_dir = indexer_dir.clone();
    let build_rpc = move || {
        let mut rpc_builder = ckb_rpc::ServiceBuilder::new(&rpc_config)
            .enable_chain(rpc_shared.shared().clone())
            .enable_pool(rpc_shared.shared().clone(), vec![], vec![])
            .enable_miner(
                rpc_shared.shared().clone(),
                rpc_network.clone(),
                rpc_controller.clone(),
                true,
            )
            .enable_net(
                rpc_network,
                Arc::clone(&rpc_shared),
                Arc::new(rpc_controller),
            )
            .enable_stats(rpc_shared.shared().clone());
        if let Some(dir) = &rpc_dir {
            let mut indexer_config = ckb_app_config::IndexerConfig {
                store: dir.path().join("index"),
                secondary_path: dir.path().join("secondary"),
                poll_interval: 1,
                ..Default::default()
            };
            indexer_config.rich_indexer.store = dir.path().join("rich.sqlite");
            rpc_builder = rpc_builder.enable_indexer(
                rpc_shared.shared().clone(),
                &db_config,
                &indexer_config,
            );
        }
        if subscription_mode {
            rpc_builder.enable_subscription(rpc_shared.shared().clone());
        }
        rpc_builder.build()
    };
    let rpc = Arc::new(if rich_indexer || subscription_mode {
        tokio::task::spawn_blocking(build_rpc).await?
    } else {
        build_rpc()
    });
    let rpc_server = if leader {
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:8115").await?;
        let handler = Arc::new(simulation_rpc_handler(
            &rpc,
            node_key,
            protocol_trace.clone(),
        ));
        Some(tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _ = ckb_rpc::RpcServer::serve_simulation_connection(&handler, stream).await;
                });
            }
        }))
    } else {
        None
    };
    let http_server = if leader && http_mode {
        let listener =
            SimulatedHttpListener(turmoil::net::TcpListener::bind("0.0.0.0:8116").await?);
        let app = ckb_rpc::RpcServer::simulation_http_router(
            Arc::new(simulation_rpc_handler(
                &rpc,
                node_key,
                protocol_trace.clone(),
            )),
            websocket_mode,
        );
        http_available.store(true, Ordering::Release);
        Some(tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service()).await;
        }))
    } else {
        None
    };
    if node_key == 1 {
        *leader_network.lock().unwrap() = Some((Arc::clone(&state), control.clone()));
    } else if !leader {
        *follower_network.lock().unwrap() = Some((Arc::clone(&state), control.clone()));
    }
    pack.take_tx_pool_builder().start(network.clone());
    let listener = if leader {
        Some(turmoil::net::TcpListener::bind("0.0.0.0:7891").await?)
    } else {
        None
    };
    if leader {
        ckb_block_filter::filter::BlockFilter::new(shared.shared().clone())
            .start_simulation()
            .await?;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(filter) = shared
                    .store()
                    .get_block_filter(&shared.consensus().genesis_hash())
                {
                    *genesis_filter.lock().unwrap() = Some(filter);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
    }
    let starting_tip = if leader {
        None
    } else {
        blocks.last().map(BlockView::hash)
    };
    for block in blocks {
        let controller = controller.clone();
        let inserted =
            tokio::task::spawn_blocking(move || controller.blocking_process_block(Arc::new(block)))
                .await??;
        ensure!(inserted, "fixture block was already known");
    }
    if let Some(fork_tip) = starting_tip {
        ensure!(
            fork_tip != target && shared.active_chain().tip_header().hash() == fork_tip,
            "follower did not start on the intended fork"
        );
        if indexer_dir.is_some() {
            let expected: ckb_types::H256 = fork_tip.unpack();
            tokio::time::timeout(Duration::from_secs(30), async {
                while indexer_tip(&rpc).await? != Some(expected.clone()) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            if let Some(tx) = &fork_transaction {
                let response = rpc
                    .handle_request(&indexer_cells_request(tx, 7)?, None)
                    .await
                    .context("missing fork cell response")?;
                let response: serde_json::Value = serde_json::from_str(&response)?;
                ensure!(
                    indexer_contains_transaction(&response, tx, 7)?,
                    "indexer did not index fork output before reorganization"
                );
            }
        }
    }
    if leader {
        tokio::time::timeout(Duration::from_secs(30), async {
            while shared.store().get_block_filter(&target).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let expected_parent: ckb_types::H256 = target.unpack();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if miner_template(&wallet, node_key).await?.parent_hash == expected_parent {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        *node_sync.lock().unwrap() = Some(Arc::downgrade(&shared));
        if node_key == 1 {
            subscription_available.store(true, Ordering::Release);
        }
    }
    let chain_trace_task = if let Some(trace) = protocol_trace.clone() {
        let mut watch = shared
            .shared()
            .notify_controller()
            .watch_new_block(format!("dst-trace-{node_key}"))
            .await;
        Some(tokio::spawn(async move {
            while watch.changed().await.is_ok() {
                let hash = watch.borrow_and_update().clone();
                record_trace(
                    &Some(Arc::clone(&trace)),
                    format!("node={node_key} chain-notification hash={hash:#x}"),
                );
            }
        }))
    } else {
        None
    };
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    let mut synchronized = false;
    let mut submitted = false;
    let mut mined = false;
    let mut proposal_height = None;
    let mut future_checked = false;
    let mut last_peer = None;
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            result = async { ckb_network::simulation::accept(listener.as_ref().unwrap(), &control).await }, if listener.is_some() => {
                result?;
            }
            Some((addr, target)) = async { dial_requests.as_mut().unwrap().recv().await }, if dial_requests.is_some() => {
                let dial_peer = ckb_network::extract_peer_id(&addr);
                let discovered_probe = discovered_peer.as_ref().is_some_and(|peer| dial_peer.as_ref() == Some(peer))
                    && state.with_peer_registry(|registry| registry.is_feeler(&addr));
                if discovered_probe {
                    discovered_feeler.store(true, Ordering::Release);
                }
                if block_primary.load(Ordering::Acquire) && dial_peer.as_ref() == Some(&primary_peer) {
                    state.simulation_dial_failed(&addr);
                    continue;
                }
                if fail_first_dial && !dial_failed.swap(true, Ordering::AcqRel) {
                    state.simulation_dial_failed(&addr);
                    continue;
                }
                let result = ckb_network::simulation::dial(&state, &control, addr.clone(), target).await;
                if result.is_err() && partitioned_peer.is_some() && partitioned_peer == dial_peer {
                    dial_failed.store(true, Ordering::Release);
                }
                if discovered_probe && result.is_err() {
                    ensure!(!state.with_peer_registry(|registry| registry.is_feeler(&addr)), "failed discovered probe left Feeler state behind");
                    discovered_failure.store(true, Ordering::Release);
                }
            }
            _ = chain_ready.changed(), if leader && !submitted && subscription_ready.load(Ordering::Acquire) && transaction.is_some() && fault_done.load(Ordering::Acquire) && (!reconnect || connections.load(Ordering::Acquire) >= 4) => {
                if protocol_trace.is_some() { record_trace(&protocol_trace, format!("node={node_key} follower-ready-observed")); }
                let tx = transaction.as_ref().expect("relay transaction");
                if reject_first {
                    let output = tx.outputs().get(0).context("transaction output missing")?.as_builder().capacity(u64::MAX).build();
                    let invalid = tx.as_advanced_builder().set_outputs(vec![output]).build();
                    let json_tx: ckb_jsonrpc_types::Transaction = invalid.data().into();
                    let request = serde_json::json!({"jsonrpc":"2.0", "id":13, "method":"send_transaction", "params":[json_tx, "passthrough"]}).to_string();
                    let response = tokio::time::timeout(Duration::from_secs(10), call_remote_rpc(&wallet, node_key, request)).await??;
                    ensure!(response["id"] == 13 && response["error"]["code"] == ckb_rpc::RPCError::PoolRejectedMalformedTransaction as i64 && response["error"]["data"].as_str().is_some_and(|data| data.contains("outputs capacity")), "transaction was not rejected for excess capacity: {response}");
                    let present = shared.shared().tx_pool_controller().fetch_txs_with_cycles(HashSet::from([invalid.hash()])).await.map_err(|e| anyhow::anyhow!("fetch rejected transaction: {e}"))?;
                    ensure!(present.is_empty(), "rejected transaction entered the pool");
                }
                let json_tx: ckb_jsonrpc_types::Transaction = tx.data().into();
                let request = serde_json::json!({"jsonrpc":"2.0", "id":4, "method":"send_transaction", "params":[json_tx, "passthrough"]}).to_string();
                let response = tokio::time::timeout(Duration::from_secs(10), call_remote_rpc(&wallet, node_key, request)).await??;
                let submitted_hash: ckb_types::H256 = serde_json::from_value(response["result"].clone())
                    .with_context(|| format!("send_transaction rejected transaction: {response}"))?;
                let expected_hash: ckb_types::H256 = tx.hash().unpack();
                ensure!(submitted_hash == expected_hash, "send_transaction returned a different hash");
                submitted = true;
            }
            _ = poll.tick() => {
                if leader && submitted && !proposal_verified.load(Ordering::Acquire) {
                        let template = miner_template(&wallet, node_key).await?;
                        let proposal: ckb_jsonrpc_types::ProposalShortId = transaction.as_ref().expect("submitted transaction").proposal_short_id().into();
                        if template.proposals.contains(&proposal) {
                            proposal_verified.store(true, Ordering::Release);
                        }
                }
                let previous_mined = mined_tip.lock().unwrap().clone();
                let previous_observed = mined_observed.lock().unwrap().clone();
                if leader && mine && !mined && subscription_ready.load(Ordering::Acquire) && (proposal_height.is_none() || subscription_unsubscribed.load(Ordering::Acquire)) && (previous_mined.is_none() || mine_gate.load(Ordering::Acquire)) && previous_mined == previous_observed && proposal_verified.load(Ordering::Acquire) && relayed.load(Ordering::Acquire) {
                        let template = miner_template(&wallet, node_key).await?;
                        let proposal: ckb_jsonrpc_types::ProposalShortId = transaction.as_ref().expect("mining transaction").proposal_short_id().into();
                        let tx_hash: ckb_types::H256 = transaction.as_ref().expect("mining transaction").hash().unpack();
                        let contains_tx = template.transactions.iter().any(|tx| tx.hash == tx_hash);
                        let current_parent: ckb_types::H256 = shared.active_chain().tip_header().hash().unpack();
                        let commit_height = proposal_height.map(|height| height + shared.consensus().tx_proposal_window().closest());
                        let ready = template.parent_hash == current_parent && match commit_height {
                            None => template.proposals.contains(&proposal),
                            Some(height) => template.number.value() < height || contains_tx,
                        };
                        if ready {
                            if reject_future && !future_checked {
                                let future = ckb_systemtime::unix_time_as_millis() + ckb_verification::ALLOWED_FUTURE_BLOCKTIME + 60_000;
                                let future_block = packed::Block::from(template.clone()).as_advanced_builder().timestamp(future).build();
                                let json_block: ckb_jsonrpc_types::Block = future_block.data().into();
                                let request = serde_json::json!({"jsonrpc":"2.0", "id":14, "method":"submit_block", "params":["0", json_block]}).to_string();
                                let response = tokio::time::timeout(Duration::from_secs(10), call_remote_rpc(&wallet, node_key, request)).await??;
                                ensure!(response["id"] == 14 && response["error"]["code"] == ckb_rpc::RPCError::Invalid as i64 && response["error"]["data"].as_str().is_some_and(|data| data.contains("BlockTimeTooNew")), "future block was not rejected for its timestamp: {response}");
                                future_checked = true;
                            }
                            let packed: packed::Block = template.into();
                            // The simulated miner chooses a stable valid timestamp rather than
                            // inheriting the time at which the template happened to be built.
                            let timestamp = shared.active_chain().tip_header().timestamp() + 1;
                            let block = Arc::new(packed.as_advanced_builder().timestamp(timestamp).build());
                            let json_block: ckb_jsonrpc_types::Block = block.data().into();
                            let request = serde_json::json!({"jsonrpc":"2.0", "id":3, "method":"submit_block", "params":["0", json_block]}).to_string();
                            let response = tokio::time::timeout(Duration::from_secs(10), call_remote_rpc(&wallet, node_key, request)).await??;
                            let submitted: ckb_types::H256 = serde_json::from_value(response["result"].clone())
                                .with_context(|| format!("submit_block rejected candidate: {response}"))?;
                            let expected: ckb_types::H256 = block.hash().unpack();
                            ensure!(submitted == expected, "submit_block returned a different hash");
                            if proposal_height.is_none() { proposal_height = Some(block.number()); }
                            known_tips.lock().unwrap().insert(block.hash());
                            *rpc_target.lock().unwrap() = block.hash();
                            *mined_tip.lock().unwrap() = Some(block.hash());
                            if contains_tx { mine_done.store(true, Ordering::Release); }
                            mined = contains_tx;
                        }
                }
                let peer = state.with_peer_registry(|registry| registry.peers().iter().find_map(|(id, peer)| {
                    (peer.identify_info.is_some() && peer.protocols.contains_key(&SupportProtocols::Sync.protocol_id()) && peer.protocols.contains_key(&SupportProtocols::RelayV3.protocol_id())).then_some(*id)
                }));
                if peer != last_peer {
                    if peer.is_some() { connections.fetch_add(1, Ordering::AcqRel); }
                    last_peer = peer;
                }
                let tip = shared.active_chain().tip_header().hash();
                let expected_mined = mined_tip.lock().unwrap().clone();
                if !leader && (tip == target || expected_mined.as_ref() == Some(&tip)) {
                    if !synchronized {
                        if protocol_trace.is_some() { record_trace(&protocol_trace, format!("node={node_key} tip-synchronized")); }
                        ready.send(true)?;
                        synchronized = true;
                    }
                    let accepted = if let Some(tx) = &transaction {
                        !shared.shared().tx_pool_controller().fetch_txs_with_cycles(HashSet::from([tx.hash()])).await.map_err(|e| anyhow::anyhow!("fetch transaction: {e}"))?.is_empty()
                    } else { true };
                    if accepted { relayed.store(true, Ordering::Release); }
                    if mine && expected_mined.as_ref() == Some(&tip) {
                        let block = shared.store().get_block(&tip).context("mined block missing from follower store")?;
                        let proposal = transaction.as_ref().expect("mining transaction").proposal_short_id();
                        if block.data().proposals().into_iter().any(|id| id == proposal) { proposal_seen.store(true, Ordering::Release); }
                        *mined_observed.lock().unwrap() = Some(tip.clone());
                    }
                    let mining_complete = !mine || (mine_done.load(Ordering::Acquire) && expected_mined.as_ref() == Some(&tip) && proposal_seen.load(Ordering::Acquire));
                    let tx_complete = if mine { !accepted } else { accepted };
                    let indexer_complete = if indexer_dir.is_some() && mining_complete {
                        let expected: ckb_types::H256 = tip.unpack();
                        indexer_tip(&rpc).await? == Some(expected)
                    } else { indexer_dir.is_none() };
                    if tx_complete && mining_complete && indexer_complete && subscription_verified.load(Ordering::Acquire) && http_verified.load(Ordering::Acquire) && proposal_verified.load(Ordering::Acquire) && time_messages.load(Ordering::Acquire) > 0 && light_replies.load(Ordering::Acquire) > 0 && filter_replies.load(Ordering::Acquire) > 0 && fault_done.load(Ordering::Acquire) && (!reconnect || connections.load(Ordering::Acquire) >= 4) {
                        ensure!(state.with_peer_registry(|peers| peers.peers().values().any(|peer| peer.identify_info.is_some())), "follower completed without an identified peer");
                        if let Some(backup) = &discovered_peer {
                            ensure!(state.with_peer_registry(|peers| {
                                peers.get_key_by_peer_id(&primary_peer).is_none()
                                    && peers.get_key_by_peer_id(backup).is_some()
                            }), "backup was not connected after primary disconnection");
                        }
                        if mine {
                            let block = shared.store().get_block(&tip).context("mined block missing from follower store")?;
                            let hash = transaction.as_ref().expect("mining transaction").hash();
                            ensure!(block.transactions().iter().any(|tx| tx.hash() == hash), "mined block did not commit the transaction");
                        }
                        if checkpoints_enabled() {
                            let inflight = shared.state().read_inflight_blocks().total_inflight_count();
                            ensure!(inflight == 0, "unexpected outstanding downloads at completion: {inflight}");
                            let best = shared.state().shared_best_header().hash();
                            let in_pool = transaction.is_some() && accepted;
                            checkpoint("complete", format_args!(
                                "tip={tip:#x} best={best:#x} inflight={inflight} in_pool={in_pool}"
                            ));
                        }
                        tokio::time::timeout(Duration::from_secs(10), serve_simulated_rpc(Arc::clone(&rpc), Arc::clone(&rpc_ready), Arc::clone(&rpc_verified))).await??;
                        if let Some(marker) = std::env::var_os("CKB_DST_INTERNAL_CRASH_MARKER") {
                            let tx = transaction.as_ref().map(|tx| format!("{:#x}", tx.hash()));
                            let marker = std::path::PathBuf::from(marker);
                            let temporary = marker.with_extension("tmp");
                            std::fs::write(&temporary, serde_json::to_vec(&serde_json::json!({"tip": format!("{tip:#x}"), "tx": tx}))?)?;
                            std::fs::rename(temporary, marker)?;
                            // A bounded real-time pause keeps the child alive for the supervisor
                            // to kill at this checkpoint, even if the supervisor disappears.
                            std::thread::sleep(Duration::from_secs(10));
                            anyhow::bail!("crash checkpoint was not terminated");
                        }
                        finished.send(true)?;
                        break;
                    }
                }
            }
        }
    }
    if let Some(task) = rpc_server {
        task.abort();
    }
    if let Some(task) = chain_trace_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = http_server {
        task.abort();
    }
    control
        .shutdown()
        .await
        .map_err(|e| anyhow::anyhow!("shutdown: {e}"))?;
    service_task.await?;
    Ok(())
}

struct RestartStage<'a> {
    seed: u64,
    height: u64,
    workload: &'a str,
    db: &'a std::path::Path,
    previous_height: Option<u64>,
    crash_marker: Option<&'a std::path::Path>,
    scenario: &'a str,
    recovery_blocks: Option<&'a std::path::Path>,
}

fn run_restart_stage(stage: RestartStage<'_>) -> Result<()> {
    let RestartStage {
        seed,
        height,
        workload,
        db,
        previous_height,
        crash_marker,
        scenario,
        recovery_blocks,
    } = stage;
    // The crash stage is killed deliberately, so its parent owns the scratch files.
    let scratch = tempfile::tempdir()?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    for key in ["TMPDIR", "TMP", "TEMP"] {
        command.env(key, scratch.path());
    }
    command
        .args([
            seed.to_string(),
            height.to_string(),
            scenario.into(),
            workload.into(),
        ])
        .env("CKB_DST_INTERNAL_DB", db)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(height) = previous_height {
        command.env("CKB_DST_EXPECT_HEIGHT", height.to_string());
    } else {
        command.env_remove("CKB_DST_EXPECT_HEIGHT");
    }
    if let Some(marker) = crash_marker {
        command.env("CKB_DST_INTERNAL_CRASH_MARKER", marker);
    } else {
        command.env_remove("CKB_DST_INTERNAL_CRASH_MARKER");
    }
    if let Some(path) = recovery_blocks {
        command.env("CKB_DST_RECOVERY_BLOCKS", path);
    } else {
        command.env_remove("CKB_DST_RECOVERY_BLOCKS");
    }
    let mut child = command.spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if crash_marker.is_some_and(std::path::Path::exists) {
            ensure!(
                child.try_wait()?.is_none(),
                "crash stage exited before termination"
            );
            child.kill()?;
            child.wait()?;
            return Ok(());
        }
        if child.try_wait()?.is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output()?;
            anyhow::bail!(
                "restart stage timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output()?;
    ensure!(
        crash_marker.is_none(),
        "crash stage exited before reaching its checkpoint: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        output.status.success(),
        "restart stage failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn verify_mined_recovery(marker: &std::path::Path) -> Result<()> {
    let checkpoint: serde_json::Value = serde_json::from_slice(&std::fs::read(marker)?)?;
    let expected_tip: ckb_types::H256 = serde_json::from_value(checkpoint["tip"].clone())?;
    let expected_tx: ckb_types::H256 = serde_json::from_value(checkpoint["tx"].clone())?;
    let db = std::env::var_os("CKB_DST_INTERNAL_DB").context("missing recovery database")?;
    let db = std::path::PathBuf::from(db);
    let config = ckb_app_config::DBConfig {
        path: db.clone(),
        ..Default::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    let handle = ckb_async_runtime::Handle::new(runtime.handle().clone(), None);
    let (shared, pack) = SharedBuilder::new(
        "ckb",
        &db,
        &config,
        None,
        handle,
        always_success_consensus(),
    )
    .map_err(|e| anyhow::anyhow!("recovery database initialization: {e:?}"))?
    .build()
    .map_err(|e| anyhow::anyhow!("recovery shared initialization: {e:?}"))?;
    let tip: ckb_types::H256 = shared.snapshot().tip_header().hash().unpack();
    ensure!(
        tip == expected_tip,
        "recovered tip differs from committed checkpoint"
    );
    let tx_hash: packed::Byte32 = expected_tx.pack();
    let (transaction, block_hash) = shared
        .store()
        .get_transaction(&tx_hash)
        .context("committed transaction missing after recovery")?;
    ensure!(
        transaction.hash() == tx_hash && block_hash == expected_tip.pack(),
        "recovered transaction has an unexpected block"
    );
    let mut blocks = Vec::new();
    for number in 1..=shared.snapshot().tip_header().number() {
        let hash = shared
            .store()
            .get_block_hash(number)
            .context("recovered block hash missing")?;
        let block = shared
            .store()
            .get_block(&hash)
            .context("recovered block missing")?;
        blocks.push(ckb_jsonrpc_types::Block::from(block.data()));
    }
    let export =
        std::env::var_os("CKB_DST_RECOVERY_EXPORT").context("missing recovery export path")?;
    std::fs::write(export, serde_json::to_vec(&blocks)?)?;
    drop(pack);
    drop(shared);
    Ok(())
}

fn run_mined_recovery(
    db: &std::path::Path,
    marker: &std::path::Path,
    export: &std::path::Path,
) -> Result<()> {
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .env("CKB_DST_INTERNAL_DB", db)
        .env("CKB_DST_VERIFY_MINED", marker)
        .env("CKB_DST_RECOVERY_EXPORT", export)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while child.try_wait()?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output()?;
            anyhow::bail!(
                "mined recovery timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "mined recovery failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn main() -> Result<()> {
    if let Some(marker) = std::env::var_os("CKB_DST_VERIFY_MINED") {
        return verify_mined_recovery(std::path::Path::new(&marker));
    }
    let mut args = std::env::args().skip(1).peekable();
    if tools::dispatch(args.peek().map(String::as_str))? {
        return Ok(());
    }
    if let Some(mode) = args.next_if(|arg| matches!(arg.as_str(), "--soak" | "--soak-mixed")) {
        let rounds = args.next().context("missing soak rounds")?.parse()?;
        let seed = args.next().as_deref().unwrap_or("7").parse()?;
        ensure!(args.next().is_none(), "usage: ckb-dst --soak rounds [seed]");
        return soak::run(rounds, seed, mode == "--soak-mixed");
    }
    let seed: u64 = args
        .next()
        .as_deref()
        .unwrap_or("7")
        .parse()
        .context("seed must be a u64")?;
    let height: u64 = args
        .next()
        .as_deref()
        .unwrap_or("3")
        .parse()
        .context("height must be a u64")?;
    let fault = args.next().unwrap_or_else(|| "none".to_owned());
    let workload = args.next().unwrap_or_else(|| "sync".to_owned());
    ensure!(
        args.next().is_none(),
        "usage: ckb-dst [seed] [height] [scenario] [sync|relay]"
    );
    run_scenario(seed, height, fault, workload, None)
}

fn run_scenario(
    seed: u64,
    height: u64,
    fault: String,
    workload: String,
    probes: Option<soak::Probes>,
) -> Result<()> {
    let churn_plan = churn::Plan::parse(&fault);
    let churn = churn_plan.is_some();
    ensure!(
        workload == "sync" || workload == "relay",
        "workload must be sync or relay"
    );
    ensure!(
        [
            "none",
            "hold",
            "hold-connected",
            "hold-block",
            "hold-rpc",
            "mine",
            "mine-hold",
            "mine-reconnect",
            "mine-wallet-hold",
            "mine-crash",
            "mine-indexer",
            "mine-rich-indexer",
            "mine-subscription",
            "mine-http",
            "mine-websocket",
            "mine-reject",
            "mine-future",
            "mine-epoch",
            "fork",
            "fork-indexer",
            "fork-epoch-indexer",
            "fork-rich-indexer",
            "multi-peer",
            "multi-peer-hold",
            "multi-peer-fork-partition",
            growing_forks::SCENARIO,
            growing_forks::CONVERGENCE,
            growing_forks::POOL_REORG,
            LOST_HEADERS,
            line::SCENARIO,
            "multi-peer-longer-chain",
            "multi-peer-discovery",
            "multi-peer-discovery-retry",
            "reconnect",
            "message-reconnect",
            "dial-failure",
            "restart",
            "crash"
        ]
        .contains(&fault.as_str())
            || churn
            || churn::mixed_mask(&fault).is_some(),
        "unknown fault scenario"
    );
    ensure!(
        height > 0 && height <= 100,
        "height must be between 1 and 100"
    );
    ensure!(
        !(churn
            || matches!(
                fault.as_str(),
                "multi-peer-longer-chain" | "multi-peer-discovery" | "multi-peer-discovery-retry"
            ))
            || height < 100,
        "multi-peer longer-chain scenarios require height below 100"
    );
    ensure!(
        fault != "multi-peer-longer-chain" || workload == "sync",
        "multi-peer-longer-chain requires the sync workload"
    );
    let mask = churn::mixed_mask(&fault);
    ensure!(
        mask.is_none() || (height == 19 && workload == "relay"),
        "mixed requires height 19 and relay"
    );
    let pool_reorg = fault == growing_forks::POOL_REORG;
    ensure!(!pool_reorg || height == 17, "pool reorg requires height 17");
    let common_height = if pool_reorg || mask.is_some() {
        growing_forks::COMMON
    } else {
        2
    };
    let fork_height = common_height as u64 + 1;
    let converge = mask.is_some() || pool_reorg || fault == growing_forks::CONVERGENCE;
    let growing = converge || fault == growing_forks::SCENARIO;
    ensure!(!growing || height >= 5, "growing forks require height >= 5");
    let partition = growing || fault == "multi-peer-fork-partition";
    let fork = fault == "multi-peer-fork-partition"
        || matches!(
            fault.as_str(),
            "fork" | "fork-indexer" | "fork-rich-indexer" | "fork-epoch-indexer"
        );
    ensure!(!fork || height >= 4, "fork workload requires height >= 4");
    ensure!(
        !matches!(
            fault.as_str(),
            "fork-indexer" | "fork-rich-indexer" | "fork-epoch-indexer"
        ) || (12..100).contains(&height),
        "fork-indexer requires height between 12 and 99"
    );
    ensure!(
        !matches!(
            fault.as_str(),
            "mine"
                | "mine-hold"
                | "mine-reconnect"
                | "mine-wallet-hold"
                | "mine-crash"
                | "mine-indexer"
                | "mine-rich-indexer"
                | "mine-subscription"
                | "mine-http"
                | "mine-websocket"
                | "mine-reject"
                | "mine-future"
                | "mine-epoch"
        ) || workload == "relay",
        "mining requires the relay workload"
    );
    ensure!(
        !matches!(fault.as_str(), "restart" | "crash") || height < 100,
        "restart and crash workloads require height < 100"
    );
    ensure!(
        !matches!(fault.as_str(), "mine-epoch" | "fork-epoch-indexer") || height >= 22,
        "epoch scenarios require height at least 22"
    );
    ensure!(
        std::env::var_os("CKB_DST_PROTOCOL_TRACE").is_none()
            || !matches!(fault.as_str(), "restart" | "crash" | "mine-crash"),
        "protocol tracing does not support multi-process restart scenarios"
    );
    if matches!(fault.as_str(), "restart" | "crash" | "mine-crash") {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("follower");
        let marker = dir.path().join("crash-checkpoint");
        run_restart_stage(RestartStage {
            seed,
            height,
            workload: &workload,
            db: &db,
            previous_height: None,
            crash_marker: (fault != "restart").then_some(marker.as_path()),
            scenario: if fault == "mine-crash" {
                "mine"
            } else {
                "none"
            },
            recovery_blocks: None,
        })?;
        if fault == "mine-crash" {
            let export = dir.path().join("recovered-blocks.json");
            run_mined_recovery(&db, &marker, &export)?;
            let recovered: Vec<serde_json::Value> =
                serde_json::from_slice(&std::fs::read(&export)?)?;
            run_restart_stage(RestartStage {
                seed: seed.wrapping_add(1),
                height,
                workload: "sync",
                db: &db,
                previous_height: Some(recovered.len() as u64),
                crash_marker: None,
                scenario: "none",
                recovery_blocks: Some(&export),
            })?;
            println!(
                "seed={seed} height={height}: follower synchronized (fault={fault}, workload={workload})"
            );
            return Ok(());
        }
        run_restart_stage(RestartStage {
            seed: seed.wrapping_add(1),
            height: height + 1,
            workload: &workload,
            db: &db,
            previous_height: Some(height),
            crash_marker: None,
            scenario: "none",
            recovery_blocks: None,
        })?;
        println!(
            "seed={seed} height={height}: follower synchronized (fault={fault}, workload={workload})"
        );
        return Ok(());
    }
    let deferred_count = match fault.as_str() {
        "multi-peer-discovery" | "multi-peer-discovery-retry" => (100 - height).min(3),
        "multi-peer-longer-chain" => 1,
        _ if churn => 1,
        _ => 0,
    };
    let fixture_extra = if deferred_count > 0 {
        deferred_count
    } else {
        u64::from(matches!(
            fault.as_str(),
            "fork-indexer" | "fork-rich-indexer" | "fork-epoch-indexer"
        ))
    };
    // Keep scratch databases alive until all node runtimes and chain scopes
    // have dropped. Only the follower may use a persistent restart database.
    let scratch = tempfile::tempdir()?;
    let (consensus, mut blocks, mut follower_blocks) =
        if let Some(path) = std::env::var_os("CKB_DST_RECOVERY_BLOCKS") {
            recovery_fixture(scratch.path(), std::path::Path::new(&path))?
        } else {
            fixture(
                scratch.path(),
                height + fixture_extra,
                fork,
                matches!(
                    fault.as_str(),
                    "fork-indexer" | "fork-rich-indexer" | "fork-epoch-indexer"
                ),
                matches!(fault.as_str(), "mine-epoch" | "fork-epoch-indexer"),
                pool_reorg,
            )?
        };
    if matches!(fault.as_str(), "mine-epoch" | "fork-epoch-indexer") {
        let epoch = blocks.last().unwrap().header().epoch().number();
        ensure!(
            epoch > 0 && (height < 80 || epoch >= 2),
            "fixture did not cross the expected epoch boundaries"
        );
    }
    let fork_transaction = if matches!(
        fault.as_str(),
        "fork-indexer" | "fork-rich-indexer" | "fork-epoch-indexer"
    ) {
        Some(
            follower_blocks
                .last()
                .context("missing fork block")?
                .transactions()
                .first()
                .cloned()
                .context("missing fork cellbase")?,
        )
    } else {
        None
    };
    let epoch_ms = consensus.genesis_block().header().timestamp() + 60_000;
    let split = blocks
        .len()
        .checked_sub(deferred_count as usize)
        .context("missing deferred blocks")?;
    let deferred_blocks = blocks.split_off(split);
    let leader_target = blocks.last().unwrap().hash();
    let target = deferred_blocks
        .last()
        .map_or_else(|| leader_target.clone(), BlockView::hash);
    let initial_height = blocks.last().unwrap().number();
    let target_fingerprint = format!("{target:#x}");
    let database = std::env::var_os("CKB_DST_INTERNAL_DB")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| scratch.path().join("follower"));
    let previous_height = std::env::var("CKB_DST_EXPECT_HEIGHT")
        .ok()
        .map(|height| height.parse::<usize>())
        .transpose()
        .context("invalid previous height")?;
    let expected_tip = previous_height
        .map(|height| {
            blocks
                .get(height.checked_sub(1).unwrap_or(usize::MAX))
                .map(BlockView::hash)
                .context("previous height outside fixture")
        })
        .transpose()?;
    let transaction = if workload == "relay" {
        Some(spend_reward(blocks.last().unwrap(), &consensus, 500)?)
    } else {
        None
    };
    let transaction_fingerprint = transaction
        .as_ref()
        .map(|tx| format!("{:#x}", tx.hash()))
        .unwrap_or_else(|| "none".into());
    let subscription_transaction = transaction.as_ref().map(TransactionView::hash);
    let leader_scope = Arc::new(Mutex::new(None));
    let follower_scope = Arc::new(Mutex::new(None));
    let backup_scope = Arc::new(Mutex::new(None));
    let (finished, stopped) = tokio::sync::watch::channel(false);
    let (ready, chain_ready) = tokio::sync::watch::channel(false);
    let (wallet, mut wallet_requests) = tokio::sync::mpsc::channel::<WalletRequest>(8);
    let observer = stopped.clone();
    let fault_observer = stopped.clone();
    let connected_fault_observer = stopped.clone();
    let block_fault_observer = stopped.clone();
    let connections = Arc::new(AtomicUsize::new(0));
    let dial_failed = Arc::new(AtomicBool::new(false));

    let line = fault == line::SCENARIO;
    let route = if line {
        let tx = transaction
            .as_ref()
            .context("multi-peer-line requires relay")?;
        Some(Arc::new(Mutex::new(line::Route::new(
            target.clone(),
            tx.hash(),
        ))))
    } else {
        None
    };
    let lost_headers = fault == LOST_HEADERS;
    ensure!(
        !lost_headers || (height == 3 && workload == "sync"),
        "lost headers requires height 3 and sync"
    );
    let dropped = Arc::new(Mutex::new(None));
    let multi_peer = partition
        || lost_headers
        || churn
        || matches!(
            fault.as_str(),
            "multi-peer"
                | "multi-peer-hold"
                | "multi-peer-longer-chain"
                | "multi-peer-discovery"
                | "multi-peer-discovery-retry"
        );
    let fault_done = Arc::new(AtomicBool::new(
        !multi_peer
            && !matches!(
                fault.as_str(),
                "hold-connected" | "hold-block" | "reconnect" | "message-reconnect"
            ),
    ));
    let leader_network = Arc::new(Mutex::new(None));
    let follower_network = Arc::new(Mutex::new(None));
    let block_primary = Arc::new(AtomicBool::new(false));
    let follower_sync = Arc::new(Mutex::new(None));
    let time_messages = Arc::new(AtomicUsize::new(0));
    let light_replies = Arc::new(AtomicUsize::new(0));
    let filter_replies = Arc::new(AtomicUsize::new(0));
    let genesis_filter = Arc::new(Mutex::new(None));
    let protocol_trace_path = std::env::var_os("CKB_DST_PROTOCOL_TRACE");
    let protocol_trace = protocol_trace_path
        .as_ref()
        .map(|_| Arc::new(Mutex::new(Vec::new())));
    let rich_indexer = matches!(fault.as_str(), "mine-rich-indexer" | "fork-rich-indexer");
    let indexer_dir = if matches!(
        fault.as_str(),
        "mine-indexer"
            | "fork-indexer"
            | "mine-rich-indexer"
            | "fork-rich-indexer"
            | "fork-epoch-indexer"
    ) {
        Some(Arc::new(tempfile::tempdir()?))
    } else {
        None
    };
    let has_indexer = indexer_dir.is_some();
    let indexed_transaction = if matches!(fault.as_str(), "mine-indexer" | "mine-rich-indexer") {
        transaction.clone()
    } else {
        None
    };
    let rpc_ready = Arc::new(AtomicBool::new(false));
    let rpc_verified = Arc::new(AtomicBool::new(false));
    let proposal_verified = Arc::new(AtomicBool::new(transaction.is_none()));
    let rpc_target = Arc::new(Mutex::new(target.clone()));
    let relayed = Arc::new(AtomicBool::new(false));
    let mined_tip = Arc::new(Mutex::new(None));
    let mined_observed = Arc::new(Mutex::new(None));
    let mine_done = Arc::new(AtomicBool::new(false));
    let proposal_seen = Arc::new(AtomicBool::new(false));
    let mine_gate = Arc::new(AtomicBool::new(!matches!(
        fault.as_str(),
        "mine-hold" | "mine-reconnect"
    )));
    let known_tips = Arc::new(Mutex::new(HashSet::from([
        target.clone(),
        leader_target.clone(),
    ])));
    let websocket_mode = fault == "mine-websocket";
    let subscription_mode = fault == "mine-subscription" || websocket_mode;
    let subscription_available = Arc::new(AtomicBool::new(false));
    let subscription_ready = Arc::new(AtomicBool::new(!subscription_mode));
    let subscription_verified = Arc::new(AtomicBool::new(!subscription_mode));
    let subscription_unsubscribed = Arc::new(AtomicBool::new(!subscription_mode));
    let http_check_mode = fault == "mine-http";
    let http_mode = http_check_mode || websocket_mode;
    let http_available = Arc::new(AtomicBool::new(false));
    let http_verified = Arc::new(AtomicBool::new(!http_check_mode));
    let mut builder = turmoil::Builder::new();
    // Bound the cost of simulating up to 35 minutes of header timers.
    let long_churn = churn_plan.is_some_and(|plan| plan.base == churn::LONG);
    if lost_headers || long_churn {
        builder.tick_duration(Duration::from_millis(20));
    }
    let mut sim = builder
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(epoch_ms))
        .simulation_duration(Duration::from_secs(if lost_headers {
            2100
        } else if long_churn {
            600
        } else if fault == "multi-peer-discovery-retry" {
            160
        } else {
            80
        }))
        .build();
    let leader_ip = sim.lookup("leader");
    let identity = ckb_network::secio::SecioKeyPair::secp256k1_raw_key([1; 32])
        .map_err(|e| anyhow::anyhow!("simulation identity: {e}"))?
        .peer_id();
    let mut leader_addr = socketaddr_to_multiaddr(std::net::SocketAddr::new(leader_ip, 7891));
    leader_addr.push(ckb_network::multiaddr::Protocol::P2P(
        std::borrow::Cow::Owned(identity.as_bytes().to_vec()),
    ));
    let backup_identity = ckb_network::secio::SecioKeyPair::secp256k1_raw_key([3; 32])
        .map_err(|e| anyhow::anyhow!("backup identity: {e}"))?
        .peer_id();
    let rpc_expected_peer = if multi_peer || line {
        &backup_identity
    } else {
        &identity
    }
    .to_base58();
    let backup_ip = sim.lookup("backup");
    let mut backup_addr = socketaddr_to_multiaddr(std::net::SocketAddr::new(backup_ip, 7891));
    backup_addr.push(ckb_network::multiaddr::Protocol::P2P(
        std::borrow::Cow::Owned(backup_identity.as_bytes().to_vec()),
    ));
    let discovered_feeler = Arc::new(AtomicBool::new(false));
    let discovered_failure = Arc::new(AtomicBool::new(false));
    let discovery_retry = fault == "multi-peer-discovery-retry";
    let discovery_failover = matches!(
        fault.as_str(),
        "multi-peer-discovery" | "multi-peer-discovery-retry"
    );
    let (start_backup, mut backup_starting) = tokio::sync::watch::channel(false);
    // The fixture provides a reference hash and spendable reward. Neither
    // source receives any block beyond the common ancestor in this scenario.
    let mixed = mask
        .map(|mask| growing_forks::Mixed::new(seed, mask, &blocks, &consensus))
        .transpose()?;
    let spends = pool_reorg
        .then(|| growing_forks::Spends::new(&blocks, &consensus))
        .transpose()?;
    let canonical_fork = if partition {
        Some(
            blocks
                .get(common_height)
                .context("missing reference fork block")?
                .hash(),
        )
    } else {
        None
    };
    let leader_target = if growing {
        blocks.truncate(common_height);
        let common = blocks[common_height - 1].hash();
        known_tips.lock().unwrap().insert(common.clone());
        common
    } else {
        leader_target
    };
    let mut leader = NodeConfig {
        receive_fault: pool_reorg.then(|| ReceiveFault::PauseTransactions(Arc::clone(&fault_done))),
        probes: probes.clone(),
        consensus: consensus.clone(),
        blocks,
        target: leader_target,
        leader: true,
        transaction: transaction.clone(),
        ready: ready.clone(),
        chain_ready: chain_ready.clone(),
        dial_addrs: vec![],
        discovered_peer: None,
        partitioned_peer: None,
        discovered_feeler: Arc::clone(&discovered_feeler),
        discovered_failure: Arc::clone(&discovered_failure),
        seed_discovery_addr: discovery_failover.then(|| backup_addr.clone()),
        local_discovery: discovery_failover,
        node_key: 1,
        primary_peer: identity.clone(),
        block_primary: Arc::clone(&block_primary),
        reconnect: matches!(fault.as_str(), "reconnect" | "message-reconnect"),
        fail_first_dial: false,
        dial_failed: Arc::clone(&dial_failed),
        fault_done: Arc::clone(&fault_done),
        connections: Arc::clone(&connections),
        leader_network: Arc::clone(&leader_network),
        follower_network: Arc::clone(&follower_network),
        node_sync: SyncHandle::default(),
        time_messages: Arc::clone(&time_messages),
        light_replies: Arc::clone(&light_replies),
        filter_replies: Arc::clone(&filter_replies),
        genesis_filter: Arc::clone(&genesis_filter),
        database: scratch.path().join("leader"),
        expected_tip: None,
        finished: finished.clone(),
        stopped: stopped.clone(),
        scope: Arc::clone(&leader_scope),
        rpc_ready: Arc::clone(&rpc_ready),
        rpc_verified: Arc::clone(&rpc_verified),
        proposal_verified: Arc::clone(&proposal_verified),
        mine: matches!(
            fault.as_str(),
            "mine"
                | "mine-hold"
                | "mine-reconnect"
                | "mine-wallet-hold"
                | "mine-indexer"
                | "mine-rich-indexer"
                | "mine-subscription"
                | "mine-http"
                | "mine-websocket"
                | "mine-reject"
                | "mine-future"
                | "mine-epoch"
        ),
        relayed: Arc::clone(&relayed),
        mined_tip: Arc::clone(&mined_tip),
        mined_observed: Arc::clone(&mined_observed),
        mine_done: Arc::clone(&mine_done),
        proposal_seen: Arc::clone(&proposal_seen),
        mine_gate: Arc::clone(&mine_gate),
        known_tips: Arc::clone(&known_tips),
        rpc_target: Arc::clone(&rpc_target),
        wallet: wallet.clone(),
        indexer_dir: None,
        rich_indexer: false,
        fork_transaction: None,
        subscription_mode,
        subscription_available: Arc::clone(&subscription_available),
        subscription_ready: Arc::clone(&subscription_ready),
        subscription_verified: Arc::clone(&subscription_verified),
        subscription_unsubscribed: Arc::clone(&subscription_unsubscribed),
        http_mode,
        websocket_mode,
        http_available: Arc::clone(&http_available),
        http_verified: Arc::clone(&http_verified),
        reject_first: fault == "mine-reject",
        reject_future: fault == "mine-future",
        protocol_trace: protocol_trace.clone(),
    };
    if let Some(route) = &route {
        leader.receive_fault = Some(ReceiveFault::Line(Arc::clone(route)));
    }
    let backup = if multi_peer || line {
        let mut backup = leader.clone();
        backup.node_key = 3;
        if line {
            backup.transaction = None;
            backup.dial_addrs = vec![leader_addr.clone()];
        }
        if lost_headers || line {
            backup.blocks.clear();
            backup.target = consensus.genesis_hash();
            known_tips.lock().unwrap().insert(backup.target.clone());
        }
        backup.node_sync = SyncHandle::default();
        backup.database = scratch.path().join("backup");
        backup.scope = Arc::clone(&backup_scope);
        backup.seed_discovery_addr = None;
        if !churn && !deferred_blocks.is_empty() {
            backup.blocks.extend(deferred_blocks.iter().cloned());
            backup.target = target.clone();
        }
        Some(backup)
    } else {
        None
    };
    let miners =
        growing.then(|| growing_forks::Miners::new(&leader, backup.as_ref().unwrap(), spends));
    let mut fork_tips = if let Some(canonical) = canonical_fork {
        if !growing {
            let short = follower_blocks.last().context("missing short fork")?.hash();
            ensure!(short != canonical, "fixture did not diverge at height 3");
            leader.blocks = std::mem::take(&mut follower_blocks);
            known_tips.lock().unwrap().insert(short.clone());
            leader.target = short;
        }
        leader.transaction = None;
        Some((leader.target.clone(), canonical))
    } else {
        None
    };
    let follower = NodeConfig {
        receive_fault: if lost_headers {
            Some(ReceiveFault::DropFirstHeaders(Arc::clone(&dropped)))
        } else if let Some(m) = &mixed {
            Some(ReceiveFault::ObserveRelay(Arc::clone(&m.evidence)))
        } else {
            leader.receive_fault.clone()
        },
        probes,
        consensus,
        blocks: follower_blocks,
        target: target.clone(),
        leader: false,
        transaction,
        ready,
        chain_ready,
        dial_addrs: if line {
            vec![backup_addr]
        } else if backup.is_some() && !discovery_failover {
            vec![leader_addr, backup_addr]
        } else {
            vec![leader_addr]
        },
        discovered_peer: discovery_failover.then(|| backup_identity.clone()),
        partitioned_peer: partition.then(|| backup_identity.clone()),
        discovered_feeler: Arc::clone(&discovered_feeler),
        discovered_failure: Arc::clone(&discovered_failure),
        seed_discovery_addr: None,
        local_discovery: discovery_failover,
        node_key: 2,
        primary_peer: identity.clone(),
        block_primary: Arc::clone(&block_primary),
        reconnect: matches!(fault.as_str(), "reconnect" | "message-reconnect"),
        fail_first_dial: fault == "dial-failure",
        dial_failed: Arc::clone(&dial_failed),
        fault_done: Arc::clone(&fault_done),
        connections: Arc::clone(&connections),
        leader_network: Arc::clone(&leader_network),
        follower_network: Arc::clone(&follower_network),
        node_sync: Arc::clone(&follower_sync),
        time_messages,
        light_replies,
        filter_replies,
        genesis_filter,
        database,
        expected_tip,
        finished,
        stopped,
        scope: Arc::clone(&follower_scope),
        rpc_ready: Arc::clone(&rpc_ready),
        rpc_verified: Arc::clone(&rpc_verified),
        proposal_verified: Arc::clone(&proposal_verified),
        mine: matches!(
            fault.as_str(),
            "mine"
                | "mine-hold"
                | "mine-reconnect"
                | "mine-wallet-hold"
                | "mine-indexer"
                | "mine-rich-indexer"
                | "mine-subscription"
                | "mine-http"
                | "mine-websocket"
                | "mine-reject"
                | "mine-future"
                | "mine-epoch"
        ),
        relayed: Arc::clone(&relayed),
        mined_tip: Arc::clone(&mined_tip),
        mined_observed: Arc::clone(&mined_observed),
        mine_done: Arc::clone(&mine_done),
        proposal_seen: Arc::clone(&proposal_seen),
        mine_gate: Arc::clone(&mine_gate),
        known_tips: Arc::clone(&known_tips),
        rpc_target: Arc::clone(&rpc_target),
        wallet: wallet.clone(),
        indexer_dir,
        rich_indexer,
        fork_transaction: fork_transaction.clone(),
        subscription_mode: false,
        subscription_available: Arc::clone(&subscription_available),
        subscription_ready: Arc::clone(&subscription_ready),
        subscription_verified: Arc::clone(&subscription_verified),
        subscription_unsubscribed: Arc::clone(&subscription_unsubscribed),
        http_mode: false,
        websocket_mode: false,
        http_available: Arc::clone(&http_available),
        http_verified: Arc::clone(&http_verified),
        reject_first: false,
        reject_future: false,
        protocol_trace: protocol_trace.clone(),
    };
    drop(wallet);
    if http_check_mode {
        let available = Arc::clone(&http_available);
        let mined = Arc::clone(&mine_done);
        let verified = Arc::clone(&http_verified);
        let target = Arc::clone(&rpc_target);
        sim.client("http-client", async move {
            check_http_rpc(available, mined, verified, target)
                .await
                .map_err(|error| -> Box<dyn std::error::Error> { error.to_string().into() })?;
            Ok(())
        });
    }
    if subscription_mode {
        let available = Arc::clone(&subscription_available);
        let ready = Arc::clone(&subscription_ready);
        let verified = Arc::clone(&subscription_verified);
        let unsubscribed = Arc::clone(&subscription_unsubscribed);
        let tips = Arc::clone(&known_tips);
        let tx = subscription_transaction.context("subscription transaction missing")?;
        sim.client("rpc-subscriber", async move {
            let result = if websocket_mode {
                follow_ws_tip(
                    available,
                    ready,
                    verified,
                    tips,
                    initial_height,
                    unsubscribed,
                )
                .await
            } else {
                follow_new_tip(
                    available,
                    ready,
                    verified,
                    tips,
                    initial_height,
                    tx,
                    unsubscribed,
                )
                .await
            };
            result.map_err(|error| -> Box<dyn std::error::Error> { error.to_string().into() })?;
            Ok(())
        });
    }
    let mut wallet_hold = (fault == "mine-wallet-hold").then(|| Arc::new(WalletHold::default()));
    if let Some(hold) = wallet_hold.clone() {
        sim.client("wallet-fault", async move {
            while !hold.connected.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            turmoil::hold("rpc-wallet", "leader");
            hold.held.store(true, Ordering::Release);
            while !hold.sent.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                !hold.completed.load(Ordering::Acquire),
                "wallet RPC completed while the link was held"
            );
            turmoil::release("rpc-wallet", "leader");
            Ok(())
        });
    }
    let wallet_trace = protocol_trace.clone();
    sim.client("rpc-wallet", async move {
        while let Some((node, request, reply)) = wallet_requests.recv().await {
            let request_value = serde_json::from_str::<serde_json::Value>(&request).ok();
            let method = request_value
                .as_ref()
                .and_then(|value| value["method"].as_str())
                .unwrap_or("unknown");
            let is_submission = method == "send_transaction";
            if wallet_trace.is_some() {
                record_trace(
                    &wallet_trace,
                    format!("wallet node={node} rpc={method} start"),
                );
            }
            let hold = if is_submission {
                wallet_hold.take()
            } else {
                None
            };
            let result = wallet_request(node, request, hold)
                .await
                .map_err(|error| format!("{error:#}"));
            if wallet_trace.is_some() {
                record_trace(
                    &wallet_trace,
                    format!(
                        "wallet node={node} rpc={method} complete ok={}",
                        result.is_ok()
                    ),
                );
            }
            let _ = reply.send(result);
        }
        Ok(())
    });
    if fault == "hold" {
        sim.client("fault", async move {
            turmoil::hold("leader", "follower");
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                !*fault_observer.borrow(),
                "synchronization completed while link was held"
            );
            turmoil::release("leader", "follower");
            Ok(())
        });
    }
    if matches!(fault.as_str(), "reconnect" | "message-reconnect") {
        let send_message = fault == "message-reconnect";
        let connections = Arc::clone(&connections);
        let fault_done = Arc::clone(&fault_done);
        let leader_network = Arc::clone(&leader_network);
        sim.client("fault", async move {
            while connections.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (state, control) = leader_network
                .lock()
                .unwrap()
                .clone()
                .expect("leader network started");
            let peer = loop {
                let peer = state.with_peer_registry(|registry| {
                    registry.peers().iter().find_map(|(id, peer)| {
                        (!send_message
                            || peer
                                .protocols
                                .contains_key(&SupportProtocols::DisconnectMessage.protocol_id()))
                        .then_some(*id)
                    })
                });
                if let Some(peer) = peer {
                    break peer;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            if send_message {
                control
                    .quick_send_message_to(
                        peer,
                        SupportProtocols::DisconnectMessage.protocol_id(),
                        ckb_types::bytes::Bytes::from_static(b"simulation disconnect"),
                    )
                    .await?;
            } else {
                control.disconnect(peer).await?;
            }
            loop {
                let reconnected = state.with_peer_registry(|registry| {
                    registry.peers().iter().any(|(id, connected)| {
                        *id != peer
                            && connected.identify_info.is_some()
                            && connected
                                .protocols
                                .contains_key(&SupportProtocols::Sync.protocol_id())
                    })
                });
                if reconnected {
                    fault_done.store(true, Ordering::Release);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        });
    }
    if fault == "hold-connected" {
        let connections = Arc::clone(&connections);
        let fault_done = Arc::clone(&fault_done);
        sim.client("fault", async move {
            while connections.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            turmoil::hold("leader", "follower");
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                !*connected_fault_observer.borrow(),
                "workload completed while link was held"
            );
            turmoil::release("leader", "follower");
            fault_done.store(true, Ordering::Release);
            Ok(())
        });
    }
    if fault == "hold-block" {
        let follower_sync = Arc::clone(&follower_sync);
        let fault_done = Arc::clone(&fault_done);
        sim.client("fault", async move {
            let (block, original) = loop {
                let current = follower_sync
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .and_then(|shared| {
                        let inflight = shared.state().read_inflight_blocks();
                        let block = inflight
                            .blocks_iter()
                            .flat_map(|(_, blocks)| blocks.iter())
                            .min_by_key(|block| block.number())
                            .cloned()?;
                        Some((block.clone(), inflight.simulation_request_time(&block)?))
                    });
                if let Some(current) = current {
                    break current;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            };
            turmoil::hold("leader", "follower");
            tokio::time::sleep(Duration::from_millis(
                ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT + 2_000,
            ))
            .await;
            assert!(
                !*block_fault_observer.borrow(),
                "workload completed while block response was held"
            );
            let shared = follower_sync
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade)
                .expect("follower alive");
            assert!(
                shared
                    .state()
                    .read_inflight_blocks()
                    .simulation_request_time(&block)
                    .is_some_and(|time| time > original),
                "block request was not retried"
            );
            turmoil::release("leader", "follower");
            fault_done.store(true, Ordering::Release);
            Ok(())
        });
    }
    if multi_peer {
        let trace = protocol_trace.clone();
        let backup_scope = Arc::clone(&backup_scope);
        let hold_primary = fault == "multi-peer-hold";

        let partition_dial_failed = Arc::clone(&dial_failed);
        let release_backup = partition
            || matches!(
                fault.as_str(),
                "multi-peer-longer-chain" | "multi-peer-discovery" | "multi-peer-discovery-retry"
            );
        let follower_network = Arc::clone(&follower_network);
        let leader_network = Arc::clone(&leader_network);
        let block_primary = Arc::clone(&block_primary);
        let fault_done = Arc::clone(&fault_done);
        let discovered_feeler = Arc::clone(&discovered_feeler);
        let discovered_failure = Arc::clone(&discovered_failure);
        let primary = identity;
        let backup = backup_identity;
        let follower_sync = Arc::clone(&follower_sync);
        let first_tip = mixed
            .as_ref()
            .map_or_else(|| target.clone(), |m| m.first_tip.clone());
        let expected_tip = target;
        let deferred_hashes: Vec<_> = deferred_blocks.iter().map(BlockView::hash).collect();
        sim.client("fault", async move {
            let follower = || {
                follower_sync
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .expect("follower alive")
            };
            loop {
                let ready = follower_network
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|(state, _)| {
                        state.with_peer_registry(|registry| {
                            [&primary, &backup]
                                .into_iter()
                                .take(if release_backup { 1 } else { 2 })
                                .all(|id| {
                                    registry
                                        .get_key_by_peer_id(id)
                                        .and_then(|key| registry.peers().get(&key))
                                        .is_some_and(|peer| {
                                            sync_relay_ready(peer)
                                                && (!discovery_failover
                                                    || peer.protocols.contains_key(
                                                        &SupportProtocols::Discovery.protocol_id(),
                                                    ))
                                        })
                                })
                        })
                    });
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if checkpoints_enabled() {
                let (state, _) = follower_network.lock().unwrap().clone().unwrap();
                checkpoint(
                    "sources-ready",
                    format_args!(
                        "peers={}",
                        state.with_peer_registry(|registry| registry.peers().len())
                    ),
                );
            }
            if lost_headers {
                let (state, control) = follower_network.lock().unwrap().clone().unwrap();
                let stable = ready_session(&state, &primary).context("primary missing")?;
                let start = tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        if let Some(time) = *dropped.lock().unwrap() {
                            break time;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .context("no nonempty SendHeaders to drop")?;
                checkpoint("lost-headers", format_args!("dropped=1"));
                let shared = follower();
                let mut churned = 0;
                let mut stalled = false;
                for tick in 1..=2040 {
                    if shared.active_chain().tip_header().hash() == expected_tip {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if tick == 600 {
                        stalled = shared.active_chain().tip_header().number() == 0;
                    }
                    if tick <= 600 && tick % 60 == 0 {
                        let old = ready_session(&state, &backup).context("backup missing")?;
                        control.disconnect(old).await?;
                        wait_for_reconnect(&state, &backup, old, Some((&primary, stable)), &trace)
                            .await?;
                        churned += 1;
                    }
                }
                assert!(
                    shared.active_chain().tip_header().hash() == expected_tip,
                    "no recovery after lost headers"
                );
                assert!(
                    ready_session(&state, &primary) == Some(stable),
                    "primary session changed"
                );
                eprintln!(
                    "headers recovery elapsed={:?} churn={churned}",
                    turmoil::since_epoch().unwrap() - start
                );
                checkpoint(
                    "header-recovery",
                    format_args!("stable=true churn={churned} stalled_600s={stalled}"),
                );
                fault_done.store(true, Ordering::Release);
                return Ok(());
            }
            if let Some(plan) = churn_plan {
                let (state, control) = follower_network.lock().unwrap().clone().unwrap();
                let shared = follower();
                for event in plan.events(seed) {
                    let (source, other, host) = if event.primary {
                        (&primary, &backup, "leader")
                    } else {
                        (&backup, &primary, "backup")
                    };
                    let old = ready_session(&state, source).expect("source ready before churn");
                    let stable = ready_session(&state, other).expect("other source ready");
                    if event.hold_ms > 0 {
                        turmoil::hold(host, "follower");
                    }
                    control.disconnect(old).await?;
                    if event.hold_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(event.hold_ms)).await;
                        turmoil::release(host, "follower");
                        checkpoint("churn-hold", format_args!("ms={}", event.hold_ms));
                    }
                    wait_for_reconnect(&state, source, old, Some((other, stable)), &trace).await?;
                    let role = if source == &primary {
                        "primary"
                    } else {
                        "backup"
                    };
                    let sync = shared.state();
                    let remaining = sync.read_inflight_blocks().peer_inflight_count(old);
                    assert!(
                        !sync.peers().state.contains_key(&old),
                        "retired {role} still in Sync"
                    );
                    assert_eq!(remaining, 0, "retired {role} still owns downloads");
                    checkpoint(
                        "replaced",
                        format_args!("role={role} retired_inflight={remaining}"),
                    );
                }
            }
            if discovery_failover {
                while !(if discovery_retry {
                    discovered_failure.load(Ordering::Acquire)
                } else {
                    discovered_feeler.load(Ordering::Acquire)
                }) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                checkpoint(
                    "discovery",
                    format_args!(
                        "feeler_selected={}",
                        discovered_feeler.load(Ordering::Acquire)
                    ),
                );
                if discovery_retry {
                    checkpoint(
                        "probe-failed",
                        format_args!("cleared={}", discovered_failure.load(Ordering::Acquire)),
                    );
                }
            }
            if let Some((short, _)) = &mut fork_tips {
                let shared = follower();
                tokio::time::timeout(Duration::from_secs(30), async {
                    while !partition_dial_failed.load(Ordering::Acquire)
                        || shared.active_chain().tip_header().hash() != *short
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .context("partition did not isolate the backup and sync the primary fork")?;
                checkpoint(
                    "partition",
                    format_args!("backup_dial_failed=true tip={short:#x}"),
                );
                if let Some(miners) = &miners {
                    let replace = async |height| -> turmoil::Result {
                        let (state, control) = follower_network.lock().unwrap().clone().unwrap();
                        let old =
                            ready_session(&state, &primary).context("missing mixed primary")?;
                        control.disconnect(old).await?;
                        wait_for_reconnect(&state, &primary, old, None, &trace).await?;
                        assert!(!shared.state().peers().state.contains_key(&old));
                        assert_eq!(
                            shared
                                .state()
                                .read_inflight_blocks()
                                .peer_inflight_count(old),
                            0
                        );
                        assert_eq!(shared.active_chain().tip_header().number(), height);
                        checkpoint("primary-replaced", format_args!("height={height}"));
                        Ok(())
                    };
                    let replacement = mask.and_then(|bits| churn::replacement_height(seed, bits));
                    if let Some(m) = &mixed {
                        m.record();
                    }
                    if replacement == Some(13) {
                        replace(13).await?;
                    }
                    *short = miners
                        .grow(
                            if mixed.is_some() { 17 } else { height },
                            short,
                            &first_tip,
                            mixed.as_ref(),
                        )
                        .await?;
                    tokio::time::timeout(Duration::from_secs(30), async {
                        while shared.active_chain().tip_header().hash() != *short {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .context("follower did not track the growing primary fork")?;
                    miners.check_commits(&shared).await?;
                    checkpoint("primary-grown", format_args!("tip={short:#x}"));
                    if replacement == Some(16) {
                        replace(16).await?;
                    }
                }
            }
            let old_primary = converge.then(|| {
                let (state, _) = follower_network.lock().unwrap().clone().unwrap();
                ready_session(&state, &primary).expect("primary ready before partition failover")
            });
            block_primary.store(true, Ordering::Release);
            let (state, control) = leader_network
                .lock()
                .unwrap()
                .clone()
                .expect("primary network started");
            let peer = state
                .with_peer_registry(|registry| registry.peers().keys().next().copied())
                .expect("primary connection");
            if hold_primary {
                turmoil::hold("leader", "follower");
            }
            control.disconnect(peer).await?;
            if hold_primary {
                tokio::time::sleep(Duration::from_secs(2)).await;
                turmoil::release("leader", "follower");
            }
            if release_backup {
                loop {
                    let disconnected =
                        follower_network
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|(state, _)| {
                                state.with_peer_registry(|registry| {
                                    registry.get_key_by_peer_id(&primary).is_none()
                                })
                            });
                    if disconnected {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let shared = follower();
                assert_ne!(
                    shared.active_chain().tip_header().hash(),
                    expected_tip,
                    "follower reached the backup tip before the link was released"
                );
                if let Some((short, canonical)) = &fork_tips {
                    assert_eq!(shared.active_chain().tip_header().hash(), *short);
                    assert!(
                        shared.store().get_block(canonical).is_none(),
                        "backup fork arrived during partition"
                    );
                    checkpoint("primary-offline", format_args!("backup_missing=true"));
                    turmoil::repair("backup", "follower");
                } else {
                    assert!(
                        deferred_hashes
                            .iter()
                            .all(|hash| shared.store().get_block(hash).is_none()),
                        "follower stored a backup-only block before the link was released"
                    );
                    checkpoint(
                        "primary-offline",
                        format_args!("missing_blocks={}", deferred_hashes.len()),
                    );
                    if discovery_retry {
                        start_backup.send(true)?;
                    } else {
                        turmoil::release("backup", "follower");
                    }
                }
            }
            loop {
                let failed_over =
                    follower_network
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|(state, _)| {
                            state.with_peer_registry(|registry| {
                                registry.get_key_by_peer_id(&primary).is_none()
                                    && registry.get_key_by_peer_id(&backup).is_some()
                            })
                        });
                if failed_over {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if checkpoints_enabled() {
                let (state, _) = follower_network.lock().unwrap().clone().unwrap();
                if release_backup {
                    // A newly registered backup may still be negotiating protocols.
                    checkpoint(
                        "failover",
                        format_args!("peers={}", state.with_peer_registry(|r| r.peers().len())),
                    );
                } else {
                    checkpoint(
                        "failover",
                        format_args!("backup_ready={}", ready_session(&state, &backup).is_some()),
                    );
                }
            }
            if churn {
                // Close the last session before the extra block exists. Hold
                // redial traffic until the backup has verified the new tip.
                let (state, control) = follower_network.lock().unwrap().clone().unwrap();
                let old = ready_session(&state, &backup).expect("backup ready after failover");
                turmoil::hold("backup", "follower");
                control.disconnect(old).await?;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while state.with_peer_registry(|registry| {
                        registry.get_key_by_peer_id(&backup).is_some()
                    }) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .context("backup session did not close")?;
                assert!(state.with_peer_registry(|registry| registry.peers().is_empty()));
                record_trace(&trace, "churn all sources disconnected".into());
                let shared = follower();
                let missing = shared.store().get_block(&expected_tip).is_none();
                assert!(missing);
                checkpoint("offline", format_args!("target_missing={missing}"));
                drop(shared);
                let controller = backup_scope
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .chain_controller()
                    .clone();
                let block = deferred_blocks
                    .into_iter()
                    .next()
                    .expect("extra backup block");
                // The fault client and the backup have separate runtimes. Let
                // the backup's transaction pool run while the chain verifies.
                let (verified, result) = tokio::sync::oneshot::channel();
                controller.asynchronous_process_remote_block(ckb_chain::RemoteBlock {
                    block: Arc::new(block),
                    verify_callback: Box::new(move |result| {
                        let _ = verified.send(result);
                    }),
                });
                let verified = tokio::time::timeout(Duration::from_secs(10), result)
                    .await
                    .context("backup verification timed out")?;
                let inserted = verified.context("backup dropped verification result")??;
                assert!(inserted, "backup already had the extra block");
                checkpoint("backup-advanced", format_args!("tip={expected_tip:#x}"));
                record_trace(&trace, "churn backup advanced".into());
                turmoil::release("backup", "follower");
                wait_for_reconnect(&state, &backup, old, None, &trace).await?;
                checkpoint(
                    "backup-restored",
                    format_args!("peers={}", state.with_peer_registry(|r| r.peers().len())),
                );
            }
            if let Some((short, canonical)) = &fork_tips {
                let shared = follower();
                tokio::time::timeout(Duration::from_secs(30), async {
                    while shared.active_chain().tip_header().hash() != first_tip {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .context("follower did not adopt the longer fork after repair")?;
                assert_eq!(
                    shared.active_chain().get_block_hash(fork_height).as_ref(),
                    Some(canonical)
                );
                checkpoint(
                    "reorganized",
                    format_args!("block{fork_height}={canonical:#x}"),
                );
                if let Some(old) = old_primary {
                    let (state, _) = follower_network.lock().unwrap().clone().unwrap();
                    let miners = miners.as_ref().expect("growing sources");
                    miners.check_isolated(short, &shared).await?;
                    let overtaking = if let Some(m) = &mixed {
                        Some(m.overtake(miners).await?)
                    } else {
                        None
                    };
                    let stable =
                        ready_session(&state, &backup).expect("backup ready after reorganization");
                    block_primary.store(false, Ordering::Release);
                    let restored =
                        wait_for_reconnect(&state, &primary, old, Some((&backup, stable)), &trace)
                            .await?;
                    checkpoint(
                        "primary-restored",
                        format_args!("peers={}", state.with_peer_registry(|r| r.peers().len())),
                    );
                    if let (Some(m), Some(tip)) = (&mixed, overtaking) {
                        m.switch_back(miners, &shared, &tip, &expected_tip).await?;
                    }
                    miners
                        .check_convergence(&shared, &expected_tip, fork_height, canonical)
                        .await?;
                    assert_eq!(ready_session(&state, &primary), Some(restored));
                    assert_eq!(ready_session(&state, &backup), Some(stable));
                    if let Some(m) = &mixed {
                        m.check_relay(&shared).await?;
                    }
                    checkpoint("converged", format_args!("nodes=3 inflight=0"));
                }
            }
            fault_done.store(true, Ordering::Release);
            Ok(())
        });
    }
    if fault == "mine-reconnect" {
        let follower_sync = Arc::clone(&follower_sync);
        let produced = Arc::clone(&mined_tip);
        let observed = Arc::clone(&mined_observed);
        let gate = Arc::clone(&mine_gate);
        let blocked = Arc::clone(&block_primary);
        let leader = Arc::clone(&leader_network);
        let follower = Arc::clone(&follower_network);
        let connections = Arc::clone(&connections);
        sim.client("mining-fault", async move {
            let proposal = loop {
                let candidate = produced.lock().unwrap().clone();
                if let Some(hash) = candidate
                    && observed.lock().unwrap().as_ref() == Some(&hash)
                {
                    break hash;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let shared = follower_sync
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade)
                .expect("follower alive at proposal");
            // Read the active tip again at each boundary. The last observed
            // proposal alone cannot establish that the follower stayed there.
            let check_proposal = |stage| {
                let tip = shared.active_chain().tip_header().hash();
                assert_eq!(tip, proposal, "follower moved while mining was paused");
                checkpoint(stage, format_args!("tip={tip:#x}"));
            };
            check_proposal("proposal");
            blocked.store(true, Ordering::Release);
            let (state, control) = leader
                .lock()
                .unwrap()
                .clone()
                .expect("leader network started");
            let peer = state
                .with_peer_registry(|peers| peers.peers().keys().next().copied())
                .expect("connected peer");
            control.disconnect(peer).await?;
            loop {
                let disconnected = follower.lock().unwrap().as_ref().is_some_and(|(state, _)| {
                    state.with_peer_registry(|peers| peers.peers().is_empty())
                });
                if disconnected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            check_proposal("miner-offline");
            blocked.store(false, Ordering::Release);
            while connections.load(Ordering::Acquire) < 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            check_proposal("miner-restored");
            gate.store(true, Ordering::Release);
            Ok(())
        });
    }
    if fault == "mine-hold" {
        let produced = Arc::clone(&mined_tip);
        let observed = Arc::clone(&mined_observed);
        let gate = Arc::clone(&mine_gate);
        sim.client("mining-fault", async move {
            let first = loop {
                let candidate = produced.lock().unwrap().clone();
                if candidate.is_some() && candidate == *observed.lock().unwrap() {
                    break candidate;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            turmoil::hold("leader", "follower");
            gate.store(true, Ordering::Release);
            let second = loop {
                let candidate = produced.lock().unwrap().clone();
                if candidate.is_some() && candidate != first {
                    break candidate;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_ne!(
                *observed.lock().unwrap(),
                second,
                "follower adopted the held block"
            );
            turmoil::release("leader", "follower");
            Ok(())
        });
    }
    let rpc_hold = if fault == "hold-rpc" {
        let connected = Arc::new(AtomicBool::new(false));
        let held = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicBool::new(false));
        let (fault_connected, fault_held, fault_sent) =
            (Arc::clone(&connected), Arc::clone(&held), Arc::clone(&sent));
        let verified = Arc::clone(&rpc_verified);
        sim.client("rpc-fault", async move {
            while !fault_connected.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            turmoil::hold("rpc-client", "follower");
            fault_held.store(true, Ordering::Release);
            while !fault_sent.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                !verified.load(Ordering::Acquire),
                "RPC completed while link was held"
            );
            turmoil::release("rpc-client", "follower");
            Ok(())
        });
        Some((connected, held, sent))
    } else {
        None
    };
    sim.client("rpc-client", async move {
        query_simulated_rpc(
            rpc_ready,
            rpc_verified,
            rpc_target,
            rpc_expected_peer,
            IndexerChecks {
                enabled: has_indexer,
                indexed_transaction,
                fork_transaction,
            },
            rpc_hold,
        )
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;
        Ok(())
    });
    sim.client("leader", async move {
        node(leader)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;
        Ok(())
    });
    let bridge = line.then(|| {
        (
            Arc::clone(&backup.as_ref().unwrap().node_sync),
            follower.target.clone(),
        )
    });
    if let Some(backup) = backup {
        sim.client("backup", async move {
            if discovery_retry {
                backup_starting.changed().await?;
            }
            node(backup)
                .await
                .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;
            Ok(())
        });
    }
    sim.client("follower", async move {
        if let Some((handle, tip)) = bridge {
            line::wait_for_bridge(&handle, &tip).await?;
        }
        node(follower)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;
        Ok(())
    });
    if matches!(
        fault.as_str(),
        "multi-peer-longer-chain" | "multi-peer-discovery"
    ) {
        sim.hold("backup", "follower");
    } else if line {
        sim.partition("leader", "follower");
    } else if partition {
        sim.partition("backup", "follower");
    }
    let result = ckb_network::with_simulation_seed(seed, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
    });
    drop(sim);
    drop(leader_scope.lock().unwrap().take());
    drop(follower_scope.lock().unwrap().take());
    drop(backup_scope.lock().unwrap().take());
    if let (Some(path), Some(trace)) = (protocol_trace_path, protocol_trace) {
        let events = trace.lock().unwrap().join("\n");
        std::fs::write(
            path,
            format!("seed={seed} height={height} fault={fault} workload={workload}\n{events}\n"),
        )?;
    }
    result.map_err(|e| anyhow::anyhow!("simulation failed: {e}"))?;
    ensure!(*observer.borrow(), "follower did not reach the target tip");
    if let Some(route) = route {
        route.lock().unwrap().verify()?;
    }
    if fault == "dial-failure" {
        ensure!(
            dial_failed.load(Ordering::Acquire),
            "dial failure was not injected"
        );
    }
    let target_fingerprint = mined_tip
        .lock()
        .unwrap()
        .as_ref()
        .map(|tip| format!("{tip:#x}"))
        .unwrap_or(target_fingerprint);
    println!(
        "seed={seed} height={height}: follower synchronized (fault={fault}, workload={workload}) tip={target_fingerprint} tx={transaction_fingerprint}"
    );
    Ok(())
}
