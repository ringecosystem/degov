use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Json, Router, http::StatusCode, routing::post};
use degov_datalens_indexer::EvmRpcChainTool;
use ethabi::{ParamType, decode, ethereum_types::U256};
use sha3::{Digest, Keccak256};
use sqlx::AssertSqlSafe;

use super::*;

#[path = "timelock_reschedule.rs"]
mod timelock_reschedule;

const UNLOCK_FROM: i64 = 64_506_851;
const UNLOCK_TO: i64 = 64_509_346;
const UNLOCK_EXECUTION_BLOCK: u64 = 64_508_707;
const UNLOCK_GOVERNOR: &str = "0x65ba0624403fc5ca2b20479e9f626ed4d78e0ad9";
const UNLOCK_TIMELOCK: &str = "0xb34567c4ca697b39f72e1a8478f285329a98ed1b";
const UNLOCK_OPERATION: &str = "0x63d2f15861940ff1f80ad74e3518880e59d438d594fdf4246bc86776ceb38be4";
const UNLOCK_EXECUTED_PROPOSAL: &str =
    "a21dd476b831d624df956d67de3698db0d17d310945cdb98876f57181c0aa999";
const UNLOCK_QUEUED_PROPOSAL: &str =
    "a3566774b2a7010758448abb50bacf728cd0790b14a790fc1380fbe3581986b6";
const DONE: &str = "isOperationDone(bytes32)";
const STATE: &str = "state(uint256)";
const SNAPSHOT: &str = "proposalSnapshot(uint256)";
const DEADLINE: &str = "proposalDeadline(uint256)";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unlock_execution_chunk_preserves_done_and_advances_on_revert() {
    start_replay_logger();
    let rpc = ReplayRpc::start(vec![(DONE, RpcFault::Revert)], false).await;
    let (options, contexts) = unlock_replay_config("execution");
    let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
    let mut runner = unlock_runner(
        unlock_execution_rows(),
        options.clone(),
        contexts.clone(),
        store,
        &rpc,
    );
    let report = tokio::task::block_in_place(|| runner.run_to_target(UNLOCK_TO)).unwrap();

    assert_eq!(report.chunks_processed, 1);
    let store = runner.store();
    assert_eq!(store.checkpoint.next_block, UNLOCK_TO + 1);
    assert_eq!(store.checkpoint.processed_height, Some(UNLOCK_TO));
    assert_eq!(store.commit_count, 1);
    assert_eq!(
        store.committed_batches[0]
            .proposal
            .as_ref()
            .unwrap()
            .proposal_executed
            .len(),
        1
    );
    assert_unlock_operation(store);
    assert_eq!(
        rpc.timelock_calls.lock().unwrap().as_slice(),
        [format!(
            "0x{}{}",
            hex::encode(selector(DONE)),
            &UNLOCK_OPERATION[2..]
        )]
    );
    assert_degraded_metric(&options, "timelock_operation_state", 1).await;
    assert!(
        REPLAY_LOGGER
            .warnings
            .lock()
            .unwrap()
            .iter()
            .any(|message| {
                message.contains("dao_code=unlock-dao-execution ")
                    && message.contains("from_block=64506851 to_block=64509346")
                    && message
                        .contains("method=timelock_operation_state block_mode=Safe kind=Reverted")
                    && message.contains(UNLOCK_OPERATION)
            })
    );

    let mut replay_store = store.clone();
    replay_store.checkpoint.next_block = UNLOCK_FROM;
    let mut replay = unlock_runner(
        unlock_execution_rows(),
        options,
        contexts,
        replay_store,
        &rpc,
    );
    tokio::task::block_in_place(|| replay.run_to_target(UNLOCK_TO)).unwrap();
    assert_unlock_operation(replay.store());
    assert_eq!(replay.store().checkpoint.processed_height, Some(UNLOCK_TO));
    assert_eq!(replay.store().commit_count, 2);

    let rpc = ReplayRpc::start(vec![], false).await;
    let (options, contexts) = unlock_replay_config("healthy-execution");
    let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
    let mut healthy = unlock_runner(
        unlock_execution_rows(),
        options.clone(),
        contexts,
        store,
        &rpc,
    );
    tokio::task::block_in_place(|| healthy.run_to_target(UNLOCK_TO)).unwrap();
    assert_unlock_operation(healthy.store());
    assert_eq!(healthy.store().checkpoint.processed_height, Some(UNLOCK_TO));
    assert_degraded_metric(&options, "timelock_operation_state", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unlock_execution_chunk_blocks_transient_and_decode_failures() {
    for (fault, kind) in [
        (RpcFault::Unavailable, "Transport"),
        (RpcFault::MissingTrie, "Transport"),
        (RpcFault::Timeout, "Transport"),
        (RpcFault::BadAbi, "Decode"),
    ] {
        let rpc = ReplayRpc::start(vec![(DONE, fault)], false).await;
        let (options, contexts) = unlock_replay_config(&format!("execution-{fault:?}"));
        let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
        let mut runner = unlock_runner(
            unlock_execution_rows(),
            options.clone(),
            contexts,
            store,
            &rpc,
        );
        assert_blocked_replay(&mut runner, kind);
        assert_degraded_metric(&options, "timelock_operation_state", 0).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_timelock_lifecycle_keeps_queued_and_cancelled_when_safe_reverts() {
    let pending_id = bytes32_uint(100);
    let cancel_id = bytes32_uint(101);
    let cancel_topic = format!("0x{}", hex::encode(Keccak256::digest("Cancelled(bytes32)")));
    let mut scheduled = call_scheduled_row();
    scheduled["block_number"] = json!(UNLOCK_EXECUTION_BLOCK);
    scheduled["address"] = json!(UNLOCK_TIMELOCK);
    scheduled["topics"][1] = json!(pending_id);
    let cancelled = raw_log(
        UNLOCK_EXECUTION_BLOCK,
        0,
        3,
        UNLOCK_TIMELOCK,
        vec![&cancel_topic, &cancel_id],
        vec![],
    );

    let rpc = ReplayRpc::start(vec![(DONE, RpcFault::Revert)], false).await;
    let (options, contexts) = unlock_replay_config("lifecycle");
    let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
    let mut runner = unlock_runner(
        vec![scheduled, cancelled],
        options.clone(),
        contexts,
        store,
        &rpc,
    );
    tokio::task::block_in_place(|| runner.run_to_target(UNLOCK_TO)).unwrap();
    let operations = runner.store().timelock_repository.timelock_operations();
    assert_eq!(operations.len(), 2);
    for operation in operations.values() {
        if operation.operation_id == pending_id {
            assert_eq!(operation.state, "Queued");
            assert!(operation.ready_at.is_some());
        } else {
            assert_eq!(operation.operation_id, cancel_id);
            assert_eq!(operation.state, "Cancelled");
        }
    }
    assert_degraded_metric(&options, "timelock_operation_state", 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unlock_timelock_degradation_requires_a_lifecycle_event_for_the_same_id() {
    let rpc = ReplayRpc::start(vec![(DONE, RpcFault::Revert)], false).await;
    let (options, contexts) = unlock_replay_config("salt");
    let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
    let salt_topic = format!(
        "0x{}",
        hex::encode(Keccak256::digest("CallSalt(bytes32,bytes32)"))
    );
    let unrelated_id = bytes32_uint(100);
    let mut rows = unlock_execution_rows();
    rows.push(raw_log(
        UNLOCK_EXECUTION_BLOCK,
        0,
        275,
        UNLOCK_TIMELOCK,
        vec![&salt_topic, &unrelated_id],
        encode(&[bytes32(2)]),
    ));
    let mut runner = unlock_runner(rows, options.clone(), contexts, store, &rpc);
    assert_blocked_replay(&mut runner, "Reverted");
    assert_degraded_metric(&options, "timelock_operation_state", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unlock_governor_revert_keeps_events_and_other_reads() {
    for (name, fault, force_direct, failed_subcall, expected_state, degraded, direct_calls) in [
        (
            "direct-revert",
            Some(RpcFault::Revert),
            true,
            false,
            None,
            2,
            2,
        ),
        (
            "subcall-revert",
            Some(RpcFault::Revert),
            false,
            true,
            None,
            2,
            2,
        ),
        ("subcall-recovery", None, false, true, Some("Queued"), 0, 2),
        ("healthy", None, false, false, Some("Queued"), 0, 0),
    ] {
        let rpc = ReplayRpc::start_with_failed_state_subcall(
            fault.map(|fault| (STATE, fault)).into_iter().collect(),
            force_direct,
            failed_subcall,
        )
        .await;
        let (options, contexts) = unlock_replay_config(name);
        let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
        let mut runner = unlock_runner(
            unlock_governor_rows(),
            options.clone(),
            contexts,
            store,
            &rpc,
        );
        tokio::task::block_in_place(|| runner.run_to_target(UNLOCK_TO)).unwrap();
        let store = runner.store();
        assert_eq!(store.checkpoint.processed_height, Some(UNLOCK_TO));
        assert_eq!(store.vote_repository.data_metric().votes_count, 1);
        let batch = store.committed_batches[0].proposal.as_ref().unwrap();
        assert_eq!(batch.proposal_queued.len(), 1);
        let proposal = batch.proposals.first().unwrap();
        assert_eq!(proposal.proposal_snapshot.as_deref(), Some("111"));
        assert_eq!(proposal.proposal_deadline.as_deref(), Some("222"));
        assert_eq!(proposal.current_state.as_deref(), expected_state);
        assert_eq!(rpc.direct_state_calls.load(Ordering::Relaxed), direct_calls);
        assert_degraded_metric(&options, "governor_state", degraded).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unlock_governor_replay_blocks_required_reads_and_outer_multicall_reverts() {
    for (method, fault, force_direct, kind) in [
        (SNAPSHOT, RpcFault::Revert, false, "Reverted"),
        (DEADLINE, RpcFault::Revert, false, "Reverted"),
        (STATE, RpcFault::Unavailable, true, "Transport"),
        (STATE, RpcFault::OuterRevert, false, "Transport"),
    ] {
        let rpc = ReplayRpc::start(
            vec![(method, fault), (STATE, RpcFault::Revert)],
            force_direct,
        )
        .await;
        let (options, contexts) = unlock_replay_config(&format!("blocked-{method}-{fault:?}"));
        let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
        let mut runner = unlock_runner(
            unlock_governor_rows(),
            options.clone(),
            contexts,
            store,
            &rpc,
        );
        assert_blocked_replay(&mut runner, kind);
        assert_degraded_metric(&options, "governor_state", 0).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unlock_governor_failed_subcall_requires_direct_revert_confirmation() {
    for fault in [
        RpcFault::Unavailable,
        RpcFault::Timeout,
        RpcFault::MissingTrie,
        RpcFault::OutOfGas,
    ] {
        let rpc =
            ReplayRpc::start_with_failed_state_subcall(vec![(STATE, fault)], false, true).await;
        let (options, contexts) = unlock_replay_config(&format!("subcall-{fault:?}"));
        let store = CapturingStore::new(options.checkpoint_identity.clone(), UNLOCK_FROM);
        let mut runner = unlock_runner(
            unlock_governor_rows(),
            options.clone(),
            contexts,
            store,
            &rpc,
        );
        assert_blocked_replay(&mut runner, "Transport");
        assert_eq!(rpc.direct_state_calls.load(Ordering::Relaxed), 1);
        assert_degraded_metric(&options, "governor_state", 0).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unlock_execution_replay_persists_three_calls_and_checkpoint_in_postgres()
-> Result<(), Box<dyn std::error::Error>> {
    use degov_datalens_indexer::{PostgresIndexerRunnerStore, runtime::apply_schema_migrations};
    use sqlx::postgres::PgPoolOptions;

    let database_url = std::env::var("DEGOV_INDEXER_TEST_DATABASE_URL")?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await?;
    let schema = format!("unlock_replay_{}", std::process::id());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    sqlx::query(AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&pool)
        .await?;
    let result = async {
        apply_schema_migrations(&pool).await?;
        let (options, contexts) = unlock_replay_config("postgres");
        for (fault, should_commit) in [(RpcFault::Unavailable, false), (RpcFault::Revert, true)] {
            let rpc = ReplayRpc::start(vec![(DONE, fault)], false).await;
            let mut runner = unlock_runner(
                unlock_execution_rows(),
                options.clone(),
                contexts.clone(),
                PostgresIndexerRunnerStore::new(pool.clone()),
                &rpc,
            );
            let outcome = tokio::task::block_in_place(|| runner.run_to_target(UNLOCK_TO));
            assert_eq!(outcome.is_ok(), should_commit, "{outcome:?}");
            let checkpoint: (i64, Option<i64>) = sqlx::query_as(
                "SELECT next_block::BIGINT, processed_height::BIGINT FROM degov_indexer_checkpoint",
            )
            .fetch_one(&pool)
            .await?;
            let calls: i64 =
                sqlx::query_scalar("SELECT count(*) FROM timelock_call WHERE state = 'Done'")
                    .fetch_one(&pool)
                    .await?;
            let operation: Option<String> =
                sqlx::query_scalar("SELECT state FROM timelock_operation WHERE operation_id = $1")
                    .bind(UNLOCK_OPERATION)
                    .fetch_optional(&pool)
                    .await?;
            if should_commit {
                assert_eq!(checkpoint, (UNLOCK_TO + 1, Some(UNLOCK_TO)));
                assert_eq!(calls, 3);
                assert_eq!(operation.as_deref(), Some("Done"));
            } else {
                assert_eq!(checkpoint, (UNLOCK_FROM, None));
                assert_eq!(calls, 0);
                assert_eq!(operation, None);
            }
        }
        Ok(())
    }
    .await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    result
}

fn assert_unlock_operation(store: &CapturingStore) {
    let operations = store.timelock_repository.timelock_operations();
    assert_eq!(operations.len(), 1);
    let operation = operations.values().next().unwrap();
    assert_eq!(operation.operation_id, UNLOCK_OPERATION);
    assert_eq!(operation.state, "Done");
    assert_eq!(operation.executed_call_count, Some(3));
    let calls = store.timelock_repository.timelock_calls();
    assert_eq!(calls.len(), 3);
    assert!(calls.values().all(|call| call.state == "Done"));
}

fn assert_blocked_replay(runner: &mut NativeRunner, kind: &str) {
    let error = tokio::task::block_in_place(|| runner.run_to_target(UNLOCK_TO)).unwrap_err();
    assert!(
        error.to_string().contains(&format!("kind: {kind}")),
        "{error}"
    );
    if kind != "Reverted" {
        assert!(error.to_string().contains("retryable: true"), "{error}");
    }
    let store = runner.store();
    assert_eq!(store.checkpoint.next_block, UNLOCK_FROM);
    assert_eq!(store.checkpoint.processed_height, None);
    assert_eq!(store.commit_count, 0);
    assert!(store.proposal_repository.proposals().is_empty());
    assert!(store.timelock_repository.timelock_calls().is_empty());
    assert_eq!(store.vote_repository.data_metric().votes_count, 0);
}

async fn assert_degraded_metric(options: &IndexerRunnerOptions, method: &str, count: u64) {
    use degov_datalens_indexer::metrics::{MetricsSnapshotCache, render_prometheus_metrics};
    let (snapshot, _) = MetricsSnapshotCache::new(false, Duration::ZERO)
        .snapshot()
        .await;
    let row = snapshot
        .chunk_runtime_rows
        .iter()
        .find(|row| row.dao_code == options.checkpoint_identity.dao_code)
        .unwrap();
    assert_eq!(
        row.degraded_chain_reads
            .get(method)
            .copied()
            .unwrap_or_default(),
        count
    );
    assert_eq!(row.consecutive_failures, 0);
    if count > 0 {
        assert_eq!(row.chunk_attempts_failure_total, 0);
        let output = render_prometheus_metrics(&snapshot);
        assert!(output.lines().any(|line| {
            line.starts_with("degov_indexer_degraded_chain_reads_total{")
                && line.contains(&format!("dao_code=\"{}\"", row.dao_code))
                && line.contains(&format!("method=\"{method}\""))
                && line.ends_with(&format!(" {count}"))
        }));
    }
}

struct ReplayLogger {
    warnings: Mutex<Vec<String>>,
}

static REPLAY_LOGGER: ReplayLogger = ReplayLogger {
    warnings: Mutex::new(Vec::new()),
};

impl log::Log for ReplayLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.warnings
                .lock()
                .unwrap()
                .push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

fn start_replay_logger() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        log::set_logger(&REPLAY_LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
}

fn unlock_replay_config(name: &str) -> (IndexerRunnerOptions, IndexerRunnerContexts) {
    let mut options = options();
    options.start_block = UNLOCK_FROM;
    options.checkpoint_identity.dao_code = format!("unlock-dao-{name}");
    options.checkpoint_identity.chain_id = 8453;
    options.checkpoint_identity.contract_set_id = format!("unlock-base-{name}");
    options.addresses.governor = UNLOCK_GOVERNOR.to_owned();
    options.addresses.timelock = Some(UNLOCK_TIMELOCK.to_owned());
    options.datalens_config.dao_contracts = Some(options.addresses.clone());
    options.datalens_config.chain.configured_name = "base".to_owned();
    options.datalens_config.chain.network_id = Some(8453);
    options.onchain_refresh_deferred_drain_enabled = false;
    set_block_range_limit(&mut options, (UNLOCK_TO - UNLOCK_FROM + 1) as u32);

    let mut contexts = contexts();
    let identity = &options.checkpoint_identity;
    let contracts = ChainContracts {
        governor: UNLOCK_GOVERNOR.to_owned(),
        governor_token: TOKEN.to_owned(),
        timelock: Some(UNLOCK_TIMELOCK.to_owned()),
    };
    contexts.vote.dao_code = identity.dao_code.clone();
    contexts.vote.contract_set_id = identity.contract_set_id.clone();
    contexts.vote.governor_address = UNLOCK_GOVERNOR.to_owned();
    contexts.vote.contracts = contracts.clone();
    let proposal = contexts.proposal.as_mut().unwrap();
    proposal.dao_code = identity.dao_code.clone();
    proposal.contract_set_id = identity.contract_set_id.clone();
    proposal.governor_address = UNLOCK_GOVERNOR.to_owned();
    proposal.contracts = contracts.clone();
    let timelock = contexts.timelock.as_mut().unwrap();
    timelock.dao_code = identity.dao_code.clone();
    timelock.contract_set_id = identity.contract_set_id.clone();
    timelock.governor_address = UNLOCK_GOVERNOR.to_owned();
    timelock.timelock_address = UNLOCK_TIMELOCK.to_owned();
    timelock.contracts = contracts;
    (options, contexts)
}

fn unlock_runner<S: IndexerRunnerStore>(
    rows: Vec<Value>,
    options: IndexerRunnerOptions,
    contexts: IndexerRunnerContexts,
    store: S,
    rpc: &ReplayRpc,
) -> IndexerRunner<ScriptedReader, S, DaoEventDecoder> {
    IndexerRunner::new(
        options,
        contexts,
        ScriptedReader { rows: vec![rows] },
        store,
        DaoEventDecoder,
    )
    .with_chain_tool(Box::new(
        EvmRpcChainTool::new(rpc.endpoint.clone(), Duration::from_millis(750)).unwrap(),
    ))
}

fn unlock_execution_rows() -> Vec<Value> {
    let mut rows = [269, 271, 273]
        .into_iter()
        .enumerate()
        .map(|(index, log_index)| {
            raw_log(
                UNLOCK_EXECUTION_BLOCK,
                0,
                log_index,
                UNLOCK_TIMELOCK,
                vec![CALL_EXECUTED, UNLOCK_OPERATION, &topic_uint(index as u64)],
                encode(&[address(TARGET), uint(0), Token::Bytes(vec![])]),
            )
        })
        .collect::<Vec<_>>();
    rows.push(raw_log(
        UNLOCK_EXECUTION_BLOCK,
        0,
        274,
        UNLOCK_GOVERNOR,
        vec![PROPOSAL_EXECUTED],
        encode(&[Token::Uint(
            U256::from_str_radix(UNLOCK_EXECUTED_PROPOSAL, 16).unwrap(),
        )]),
    ));
    for row in &mut rows {
        row["transaction_hash"] =
            json!("0x337adcefa522f9dfd8a4c9e558dbd35e2d5162521ddc4096716f7daaba6d966c");
        row["block_timestamp"] = json!(1_796_092_117);
    }
    rows
}

fn unlock_governor_rows() -> Vec<Value> {
    let proposal_id = Token::Uint(U256::from_str_radix(UNLOCK_QUEUED_PROPOSAL, 16).unwrap());
    vec![
        raw_log(
            UNLOCK_FROM as u64,
            0,
            1,
            UNLOCK_GOVERNOR,
            vec![VOTE_CAST, &topic_address(VOTER)],
            encode(&[
                proposal_id.clone(),
                uint(1),
                uint(77),
                Token::String(String::new()),
            ]),
        ),
        raw_log(
            UNLOCK_FROM as u64 + 1,
            0,
            1,
            UNLOCK_GOVERNOR,
            vec![PROPOSAL_QUEUED],
            encode(&[proposal_id, uint(1234)]),
        ),
    ]
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RpcFault {
    Revert,
    OuterRevert,
    Unavailable,
    MissingTrie,
    Timeout,
    BadAbi,
    OutOfGas,
    Unset,
}

struct ReplayRpc {
    endpoint: String,
    timelock_calls: Arc<Mutex<Vec<String>>>,
    direct_state_calls: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl ReplayRpc {
    async fn start(faults: Vec<(&'static str, RpcFault)>, force_direct: bool) -> Self {
        Self::start_with_failed_state_subcall(faults, force_direct, false).await
    }

    async fn start_with_failed_state_subcall(
        faults: Vec<(&'static str, RpcFault)>,
        force_direct: bool,
        failed_state_subcall: bool,
    ) -> Self {
        let direct_state_calls = Arc::new(AtomicUsize::new(0));
        let state_calls = Arc::clone(&direct_state_calls);
        let timelock_calls = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::clone(&timelock_calls);
        let faults = Arc::new(faults);
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<Value>| {
                let requests = Arc::clone(&requests);
                let state_calls = Arc::clone(&state_calls);
                let faults = Arc::clone(&faults);
                async move {
                    replay_rpc_response(
                        body,
                        &requests,
                        &state_calls,
                        &faults,
                        force_direct,
                        failed_state_subcall,
                    )
                    .await
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            endpoint,
            timelock_calls,
            direct_state_calls,
            server,
        }
    }
}

impl Drop for ReplayRpc {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn replay_rpc_response(
    body: Value,
    timelock_calls: &Mutex<Vec<String>>,
    state_calls: &AtomicUsize,
    faults: &[(&str, RpcFault)],
    force_direct: bool,
    failed_state_subcall: bool,
) -> (StatusCode, Json<Value>) {
    if body["method"] == "eth_getBlockByNumber" {
        return rpc_result(json!({"timestamp": "0x6b200000"}));
    }
    let data = body["params"][0]["data"].as_str().unwrap();
    let bytes = hex::decode(&data[2..]).unwrap();
    let fault_for = |call: &[u8]| {
        faults
            .iter()
            .find_map(|(signature, fault)| call.starts_with(&selector(signature)).then_some(*fault))
    };
    if bytes.starts_with(&selector("aggregate3((address,bool,bytes)[])")) {
        assert_eq!(body["params"][1], "safe");
        if force_direct {
            return rpc_result(json!("0x"));
        }
        let args = decode(
            &[ParamType::Array(Box::new(ParamType::Tuple(vec![
                ParamType::Address,
                ParamType::Bool,
                ParamType::Bytes,
            ])))],
            &bytes[4..],
        )
        .unwrap();
        let Token::Array(calls) = &args[0] else {
            panic!("expected aggregate3 call array")
        };
        let mut results = Vec::new();
        for call in calls {
            let Token::Tuple(call) = call else {
                panic!("expected aggregate3 tuple")
            };
            let Token::Bytes(data) = &call[2] else {
                panic!("expected aggregate3 calldata")
            };
            if fault_for(data) == Some(RpcFault::OuterRevert) {
                return rpc_error(StatusCode::OK, 3, "execution reverted");
            }
            let success = fault_for(data) != Some(RpcFault::Revert)
                && !(failed_state_subcall && data.starts_with(&selector(STATE)));
            results.push(Token::Tuple(vec![
                Token::Bool(success),
                Token::Bytes(if success {
                    replay_read_value(data)
                } else {
                    Vec::new()
                }),
            ]));
        }
        return rpc_result(json!(format!(
            "0x{}",
            hex::encode(encode(&[Token::Array(results)]))
        )));
    }

    if body["params"][0]["to"] == UNLOCK_TIMELOCK {
        assert_eq!(body["params"][1], "safe");
        timelock_calls.lock().unwrap().push(data.to_owned());
    }
    if bytes.starts_with(&selector(STATE)) {
        assert_eq!(body["params"][0]["to"], UNLOCK_GOVERNOR);
        assert_eq!(body["params"][1], "safe");
        state_calls.fetch_add(1, Ordering::Relaxed);
    }
    match fault_for(&bytes) {
        Some(RpcFault::Revert) => rpc_error(StatusCode::OK, 3, "execution reverted"),
        Some(RpcFault::Unavailable) => {
            rpc_error(StatusCode::SERVICE_UNAVAILABLE, 3, "execution reverted")
        }
        Some(RpcFault::MissingTrie) => rpc_error(StatusCode::OK, -32000, "missing trie node"),
        Some(RpcFault::Timeout) => {
            tokio::time::sleep(Duration::from_secs(3)).await;
            rpc_result(json!("0x"))
        }
        Some(RpcFault::BadAbi) => rpc_result(json!("0x01")),
        Some(RpcFault::OutOfGas) => rpc_error(StatusCode::OK, -32000, "out of gas"),
        Some(RpcFault::Unset) => rpc_result(json!(format!(
            "0x{}",
            hex::encode(encode(&[Token::Bool(false)]))
        ))),
        Some(RpcFault::OuterRevert) => panic!("expected outer Multicall"),
        None => rpc_result(json!(format!(
            "0x{}",
            hex::encode(replay_read_value(&bytes))
        ))),
    }
}

fn replay_read_value(data: &[u8]) -> Vec<u8> {
    let value = if data.starts_with(&selector(DONE)) {
        Token::Bool(true)
    } else if ["isOperationReady(bytes32)", "isOperationPending(bytes32)"]
        .iter()
        .any(|signature| data.starts_with(&selector(signature)))
    {
        Token::Bool(false)
    } else if data.starts_with(&selector(SNAPSHOT)) {
        uint(111)
    } else if data.starts_with(&selector(DEADLINE)) {
        uint(222)
    } else if data.starts_with(&selector(STATE))
        && data[4..] == hex::decode(UNLOCK_EXECUTED_PROPOSAL).unwrap()
    {
        uint(7)
    } else if data.starts_with(&selector(STATE)) {
        uint(5)
    } else {
        panic!("unexpected calldata {}", hex::encode(data));
    };
    encode(&[value])
}

fn selector(signature: &str) -> [u8; 4] {
    Keccak256::digest(signature)[..4].try_into().unwrap()
}

fn rpc_result(result: Value) -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({"jsonrpc": "2.0", "id": 1, "result": result})),
    )
}

fn rpc_error(status: StatusCode, code: i64, message: &str) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({"jsonrpc": "2.0", "id": 1, "error": {"code": code, "message": message}})),
    )
}
