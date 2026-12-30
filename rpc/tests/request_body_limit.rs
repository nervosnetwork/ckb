//! Run separately because the RPC unit test suite cancels the process-wide shutdown token.

use ckb_rpc::{IoHandler, RpcServer};
use reqwest::blocking::Client;
use serde_json::Value;

#[test]
fn http_request_body_limit() {
    let (handle, _stop_rx, _runtime) = ckb_async_runtime::new_global_runtime(Some(2));
    let client = Client::builder().no_proxy().build().unwrap();
    for limit in [0, 128, 2 * 1024 * 1024 + 1] {
        let config: ckb_app_config::RpcConfig = serde_json::from_value(serde_json::json!({
            "listen_address": "127.0.0.1:0",
            "ws_listen_address": "127.0.0.1:0",
            "max_request_body_size": limit,
            "modules": []
        }))
        .unwrap();
        let server = RpcServer::new(config, IoHandler::default(), handle.clone());
        for (addr, path) in [
            (server.http_address, "/"),
            (server.ws_address.unwrap(), "/rpc"),
        ] {
            let mut body = br#"{"jsonrpc":"2.0","id":1,"method":"missing"}"#.to_vec();
            body.resize(limit, b' ');
            let url = format!("http://{addr}{path}");
            let response = client.post(&url).body(body.clone()).send().unwrap();
            assert_eq!(response.status(), 200);
            let reply = response.json::<Value>().unwrap();
            if limit == 0 {
                // An empty body passes the size check and reaches the JSON-RPC parser.
                assert_eq!(reply["error"]["code"], -32700);
            } else {
                assert_eq!(reply["id"], 1);
            }
            body.push(b' ');
            let response = client.post(&url).body(body).send().unwrap();
            assert_eq!(response.status(), 413);
        }
    }
}
