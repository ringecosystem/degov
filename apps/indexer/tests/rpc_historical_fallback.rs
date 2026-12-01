use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, routing::post};
use degov_datalens_indexer::{
    BatchReadPlanConfig, ChainContracts, ChainReadPlanBuilder, ChainReadReason, ChainReadValue,
    ChainTool, EvmRpcChainTool,
};
use ethabi::{Token, encode};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_historical_fallback_uses_typed_rpc_evidence_for_direct_and_multicall_reads() {
    for multicall in [false, true] {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::clone(&blocks);
        let route = post(move |Json(body): Json<Value>| {
            let requests = Arc::clone(&requests);
            async move {
                assert_eq!(body["method"], "eth_call");
                let block = body["params"][1].as_str().unwrap();
                requests.lock().unwrap().push(block.to_owned());
                let target = body["params"][0]["to"].as_str().unwrap();
                assert_eq!(
                    target,
                    if multicall {
                        "0xca11bde05977b3631167028862be2a173976ca11"
                    } else {
                        "0x2222222222222222222222222222222222222222"
                    }
                );

                if block == "0xc8" {
                    Json(json!({
                        "jsonrpc": "2.0", "id": 1,
                        "error": {"code": -32000, "message": "endpoint missing data: missing trie node"}
                    }))
                } else {
                    assert_eq!(block, "latest");
                    let value = encode(&[Token::Uint(777.into())]);
                    let result = if multicall {
                        encode(&[Token::Array(vec![Token::Tuple(vec![
                            Token::Bool(true),
                            Token::Bytes(value),
                        ])])])
                    } else {
                        value
                    };
                    Json(
                        json!({"jsonrpc": "2.0", "id": 1, "result": format!("0x{}", hex::encode(result))}),
                    )
                }
            }
        });
        let app = Router::new().route("/", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = EvmRpcChainTool::new(endpoint, Duration::from_secs(2)).unwrap();
        let mut builder = ChainReadPlanBuilder::new(
            1,
            ChainContracts {
                governor: "0x1111111111111111111111111111111111111111".to_owned(),
                governor_token: "0x2222222222222222222222222222222222222222".to_owned(),
                timelock: None,
            },
            BatchReadPlanConfig::default(),
        );
        builder.add_account_balance_refresh(
            "0x0000000000000000000000000000000000000001",
            200,
            ChainReadReason::TokenActivityPowerRefresh,
        );
        let mut plan = builder.build();
        if !multicall {
            plan.execution.multicall_groups.clear();
        }
        let outcome = tokio::task::block_in_place(|| client.execute_read_plan(&plan));
        server.abort();

        let report = outcome.expect("historical state error should fall back to latest");
        assert_eq!(report.results.len(), 1);
        assert_eq!(
            report.results[0].value,
            ChainReadValue::Integer("777".to_owned())
        );
        assert_eq!(blocks.lock().unwrap().as_slice(), ["0xc8", "latest"]);
    }
}
