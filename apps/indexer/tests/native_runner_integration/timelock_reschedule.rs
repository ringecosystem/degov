use degov_datalens_indexer::{PostgresIndexerRunnerStore, runtime::apply_schema_migrations};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_degraded_timelock_reschedule_persists_in_and_across_postgres_chunks()
-> Result<(), Box<dyn std::error::Error>> {
    let database_url = std::env::var("DEGOV_INDEXER_TEST_DATABASE_URL")?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await?;
    let schema = format!("timelock_reschedule_{}", std::process::id());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    sqlx::query(AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&pool)
        .await?;

    let result = async {
        apply_schema_migrations(&pool).await?;

        for (name, cancel_block, queue_block) in [
            ("same-chunk", UNLOCK_TO, UNLOCK_TO),
            ("separate-chunks", UNLOCK_TO - 1, UNLOCK_TO),
        ] {
            let rpc = ReplayRpc::start(vec![(DONE, RpcFault::Revert)], false).await;
            let (options, contexts) = unlock_replay_config(name);
            let dao = options.checkpoint_identity.dao_code.clone();
            let cancel_topic =
                format!("0x{}", hex::encode(Keccak256::digest("Cancelled(bytes32)")));
            let cancelled = raw_log(
                cancel_block as u64,
                0,
                5,
                UNLOCK_TIMELOCK,
                vec![&cancel_topic, UNLOCK_OPERATION],
                vec![],
            );
            let mut scheduled = call_scheduled_row();
            scheduled["block_number"] = json!(queue_block);
            scheduled["address"] = json!(UNLOCK_TIMELOCK);
            scheduled["log_index"] = json!(7);
            scheduled["topics"][1] = json!(UNLOCK_OPERATION);
            let mut earlier_schedule = scheduled.clone();
            earlier_schedule["block_number"] = json!(cancel_block - 1);
            earlier_schedule["log_index"] = json!(11);
            let mut setup = unlock_runner(
                vec![earlier_schedule],
                options.clone(),
                contexts.clone(),
                PostgresIndexerRunnerStore::new(pool.clone()),
                &rpc,
            );
            tokio::task::block_in_place(|| setup.run_to_target(cancel_block - 1))?;
            // Simulate the ready state recorded by a successful read of the earlier schedule.
            sqlx::query("UPDATE timelock_operation SET state = 'Ready' WHERE dao_code = $1")
                .bind(&dao)
                .execute(&pool)
                .await?;
            let mut runner = unlock_runner(
                vec![scheduled.clone(), cancelled.clone()],
                options.clone(),
                contexts.clone(),
                PostgresIndexerRunnerStore::new(pool.clone()),
                &rpc,
            );

            if cancel_block != queue_block {
                tokio::task::block_in_place(|| runner.run_to_target(cancel_block))?;
                let state: String =
                    sqlx::query_scalar("SELECT state FROM timelock_operation WHERE dao_code = $1")
                        .bind(&dao)
                        .fetch_one(&pool)
                        .await?;
                assert_eq!(state, "Cancelled");
                // Rows written by the previous upsert could retain their first log index.
                sqlx::query("UPDATE timelock_operation SET log_index = 11 WHERE dao_code = $1")
                    .bind(&dao)
                    .execute(&pool)
                    .await?;
            }

            tokio::task::block_in_place(|| runner.run_to_target(queue_block))?;
            assert_rescheduled(&pool, &dao, cancel_block, queue_block).await?;
            assert_degraded_metric(
                &options,
                "timelock_operation_state",
                if cancel_block == queue_block { 2 } else { 3 },
            )
            .await;

            // Replaying the older cancellation must preserve the newer schedule,
            // including the same-height case where only the log index orders them.
            if cancel_block == queue_block {
                // Older rows can have an initial log index even though newer
                // lifecycle hints in the same block establish the ordering.
                sqlx::query("UPDATE timelock_operation SET log_index = 1 WHERE dao_code = $1")
                    .bind(&dao)
                    .execute(&pool)
                    .await?;
            }
            sqlx::query("UPDATE degov_indexer_checkpoint SET next_block = $1 WHERE dao_code = $2")
                .bind(cancel_block)
                .bind(&dao)
                .execute(&pool)
                .await?;
            let mut replay = unlock_runner(
                vec![cancelled],
                options,
                contexts,
                PostgresIndexerRunnerStore::new(pool.clone()),
                &rpc,
            );
            tokio::task::block_in_place(|| replay.run_to_target(queue_block))?;
            assert_rescheduled(&pool, &dao, cancel_block, queue_block).await?;
        }
        Ok(())
    }
    .await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    result
}

async fn assert_rescheduled(
    pool: &sqlx::PgPool,
    dao: &str,
    cancel_block: i64,
    queue_block: i64,
) -> Result<(), sqlx::Error> {
    let row: (String, i64, i64, i32, bool) = sqlx::query_as(
        "SELECT state, queued_block_number::BIGINT, cancelled_block_number::BIGINT,
                log_index, ready_at IS NOT NULL
         FROM timelock_operation WHERE dao_code = $1 AND operation_id = $2",
    )
    .bind(dao)
    .bind(UNLOCK_OPERATION)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        row,
        ("Queued".to_owned(), queue_block, cancel_block, 7, true)
    );
    let checkpoint: i64 = sqlx::query_scalar(
        "SELECT processed_height::BIGINT FROM degov_indexer_checkpoint WHERE dao_code = $1",
    )
    .bind(dao)
    .fetch_one(pool)
    .await?;
    assert_eq!(checkpoint, queue_block);
    Ok(())
}

const CANCEL_HEIGHT: i64 = 10;
const RESCHEDULE_HEIGHT: i64 = 11;
const EXECUTION_HEIGHT: i64 = 12;

struct LifecycleReplay {
    name: &'static str,
    chunks: &'static [(i64, Option<RpcFault>)],
    expected_state: &'static str,
}

const LIFECYCLE_REPLAYS: &[LifecycleReplay] = &[
    LifecycleReplay {
        name: "reschedule-and-execute-reverted",
        chunks: &[(EXECUTION_HEIGHT, Some(RpcFault::Revert))],
        expected_state: "Done",
    },
    LifecycleReplay {
        name: "reschedule-and-execute-observed",
        chunks: &[(EXECUTION_HEIGHT, None)],
        expected_state: "Done",
    },
    LifecycleReplay {
        name: "reschedule-observes-done",
        chunks: &[(RESCHEDULE_HEIGHT, None)],
        expected_state: "Done",
    },
    LifecycleReplay {
        name: "reschedule-observes-unset",
        chunks: &[(RESCHEDULE_HEIGHT, Some(RpcFault::Unset))],
        expected_state: "Queued",
    },
    LifecycleReplay {
        name: "execute-in-later-chunk",
        chunks: &[
            (RESCHEDULE_HEIGHT, Some(RpcFault::Revert)),
            (EXECUTION_HEIGHT, Some(RpcFault::Revert)),
        ],
        expected_state: "Done",
    },
    LifecycleReplay {
        name: "execute-after-unset-observation",
        chunks: &[
            (RESCHEDULE_HEIGHT, Some(RpcFault::Unset)),
            (EXECUTION_HEIGHT, Some(RpcFault::Revert)),
        ],
        expected_state: "Done",
    },
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_timelock_reschedule_and_execution_replay_in_memory() {
    for case in LIFECYCLE_REPLAYS {
        let (options, contexts) = lifecycle_config(case.name);
        let store = CapturingStore::new(options.checkpoint_identity.clone(), CANCEL_HEIGHT);
        let (mut store, height) = replay_lifecycle(case, &options, &contexts, store)
            .await
            .unwrap();
        assert_eq!(
            operation_state(&store),
            case.expected_state,
            "{}",
            case.name
        );
        assert_eq!(store.checkpoint.processed_height, Some(height));

        store.checkpoint.next_block = CANCEL_HEIGHT;
        let store = replay_cancel(&options, &contexts, store, height)
            .await
            .unwrap();
        assert_eq!(
            operation_state(&store),
            case.expected_state,
            "{}",
            case.name
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_timelock_reschedule_and_execution_replay_in_postgres()
-> Result<(), Box<dyn std::error::Error>> {
    let database_url = std::env::var("DEGOV_INDEXER_TEST_DATABASE_URL")?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await?;
    let schema = format!("timelock_execution_{}", std::process::id());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    sqlx::query(AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&pool)
        .await?;

    let result = async {
        apply_schema_migrations(&pool).await?;
        for case in LIFECYCLE_REPLAYS {
            let (options, contexts) = lifecycle_config(case.name);
            let dao = &options.checkpoint_identity.dao_code;
            let store = PostgresIndexerRunnerStore::new(pool.clone());
            let (store, height) = replay_lifecycle(case, &options, &contexts, store).await?;
            assert_execution_state(&pool, dao, case.expected_state, height).await?;

            sqlx::query("UPDATE degov_indexer_checkpoint SET next_block = $1 WHERE dao_code = $2")
                .bind(CANCEL_HEIGHT)
                .bind(dao)
                .execute(&pool)
                .await?;
            replay_cancel(&options, &contexts, store, height).await?;
            assert_execution_state(&pool, dao, case.expected_state, height).await?;
        }
        Ok(())
    }
    .await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    result
}

fn lifecycle_config(name: &str) -> (IndexerRunnerOptions, IndexerRunnerContexts) {
    let (mut options, contexts) = unlock_replay_config(name);
    options.start_block = CANCEL_HEIGHT;
    (options, contexts)
}

async fn replay_lifecycle<S: IndexerRunnerStore + Clone>(
    case: &LifecycleReplay,
    options: &IndexerRunnerOptions,
    contexts: &IndexerRunnerContexts,
    store: S,
) -> Result<(S, i64), degov_datalens_indexer::runner::IndexerRunnerError> {
    let mut store = replay_cancel(options, contexts, store, CANCEL_HEIGHT).await?;
    let mut scheduled = call_scheduled_row();
    scheduled["block_number"] = json!(RESCHEDULE_HEIGHT);
    scheduled["address"] = json!(UNLOCK_TIMELOCK);
    scheduled["topics"][1] = json!(UNLOCK_OPERATION);
    let mut executed = call_executed_row();
    executed["block_number"] = json!(EXECUTION_HEIGHT);
    executed["address"] = json!(UNLOCK_TIMELOCK);
    executed["topics"][1] = json!(UNLOCK_OPERATION);
    let mut last_height = CANCEL_HEIGHT;
    for &(height, fault) in case.chunks {
        let rpc = ReplayRpc::start(
            fault.map(|fault| (DONE, fault)).into_iter().collect(),
            false,
        )
        .await;
        let mut runner = unlock_runner(
            vec![scheduled.clone(), executed.clone()],
            options.clone(),
            contexts.clone(),
            store,
            &rpc,
        );
        let report = tokio::task::block_in_place(|| runner.run_to_target(height))?;
        assert_eq!(report.chunks_processed, 1, "{}", case.name);
        store = runner.store().clone();
        last_height = height;
    }
    Ok((store, last_height))
}

async fn replay_cancel<S: IndexerRunnerStore + Clone>(
    options: &IndexerRunnerOptions,
    contexts: &IndexerRunnerContexts,
    store: S,
    target: i64,
) -> Result<S, degov_datalens_indexer::runner::IndexerRunnerError> {
    let rpc = ReplayRpc::start(vec![(DONE, RpcFault::Revert)], false).await;
    let topic = format!("0x{}", hex::encode(Keccak256::digest("Cancelled(bytes32)")));
    let cancelled = raw_log(
        CANCEL_HEIGHT as u64,
        0,
        5,
        UNLOCK_TIMELOCK,
        vec![&topic, UNLOCK_OPERATION],
        vec![],
    );
    let mut runner = unlock_runner(
        vec![cancelled],
        options.clone(),
        contexts.clone(),
        store,
        &rpc,
    );
    let report = tokio::task::block_in_place(|| runner.run_to_target(target))?;
    assert_eq!(report.chunks_processed, 1);
    Ok(runner.store().clone())
}

fn operation_state(store: &CapturingStore) -> &str {
    let operations = store.timelock_repository.timelock_operations();
    assert_eq!(operations.len(), 1);
    &operations.values().next().unwrap().state
}

async fn assert_execution_state(
    pool: &sqlx::PgPool,
    dao: &str,
    expected_state: &str,
    height: i64,
) -> Result<(), sqlx::Error> {
    let operation: (String, i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT state, queued_block_number::BIGINT, cancelled_block_number::BIGINT,
                executed_block_number::BIGINT
         FROM timelock_operation WHERE dao_code = $1 AND operation_id = $2",
    )
    .bind(dao)
    .bind(UNLOCK_OPERATION)
    .fetch_one(pool)
    .await?;
    assert_eq!(operation.0, expected_state, "{dao}");
    assert_eq!(operation.1, RESCHEDULE_HEIGHT);
    assert_eq!(operation.2, CANCEL_HEIGHT);
    assert_eq!(
        operation.3,
        (height == EXECUTION_HEIGHT).then_some(EXECUTION_HEIGHT)
    );
    let checkpoint: i64 = sqlx::query_scalar(
        "SELECT processed_height::BIGINT FROM degov_indexer_checkpoint WHERE dao_code = $1",
    )
    .bind(dao)
    .fetch_one(pool)
    .await?;
    assert_eq!(checkpoint, height);
    Ok(())
}
