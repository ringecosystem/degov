use std::{
    collections::BTreeMap,
    env,
    error::Error,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use degov_datalens_indexer::{
    BatchReadPlanConfig, BlockReadMode, ChainReadExecutionReport, ChainReadFailure,
    ChainReadFailureKind, ChainReadMethod, ChainReadMetrics, ChainReadPlan, ChainReadResult,
    ChainReadValue, ChainTool, EvmRpcChainTool, LivePowerOverlayReader,
    MultiChainToolOnchainRefreshReader, OnchainRefreshReadValue, OnchainRefreshReader,
    OnchainRefreshReaderError, OnchainRefreshRunReport, OnchainRefreshTask,
    OnchainRefreshTaskScope, OnchainRefreshTickClock, OnchainRefreshTickConfig,
    OnchainRefreshTickRunner, OnchainRefreshTickScheduler, OnchainRefreshTickSkipReason,
    OnchainRefreshWorker, OnchainRefreshWorkerConfig, PartialChainReadFailureReport,
    PostgresProvisionalPowerOverlayStore, ProvisionalContributorPowerOverlayWrite,
    ProvisionalDelegatePowerOverlayRelation, ProvisionalDelegatePowerOverlayWrite,
    ProvisionalPowerOverlayScope, ProvisionalPowerOverlayStore, delegate_profile_scope_lock_key,
    refresh_live_power_overlays,
    runtime::{
        DelegateProfileBackfillOptions, DelegateProfileBackfillSelection, DelegateProfileScope,
        apply_migrations, repair_delegate_profiles_with_pool,
        worker::{OnchainRefreshWorkerBatchScope, OnchainRefreshWorkerScopeSchedule},
    },
};
use sqlx::{AssertSqlSafe, PgPool, Row, postgres::PgPoolOptions};
use tokio::sync::{Mutex, MutexGuard};

static SCHEMA_COUNTER: AtomicU64 = AtomicU64::new(0);
static DATABASE_TEST_LOCK: Mutex<()> = Mutex::const_new(());

#[test]
fn test_onchain_refresh_tick_skips_when_disabled() {
    let mut runner = ScriptedTickRunner::new([OnchainRefreshRunReport {
        claimed: 1,
        completed: 1,
        failed: 0,
        ..OnchainRefreshRunReport::default()
    }]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: false,
            max_tasks_per_tick: 10,
            max_tasks_per_run: 10,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 0,
        },
        FakeTickClock::default(),
    );

    let report = scheduler.run_tick(100, &mut runner).expect("tick runs");

    assert_eq!(report.processed, 0);
    assert_eq!(report.skipped, Some(OnchainRefreshTickSkipReason::Disabled));
    assert_eq!(runner.calls, Vec::<usize>::new());
}

#[test]
fn test_onchain_refresh_tick_reports_empty_queue() {
    let mut runner = ScriptedTickRunner::new([OnchainRefreshRunReport::default()]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 10,
            max_tasks_per_run: 10,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 0,
        },
        FakeTickClock::default(),
    );

    let report = scheduler.run_tick(100, &mut runner).expect("tick runs");

    assert_eq!(report.processed, 0);
    assert_eq!(
        report.skipped,
        Some(OnchainRefreshTickSkipReason::EmptyQueue)
    );
    assert_eq!(runner.calls, vec![10]);
}

#[test]
fn test_onchain_refresh_tick_skips_when_per_run_budget_is_zero() {
    let mut runner = ScriptedTickRunner::new([OnchainRefreshRunReport {
        claimed: 1,
        completed: 1,
        failed: 0,
        ..OnchainRefreshRunReport::default()
    }]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 10,
            max_tasks_per_run: 0,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 0,
        },
        FakeTickClock::default(),
    );

    let report = scheduler.run_tick(100, &mut runner).expect("tick runs");

    assert_eq!(report.processed, 0);
    assert_eq!(
        report.skipped,
        Some(OnchainRefreshTickSkipReason::TaskBudgetZero)
    );
    assert_eq!(runner.calls, Vec::<usize>::new());
}

#[test]
fn test_onchain_refresh_tick_empty_queue_does_not_advance_schedule() {
    let mut empty_runner = ScriptedTickRunner::new([OnchainRefreshRunReport::default()]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 10,
            max_tasks_per_run: 10,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 10,
        },
        FakeTickClock::default(),
    );

    let empty_report = scheduler
        .run_tick(100, &mut empty_runner)
        .expect("empty tick runs");

    assert_eq!(
        empty_report.skipped,
        Some(OnchainRefreshTickSkipReason::EmptyQueue)
    );

    let mut task_runner = ScriptedTickRunner::new([OnchainRefreshRunReport {
        claimed: 1,
        completed: 1,
        failed: 0,
        ..OnchainRefreshRunReport::default()
    }]);
    let task_report = scheduler
        .run_tick(101, &mut task_runner)
        .expect("next tick is not delayed by empty queue");

    assert_eq!(task_report.processed, 1);
    assert_eq!(task_report.skipped, None);
    assert_eq!(task_runner.calls, vec![10, 9]);
}

#[test]
fn test_onchain_refresh_tick_claims_remaining_task_budget_per_call() {
    let mut runner = ScriptedTickRunner::new([
        OnchainRefreshRunReport {
            claimed: 2,
            completed: 2,
            failed: 0,
            ..OnchainRefreshRunReport::default()
        },
        OnchainRefreshRunReport {
            claimed: 1,
            completed: 1,
            failed: 0,
            ..OnchainRefreshRunReport::default()
        },
    ]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 3,
            max_tasks_per_run: 3,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 0,
        },
        FakeTickClock::default(),
    );

    let report = scheduler.run_tick(100, &mut runner).expect("tick runs");

    assert_eq!(report.processed, 3);
    assert!(report.task_budget_hit);
    assert!(!report.duration_budget_hit);
    assert_eq!(runner.calls, vec![3, 1]);
}

#[test]
fn test_onchain_refresh_tick_aggregates_outcome_buckets() {
    let mut runner = ScriptedTickRunner::new([OnchainRefreshRunReport {
        claimed: 3,
        completed: 1,
        failed: 2,
        skipped_tasks: 1,
        rpc_error_failures: 1,
        validation_failures: 1,
        db_update_failures: 0,
        cache_hits: 2,
        debounced_tasks: 1,
        ..OnchainRefreshRunReport::default()
    }]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 3,
            max_tasks_per_run: 3,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 0,
        },
        FakeTickClock::default(),
    );

    let report = scheduler.run_tick(100, &mut runner).expect("tick runs");

    assert_eq!(report.claimed, 3);
    assert_eq!(report.completed, 1);
    assert_eq!(report.failed, 2);
    assert_eq!(report.skipped_tasks, 1);
    assert_eq!(report.rpc_error_failures, 1);
    assert_eq!(report.validation_failures, 1);
    assert_eq!(report.db_update_failures, 0);
    assert_eq!(report.cache_hits, 2);
    assert_eq!(report.debounced_tasks, 1);
}

#[test]
fn test_onchain_refresh_tick_stops_at_duration_budget_between_single_task_claims() {
    let mut runner = ScriptedTickRunner::new([
        OnchainRefreshRunReport {
            claimed: 1,
            completed: 1,
            failed: 0,
            ..OnchainRefreshRunReport::default()
        },
        OnchainRefreshRunReport {
            claimed: 1,
            completed: 1,
            failed: 0,
            ..OnchainRefreshRunReport::default()
        },
    ]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 10,
            max_tasks_per_run: 10,
            max_duration_per_tick: Duration::from_millis(5),
            min_blocks_between_ticks: 0,
        },
        FakeTickClock::with_step(Duration::from_millis(10)),
    );

    let report = scheduler.run_tick(100, &mut runner).expect("tick runs");

    assert_eq!(report.processed, 1);
    assert!(!report.task_budget_hit);
    assert!(report.duration_budget_hit);
    assert_eq!(runner.calls, vec![10]);
}

#[test]
fn test_onchain_refresh_tick_caps_each_runner_call_below_total_task_budget() {
    let mut runner = ScriptedTickRunner::new([
        OnchainRefreshRunReport {
            claimed: 10,
            completed: 10,
            failed: 0,
            ..OnchainRefreshRunReport::default()
        },
        OnchainRefreshRunReport {
            claimed: 10,
            completed: 10,
            failed: 0,
            ..OnchainRefreshRunReport::default()
        },
    ]);
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 1000,
            max_tasks_per_run: 10,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 0,
        },
        FakeTickClock::with_step(Duration::from_millis(60)),
    );

    let report = scheduler.run_tick(100, &mut runner).expect("tick runs");

    assert_eq!(report.processed, 20);
    assert!(report.duration_budget_hit);
    assert!(!report.task_budget_hit);
    assert_eq!(runner.calls, vec![10, 10]);
}

#[test]
fn test_onchain_refresh_tick_failure_does_not_advance_schedule() {
    let mut runner = FailingTickRunner::default();
    let mut scheduler = OnchainRefreshTickScheduler::new(
        OnchainRefreshTickConfig {
            enabled: true,
            max_tasks_per_tick: 10,
            max_tasks_per_run: 10,
            max_duration_per_tick: Duration::from_millis(100),
            min_blocks_between_ticks: 10,
        },
        FakeTickClock::default(),
    );

    let error = scheduler
        .run_tick(100, &mut runner)
        .expect_err("tick failure propagates");
    assert_eq!(error, "mock tick failure");

    let mut retry_runner = ScriptedTickRunner::new([OnchainRefreshRunReport::default()]);
    let report = scheduler
        .run_tick(101, &mut retry_runner)
        .expect("tick retries before min block interval after failure");

    assert_eq!(
        report.skipped,
        Some(OnchainRefreshTickSkipReason::EmptyQueue)
    );
    assert_eq!(retry_runner.calls, vec![10]);
}

#[test]
fn test_onchain_refresh_worker_scope_schedule_uses_global_default_empty_stop() {
    let mut schedule = OnchainRefreshWorkerScopeSchedule::new(Vec::new());

    assert_eq!(
        schedule.next_batch_scope(),
        OnchainRefreshWorkerBatchScope::Global
    );
    assert!(!schedule.observe_batch_claimed(0));
}

#[test]
fn test_onchain_refresh_worker_scope_schedule_round_robins_scopes_until_empty_cycle() {
    let scopes = vec![
        OnchainRefreshTaskScope {
            chain_id: 1,
            contract_set_id: "contract-set-a".to_owned(),
            dao_code: "dao-a".to_owned(),
        },
        OnchainRefreshTaskScope {
            chain_id: 1135,
            contract_set_id: "contract-set-b".to_owned(),
            dao_code: "dao-b".to_owned(),
        },
    ];
    let mut schedule = OnchainRefreshWorkerScopeSchedule::new(scopes.clone());

    assert_eq!(
        schedule.next_batch_scope(),
        OnchainRefreshWorkerBatchScope::Scoped(scopes[0].clone())
    );
    assert!(schedule.observe_batch_claimed(0));
    assert_eq!(
        schedule.next_batch_scope(),
        OnchainRefreshWorkerBatchScope::Scoped(scopes[1].clone())
    );
    assert!(!schedule.observe_batch_claimed(0));

    assert_eq!(
        schedule.next_batch_scope(),
        OnchainRefreshWorkerBatchScope::Scoped(scopes[0].clone())
    );
    assert!(schedule.observe_batch_claimed(0));
    assert_eq!(
        schedule.next_batch_scope(),
        OnchainRefreshWorkerBatchScope::Scoped(scopes[1].clone())
    );
    assert!(!schedule.observe_batch_claimed(0));

    assert_eq!(
        schedule.next_batch_scope(),
        OnchainRefreshWorkerBatchScope::Scoped(scopes[0].clone())
    );
    assert!(schedule.observe_batch_claimed(1));
    assert_eq!(
        schedule.next_batch_scope(),
        OnchainRefreshWorkerBatchScope::Scoped(scopes[1].clone())
    );
    assert!(schedule.observe_batch_claimed(0));
}

#[tokio::test]
async fn test_evm_rpc_chain_tool_can_be_created_inside_tokio_runtime() {
    EvmRpcChainTool::new("http://127.0.0.1:1".to_owned(), Duration::from_millis(100))
        .expect("chain tool construction is runtime safe");
}

struct TestDatabase {
    _guard: MutexGuard<'static, ()>,
    pool: PgPool,
    schema: String,
    database_url: String,
}

impl TestDatabase {
    async fn connect() -> Result<Self, Box<dyn Error>> {
        let guard = DATABASE_TEST_LOCK.lock().await;
        let database_url = env::var("DEGOV_INDEXER_TEST_DATABASE_URL")
            .map_err(|_| "DEGOV_INDEXER_TEST_DATABASE_URL is required")?;
        let setup_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&database_url)
            .await?;
        let schema = unique_schema_name();

        sqlx::query("DROP SCHEMA IF EXISTS squid_processor CASCADE")
            .execute(&setup_pool)
            .await?;
        sqlx::query(AssertSqlSafe(format!(r#"CREATE SCHEMA "{schema}""#)))
            .execute(&setup_pool)
            .await?;
        setup_pool.close().await;

        let database_url = database_url_with_search_path(&database_url, &schema);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&database_url)
            .await?;
        apply_migrations(&pool).await?;

        Ok(Self {
            _guard: guard,
            pool,
            schema,
            database_url,
        })
    }

    async fn cleanup(&self) -> Result<(), sqlx::Error> {
        sqlx::query("DROP SCHEMA IF EXISTS squid_processor CASCADE")
            .execute(&self.pool)
            .await?;
        sqlx::query(AssertSqlSafe(format!(
            r#"DROP SCHEMA IF EXISTS "{}" CASCADE"#,
            self.schema
        )))
        .execute(&self.pool)
        .await?;

        Ok(())
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let pool = self.pool.clone();
        let schema = self.schema.clone();

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            tokio::task::block_in_place(|| {
                handle.block_on(async move {
                    let _ = sqlx::query("DROP SCHEMA IF EXISTS squid_processor CASCADE")
                        .execute(&pool)
                        .await;
                    let _ = sqlx::query(AssertSqlSafe(format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#)))
                        .execute(&pool)
                        .await;
                });
            });
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_updates_contributors_tasks_and_metrics()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "3", Some("4")).await?;
    seed_contributor(
        &database.pool,
        "0x0000000000000000000000000000000000000003",
        "0",
        Some("0"),
    )
    .await?;
    seed_data_metric_with_scope(&database.pool, "demo-dao", "7", 7, 7).await?;
    sqlx::query("UPDATE data_metric SET delegate_profiles_count = 5 WHERE dao_code = 'demo-dao'")
        .execute(&database.pool)
        .await?;
    seed_final_delegate_with_scope(
        &database.pool,
        "demo-dao",
        "demo-dao",
        46,
        ACCOUNT_ONE,
        ACCOUNT_TWO,
        "3",
    )
    .await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "task-two",
        ACCOUNT_TWO,
        "failed",
        1,
        false,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([
        (
            "task-one",
            OnchainRefreshReadValue {
                task_id: "task-one".to_owned(),
                balance: Some("17".to_owned()),
                power: Some("11".to_owned()),
                checkpoint_balance: Some("17".to_owned()),
                checkpoint_power: Some("11".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        ),
        (
            "task-two",
            OnchainRefreshReadValue {
                task_id: "task-two".to_owned(),
                balance: None,
                power: Some("5".to_owned()),
                checkpoint_power: Some("5".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        ),
    ]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 2);
    assert_eq!(report.completed, 2);
    assert_eq!(report.failed, 0);
    assert_eq!(report.unique_accounts, 2);
    assert_eq!(report.apply_chunks, 2);
    assert_eq!(report.apply_batch_size, 1);
    assert_eq!(report.data_metric_refreshes, 0);
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_ONE).await?,
        ("11".to_owned(), Some("17".to_owned()))
    );
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_TWO).await?,
        ("5".to_owned(), None)
    );
    assert_completed_task(&database.pool, "task-one", 1).await?;
    assert_completed_task(&database.pool, "task-two", 2).await?;
    assert_data_metric_counts(&database.pool, "7", 7, 7, 7, 7).await?;
    let delegate_profiles_count: Option<i32> = sqlx::query_scalar(
        "SELECT delegate_profiles_count FROM data_metric WHERE dao_code = 'demo-dao'",
    )
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(delegate_profiles_count, Some(5));
    assert_table_count(&database.pool, "onchain_refresh_data_metric_task", 1).await?;
    assert_power_checkpoint(&database.pool, ACCOUNT_ONE, "3", "11", "8").await?;
    assert_power_checkpoint(&database.pool, ACCOUNT_TWO, "0", "5", "5").await?;
    assert_balance_checkpoint(&database.pool, ACCOUNT_ONE, "4", "17", "13").await?;
    assert_table_count(&database.pool, "token_balance_checkpoint", 1).await?;
    assert_contributor_overlay(&database.pool, ACCOUNT_ONE, "11").await?;
    assert_contributor_overlay(&database.pool, ACCOUNT_TWO, "5").await?;
    assert_delegate_overlay_with_scope(&database.pool, "demo-dao", ACCOUNT_ONE, ACCOUNT_TWO, "17")
        .await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_does_not_emit_live_delegate_without_durable_relation()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;
    let reader = MockOnchainRefreshReader::new([(
        "task-one",
        OnchainRefreshReadValue {
            task_id: "task-one".to_owned(),
            balance: Some("17".to_owned()),
            power: Some("11".to_owned()),
            ..OnchainRefreshReadValue::default()
        },
    )]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.completed, 1, "{report:?}");
    assert_table_count(
        &database.pool,
        "degov_provisional_delegate_power_overlay",
        0,
    )
    .await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_drains_data_metric_refresh_on_empty_work()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_data_metric(&database.pool, "7").await?;
    seed_data_metric_refresh_task(&database.pool).await?;

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::from_values(BTreeMap::new()),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 0);
    assert_eq!(report.completed, 0);
    assert_eq!(report.data_metric_refreshes, 1);
    assert_table_count(&database.pool, "onchain_refresh_data_metric_task", 0).await?;
    assert_data_metric_counts(&database.pool, "0", 0, 0, 0, 7).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_waits_for_quiet_data_metric_refresh_task()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_data_metric(&database.pool, "7").await?;
    seed_recent_data_metric_refresh_task(&database.pool).await?;

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::from_values(BTreeMap::new()),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 0);
    assert_eq!(report.completed, 0);
    assert_eq!(report.data_metric_refreshes, 0);
    assert_table_count(&database.pool, "onchain_refresh_data_metric_task", 1).await?;
    assert_data_metric_counts(&database.pool, "7", 1, 1, 1, 7).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_data_metric_refresh_waits_for_backfill_scope_lock_and_publishes_exact_metric()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_data_metric_with_scope(&database.pool, "scope-v1", "0", 0, 0).await?;
    sqlx::query("UPDATE data_metric SET delegate_profiles_count = 1")
        .execute(&database.pool)
        .await?;
    sqlx::query(
        "INSERT INTO delegate_profile (chain_id, dao_code, governor_address, delegate)
         VALUES (46, 'demo-dao', $1, $2)",
    )
    .bind(GOVERNOR)
    .bind(ACCOUNT_TWO)
    .execute(&database.pool)
    .await?;
    seed_data_metric_refresh_task_with_scope(&database.pool, "scope-v2").await?;

    let mut backfill_transaction = database.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(delegate_profile_scope_lock_key(46, "demo-dao", GOVERNOR))
        .execute(&mut *backfill_transaction)
        .await?;
    let worker_pool = named_test_pool(&database.database_url, "refresh-after-backfill").await?;
    let worker = test_data_metric_refresh_worker(worker_pool);
    let worker_future = worker.run_once();
    tokio::pin!(worker_future);

    tokio::select! {
        result = &mut worker_future => {
            result?;
            return Err("refresh completed while backfill owned the logical scope lock".into());
        }
        result = wait_for_advisory_lock(&database.pool, "refresh-after-backfill") => result?,
    }
    backfill_transaction.commit().await?;
    let report = worker_future.await?;

    assert_eq!(report.data_metric_refreshes, 1);
    assert_eq!(
        delegate_profile_metric_counts(&database.pool).await?,
        vec![Some(1), Some(1)]
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_backfill_waits_for_data_metric_refresh_scope_lock_and_repairs_new_replica()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_data_metric_with_scope(&database.pool, "scope-v1", "0", 0, 0).await?;
    seed_final_delegate_with_scope(
        &database.pool,
        "scope-v1",
        "demo-dao",
        46,
        ACCOUNT_ONE,
        ACCOUNT_TWO,
        "1",
    )
    .await?;
    seed_data_metric_refresh_task_with_scope(&database.pool, "scope-v2").await?;

    const INSERT_GATE: i64 = 920_002;
    sqlx::query(
        "CREATE FUNCTION wait_before_refresh_metric_insert() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.contract_set_id = 'scope-v2' THEN
             PERFORM pg_advisory_xact_lock(920002);
           END IF;
           RETURN NEW;
         END
         $$",
    )
    .execute(&database.pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER wait_before_refresh_metric_insert
         BEFORE INSERT ON data_metric
         FOR EACH ROW EXECUTE FUNCTION wait_before_refresh_metric_insert()",
    )
    .execute(&database.pool)
    .await?;
    let mut gate_transaction = database.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(INSERT_GATE)
        .execute(&mut *gate_transaction)
        .await?;

    let worker_pool = named_test_pool(&database.database_url, "refresh-before-backfill").await?;
    let worker = test_data_metric_refresh_worker(worker_pool);
    let worker_future = worker.run_once();
    tokio::pin!(worker_future);
    tokio::select! {
        result = &mut worker_future => {
            result?;
            return Err("refresh completed before reaching the insert gate".into());
        }
        result = wait_for_advisory_lock(&database.pool, "refresh-before-backfill") => result?,
    }
    let repair_pool = named_test_pool(&database.database_url, "backfill-after-refresh").await?;
    let repair_future = async move {
        repair_delegate_profiles_with_pool(
            &repair_pool,
            DelegateProfileBackfillOptions {
                selection: DelegateProfileBackfillSelection::Scope(DelegateProfileScope::new(
                    46, "demo-dao", GOVERNOR,
                )?),
                dry_run: false,
                max_scopes: None,
            },
        )
        .await
    };
    tokio::pin!(repair_future);

    tokio::select! {
        result = &mut repair_future => {
            result?;
            return Err("backfill completed while refresh owned the logical scope lock".into());
        }
        result = wait_for_advisory_lock(&database.pool, "backfill-after-refresh") => result?,
    }
    gate_transaction.commit().await?;
    let (worker_report, backfill_report) = tokio::join!(&mut worker_future, &mut repair_future);
    let worker_report = worker_report?;
    let backfill_report = backfill_report?;

    assert_eq!(worker_report.data_metric_refreshes, 1);
    assert_eq!(backfill_report.metric_rows_updated, 2);
    assert_eq!(
        delegate_profile_metric_counts(&database.pool).await?,
        vec![Some(1), Some(1)]
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_reconciles_current_delegate_relation_power_from_balance()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "3", Some("4")).await?;
    seed_data_metric(&database.pool, "3").await?;
    seed_final_delegate_with_scope(
        &database.pool,
        "demo-dao",
        "demo-dao",
        46,
        ACCOUNT_ONE,
        ACCOUNT_TWO,
        "64",
    )
    .await?;
    seed_final_delegate_mapping(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "64").await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([(
        "task-one",
        OnchainRefreshReadValue {
            task_id: "task-one".to_owned(),
            balance: Some("32".to_owned()),
            power: Some("0".to_owned()),
            ..OnchainRefreshReadValue::default()
        },
    )]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    if report.failed > 0 {
        panic!(
            "task failed: {:?}",
            task_error(&database.pool, "task-one").await?
        );
    }
    assert_eq!(report.completed, 1, "{report:?}");
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_ONE).await?,
        ("0".to_owned(), Some("32".to_owned()))
    );
    assert_final_delegate(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "32").await?;
    assert_final_delegate_mapping(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "32").await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_preserves_effective_delegate_count_for_positive_power_refresh()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "3", Some("4")).await?;
    seed_contributor(&database.pool, ACCOUNT_TWO, "0", Some("0")).await?;
    set_contributor_delegate_counts(&database.pool, ACCOUNT_TWO, 2, 2).await?;
    seed_data_metric(&database.pool, "3").await?;
    seed_final_delegate_with_scope(
        &database.pool,
        "demo-dao",
        "demo-dao",
        46,
        ACCOUNT_ONE,
        ACCOUNT_TWO,
        "64",
    )
    .await?;
    seed_final_delegate_with_scope(
        &database.pool,
        "demo-dao",
        "demo-dao",
        46,
        ACCOUNT_THREE,
        ACCOUNT_TWO,
        "5",
    )
    .await?;
    seed_final_delegate_mapping(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "64").await?;
    seed_final_delegate_mapping(&database.pool, ACCOUNT_THREE, ACCOUNT_TWO, "5").await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([(
        "task-one",
        OnchainRefreshReadValue {
            task_id: "task-one".to_owned(),
            balance: Some("32".to_owned()),
            power: Some("0".to_owned()),
            ..OnchainRefreshReadValue::default()
        },
    )]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    if report.failed > 0 {
        panic!(
            "task failed: {:?}",
            task_error(&database.pool, "task-one").await?
        );
    }
    assert_eq!(report.completed, 1, "{report:?}");
    assert_final_delegate(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "32").await?;
    assert_final_delegate_mapping(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "32").await?;
    assert_contributor_delegate_counts(&database.pool, ACCOUNT_TWO, 2, 2).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_zeros_current_delegate_relation_power_from_zero_balance()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "7", Some("77")).await?;
    seed_contributor(&database.pool, ACCOUNT_TWO, "0", Some("0")).await?;
    set_contributor_delegate_counts(&database.pool, ACCOUNT_TWO, 1, 1).await?;
    seed_data_metric(&database.pool, "7").await?;
    seed_final_delegate_with_scope(
        &database.pool,
        "demo-dao",
        "demo-dao",
        46,
        ACCOUNT_ONE,
        ACCOUNT_TWO,
        "77",
    )
    .await?;
    seed_final_delegate_mapping(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "77").await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([(
        "task-one",
        OnchainRefreshReadValue {
            task_id: "task-one".to_owned(),
            balance: Some("0".to_owned()),
            power: Some("0".to_owned()),
            ..OnchainRefreshReadValue::default()
        },
    )]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    if report.failed > 0 {
        panic!(
            "task failed: {:?}",
            task_error(&database.pool, "task-one").await?
        );
    }
    assert_eq!(report.completed, 1, "{report:?}");
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_ONE).await?,
        ("0".to_owned(), Some("0".to_owned()))
    );
    assert_final_delegate(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "0").await?;
    assert_final_delegate_mapping(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "0").await?;
    assert_contributor_delegate_counts(&database.pool, ACCOUNT_TWO, 1, 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_uses_current_votes_checkpoint_source()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        false,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([(
        "task-one",
        OnchainRefreshReadValue {
            task_id: "task-one".to_owned(),
            balance: None,
            power: Some("11".to_owned()),
            checkpoint_power: Some("11".to_owned()),
            ..OnchainRefreshReadValue::default()
        },
    )]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    )
    .with_current_power_method(ChainReadMethod::CurrentVotes);

    let report = worker.run_once().await?;

    assert_eq!(report.completed, 1);
    assert_power_checkpoint_source(&database.pool, ACCOUNT_ONE, "getCurrentVotes").await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_marks_claimed_tasks_failed_when_reader_fails()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "3", Some("4")).await?;
    seed_data_metric(&database.pool, "7").await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        FailingOnchainRefreshReader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 0);
    assert_eq!(report.failed, 1);
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_ONE).await?,
        ("3".to_owned(), Some("4".to_owned()))
    );
    let row = sqlx::query(
        "SELECT
            status,
            attempts,
            error,
            locked_at::TEXT AS locked_at,
            locked_by,
            processed_at::TEXT AS processed_at,
            next_run_at::TEXT AS next_run_at
         FROM onchain_refresh_task
         WHERE id = $1",
    )
    .bind("task-one")
    .fetch_one(&database.pool)
    .await?;

    assert_eq!(row.get::<String, _>("status"), "failed");
    assert_eq!(row.get::<i32, _>("attempts"), 1);
    assert!(
        row.get::<Option<String>, _>("error")
            .expect("error")
            .contains("mock reader failed")
    );
    assert_eq!(row.get::<Option<String>, _>("locked_at"), None);
    assert_eq!(row.get::<Option<String>, _>("locked_by"), None);
    assert_eq!(row.get::<Option<String>, _>("processed_at"), None);
    assert!(row.get::<String, _>("next_run_at").parse::<i64>()? > 0);
    assert_data_metric(&database.pool, "7", 1, 7).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_scoped_run_claims_only_matching_contract_set()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task_with_contract_set(
        &database.pool,
        "ens-task",
        SCOPE_ONE,
        1,
        "ens-dao",
        GOVERNOR,
        TOKEN,
        ACCOUNT_ONE,
        "pending",
        0,
        false,
        true,
    )
    .await?;
    seed_task_with_contract_set(
        &database.pool,
        "lisk-task",
        SCOPE_TWO,
        1135,
        "lisk-dao",
        GOVERNOR_TWO,
        TOKEN_TWO,
        ACCOUNT_TWO,
        "pending",
        0,
        false,
        true,
    )
    .await?;

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([(
            "lisk-task",
            OnchainRefreshReadValue {
                task_id: "lisk-task".to_owned(),
                balance: None,
                power: Some("13".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        )]),
    );

    let report = worker
        .run_once_with_batch_size_for_scope(
            10,
            &OnchainRefreshTaskScope {
                chain_id: 1135,
                contract_set_id: SCOPE_TWO.to_owned(),
                dao_code: "lisk-dao".to_owned(),
            },
        )
        .await?;

    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 1);
    assert_task_status(&database.pool, "lisk-task", "completed", 1).await?;
    assert_task_status(&database.pool, "ens-task", "pending", 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_failed_task_uses_attempt_backoff() -> Result<(), Box<dyn Error>>
{
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        2,
        false,
        true,
    )
    .await?;
    let before = unix_time_millis_for_test();
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 5,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        FailingOnchainRefreshReader,
    );

    let report = worker.run_once().await?;
    let after = unix_time_millis_for_test();

    assert_eq!(report.claimed, 1);
    assert_eq!(report.failed, 1);
    let row = sqlx::query(
        "SELECT status, attempts, next_run_at::TEXT AS next_run_at
         FROM onchain_refresh_task
         WHERE id = 'task-one'",
    )
    .fetch_one(&database.pool)
    .await?;
    let next_run_at = row.get::<String, _>("next_run_at").parse::<i64>()?;
    assert_eq!(row.get::<String, _>("status"), "failed");
    assert_eq!(row.get::<i32, _>("attempts"), 3);
    assert!(next_run_at >= before + 120_000);
    assert!(next_run_at <= after + 120_000);

    let retry_report = worker.run_once().await?;
    assert_eq!(retry_report.claimed, 0);

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_exhausts_failed_task_at_max_attempts()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        2,
        false,
        true,
    )
    .await?;
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        FailingOnchainRefreshReader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 1);
    assert_eq!(report.failed, 1);
    assert_task_status(&database.pool, "task-one", "exhausted", 3).await?;
    assert_eq!(worker.ready_backlog().await?, 0);
    let retry_report = worker.run_once().await?;
    assert_eq!(retry_report.claimed, 0);

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_archives_existing_exhausted_failed_tasks()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "failed",
        3,
        false,
        true,
    )
    .await?;
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 0);
    assert_task_status(&database.pool, "task-one", "exhausted", 3).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_archives_stale_processing_task_at_max_attempts()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "processing",
        3,
        false,
        true,
    )
    .await?;
    sqlx::query(
        "UPDATE onchain_refresh_task
         SET locked_at = 0::NUMERIC(78, 0), locked_by = 'stale-worker'
         WHERE id = 'task-one'",
    )
    .execute(&database.pool)
    .await?;
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 0);
    assert_task_status(&database.pool, "task-one", "exhausted", 3).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_restores_retryable_stale_processing_task_at_max_attempts()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "processing",
        3,
        false,
        true,
    )
    .await?;
    sqlx::query(
        "UPDATE onchain_refresh_task
         SET locked_at = 0::NUMERIC(78, 0),
             locked_by = 'stale-worker',
             error = 'error sending request for url'
         WHERE id = 'task-one'",
    )
    .execute(&database.pool)
    .await?;
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 0);
    assert_task_status(&database.pool, "task-one", "failed", 2).await?;
    let row = sqlx::query(
        "SELECT locked_at::TEXT AS locked_at, locked_by, next_run_at::TEXT AS next_run_at
         FROM onchain_refresh_task
         WHERE id = 'task-one'",
    )
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(row.get::<Option<String>, _>("locked_at"), None);
    assert_eq!(row.get::<Option<String>, _>("locked_by"), None);
    assert!(row.get::<String, _>("next_run_at").parse::<i64>()? > 0);

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_prioritizes_stale_processing_before_pending_tasks()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "3", Some("4")).await?;
    seed_contributor(&database.pool, ACCOUNT_TWO, "5", Some("6")).await?;
    seed_task(
        &database.pool,
        "stale-task",
        ACCOUNT_ONE,
        "processing",
        1,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "pending-task",
        ACCOUNT_TWO,
        "pending",
        0,
        false,
        true,
    )
    .await?;
    sqlx::query(
        "UPDATE onchain_refresh_task
         SET locked_at = 0::NUMERIC(78, 0), locked_by = 'stale-worker'
         WHERE id = 'stale-task'",
    )
    .execute(&database.pool)
    .await?;
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 1,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([
            (
                "stale-task",
                OnchainRefreshReadValue {
                    task_id: "stale-task".to_owned(),
                    balance: None,
                    power: Some("11".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
            (
                "pending-task",
                OnchainRefreshReadValue {
                    task_id: "pending-task".to_owned(),
                    balance: None,
                    power: Some("17".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
        ]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 1);
    assert_completed_task(&database.pool, "stale-task", 2).await?;
    assert_task_status(&database.pool, "pending-task", "pending", 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_keeps_pending_moving_when_stale_processing_exists()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "3", Some("4")).await?;
    seed_contributor(&database.pool, ACCOUNT_TWO, "5", Some("6")).await?;
    seed_contributor(&database.pool, ACCOUNT_THREE, "7", Some("8")).await?;
    seed_contributor(
        &database.pool,
        "0x0000000000000000000000000000000000000004",
        "9",
        Some("10"),
    )
    .await?;
    seed_task(
        &database.pool,
        "stale-task-one",
        ACCOUNT_ONE,
        "processing",
        1,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "stale-task-two",
        "0x0000000000000000000000000000000000000004",
        "processing",
        1,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "failed-task",
        ACCOUNT_TWO,
        "failed",
        1,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "pending-task",
        ACCOUNT_THREE,
        "pending",
        0,
        false,
        true,
    )
    .await?;
    sqlx::query(
        "UPDATE onchain_refresh_task
         SET locked_at = 0::NUMERIC(78, 0), locked_by = 'stale-worker'
         WHERE id IN ('stale-task-one', 'stale-task-two')",
    )
    .execute(&database.pool)
    .await?;
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 3,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([
            (
                "stale-task-one",
                OnchainRefreshReadValue {
                    task_id: "stale-task-one".to_owned(),
                    balance: None,
                    power: Some("11".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
            (
                "stale-task-two",
                OnchainRefreshReadValue {
                    task_id: "stale-task-two".to_owned(),
                    balance: None,
                    power: Some("12".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
            (
                "failed-task",
                OnchainRefreshReadValue {
                    task_id: "failed-task".to_owned(),
                    balance: None,
                    power: Some("13".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
            (
                "pending-task",
                OnchainRefreshReadValue {
                    task_id: "pending-task".to_owned(),
                    balance: None,
                    power: Some("17".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
        ]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 3);
    assert_eq!(report.completed, 3);
    assert_completed_task(&database.pool, "stale-task-one", 2).await?;
    assert_completed_task(&database.pool, "failed-task", 2).await?;
    assert_completed_task(&database.pool, "pending-task", 1).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_refills_unused_queue_quota_by_priority()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "3", Some("4")).await?;
    seed_contributor(&database.pool, ACCOUNT_TWO, "5", Some("6")).await?;
    seed_contributor(&database.pool, ACCOUNT_THREE, "7", Some("8")).await?;
    seed_contributor(
        &database.pool,
        "0x0000000000000000000000000000000000000004",
        "9",
        Some("10"),
    )
    .await?;
    seed_task(
        &database.pool,
        "stale-task-one",
        ACCOUNT_ONE,
        "processing",
        1,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "stale-task-two",
        ACCOUNT_TWO,
        "processing",
        1,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "pending-task-one",
        ACCOUNT_THREE,
        "pending",
        0,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "pending-task-two",
        "0x0000000000000000000000000000000000000004",
        "pending",
        0,
        false,
        true,
    )
    .await?;
    sqlx::query(
        "UPDATE onchain_refresh_task
         SET locked_at = 0::NUMERIC(78, 0), locked_by = 'stale-worker'
         WHERE id IN ('stale-task-one', 'stale-task-two')",
    )
    .execute(&database.pool)
    .await?;
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 3,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([
            (
                "stale-task-one",
                OnchainRefreshReadValue {
                    task_id: "stale-task-one".to_owned(),
                    balance: None,
                    power: Some("11".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
            (
                "stale-task-two",
                OnchainRefreshReadValue {
                    task_id: "stale-task-two".to_owned(),
                    balance: None,
                    power: Some("12".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
            (
                "pending-task-one",
                OnchainRefreshReadValue {
                    task_id: "pending-task-one".to_owned(),
                    balance: None,
                    power: Some("17".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
            (
                "pending-task-two",
                OnchainRefreshReadValue {
                    task_id: "pending-task-two".to_owned(),
                    balance: None,
                    power: Some("19".to_owned()),
                    ..OnchainRefreshReadValue::default()
                },
            ),
        ]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 3);
    assert_eq!(report.completed, 3);
    assert_completed_task(&database.pool, "stale-task-one", 2).await?;
    assert_completed_task(&database.pool, "stale-task-two", 2).await?;
    assert_completed_task(&database.pool, "pending-task-one", 1).await?;
    assert_task_status(&database.pool, "pending-task-two", "pending", 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_claims_pending_task_at_max_attempts()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        3,
        false,
        true,
    )
    .await?;

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([(
            "task-one",
            OnchainRefreshReadValue {
                task_id: "task-one".to_owned(),
                balance: None,
                power: Some("11".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        )]),
    );

    assert_eq!(worker.ready_backlog().await?, 1);
    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 1);
    assert_completed_task(&database.pool, "task-one", 4).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_rolls_back_when_apply_fails() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        false,
        true,
    )
    .await?;
    seed_task(
        &database.pool,
        "task-two",
        ACCOUNT_TWO,
        "pending",
        0,
        false,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([
        (
            "task-one",
            OnchainRefreshReadValue {
                task_id: "task-one".to_owned(),
                balance: None,
                power: Some("not-a-number".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        ),
        (
            "task-two",
            OnchainRefreshReadValue {
                task_id: "task-two".to_owned(),
                balance: None,
                power: Some("5".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        ),
    ]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 2);
    assert_eq!(report.completed, 1);
    assert_eq!(report.failed, 1);
    assert_eq!(report.apply_chunks, 2);
    assert_eq!(report.db_update_failures, 1);
    assert_failed_task_error_contains(&database.pool, "task-one", "invalid input syntax").await?;
    assert_completed_task(&database.pool, "task-two", 1).await?;
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_TWO).await?,
        ("5".to_owned(), None)
    );
    assert_eq!(idle_transaction_count(&database.pool).await?, 0);

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_checkpoint_ids_include_scope() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task_with_scope(
        &database.pool,
        "task-one",
        "demo-dao",
        46,
        "demo-dao",
        GOVERNOR,
        TOKEN,
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;
    seed_task_with_scope(
        &database.pool,
        "task-two",
        "other-dao",
        46,
        "other-dao",
        GOVERNOR_TWO,
        TOKEN_TWO,
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([
        (
            "task-one",
            OnchainRefreshReadValue {
                task_id: "task-one".to_owned(),
                balance: Some("17".to_owned()),
                power: Some("11".to_owned()),
                checkpoint_balance: Some("17".to_owned()),
                checkpoint_power: Some("11".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        ),
        (
            "task-two",
            OnchainRefreshReadValue {
                task_id: "task-two".to_owned(),
                balance: Some("23".to_owned()),
                power: Some("19".to_owned()),
                checkpoint_balance: Some("23".to_owned()),
                checkpoint_power: Some("19".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        ),
    ]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.completed, 2);
    assert_scoped_checkpoint_count(&database.pool, "vote_power_checkpoint", ACCOUNT_ONE, 2).await?;
    assert_scoped_checkpoint_count(&database.pool, "token_balance_checkpoint", ACCOUNT_ONE, 2)
        .await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_updates_only_matching_contract_set_contributor()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor_with_scope(
        &database.pool,
        SCOPE_ONE,
        46,
        "demo-dao",
        GOVERNOR,
        TOKEN,
        ACCOUNT_ONE,
        "3",
        Some("4"),
    )
    .await?;
    seed_contributor_with_scope(
        &database.pool,
        SCOPE_TWO,
        46,
        "demo-dao",
        GOVERNOR,
        TOKEN,
        ACCOUNT_ONE,
        "31",
        Some("41"),
    )
    .await?;
    seed_data_metric_with_scope(&database.pool, SCOPE_TWO, "31", 1, 7).await?;
    seed_contributor_overlay_with_scope_and_balance(
        &database.pool,
        SCOPE_TWO,
        46,
        "demo-dao",
        GOVERNOR,
        TOKEN,
        ACCOUNT_ONE,
        "31",
        Some("41"),
    )
    .await?;
    seed_task_with_contract_set(
        &database.pool,
        "task-one",
        SCOPE_ONE,
        46,
        "demo-dao",
        GOVERNOR,
        TOKEN,
        ACCOUNT_ONE,
        "pending",
        0,
        true,
        true,
    )
    .await?;

    let reader = MockOnchainRefreshReader::new([(
        "task-one",
        OnchainRefreshReadValue {
            task_id: "task-one".to_owned(),
            balance: Some("17".to_owned()),
            power: Some("11".to_owned()),
            checkpoint_balance: Some("17".to_owned()),
            checkpoint_power: Some("11".to_owned()),
            ..OnchainRefreshReadValue::default()
        },
    )]);
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.completed, 1);
    assert_eq!(report.data_metric_refreshes, 0);
    assert_eq!(
        contributor_values_by_scope(&database.pool, SCOPE_ONE, ACCOUNT_ONE).await?,
        ("11".to_owned(), Some("17".to_owned()))
    );
    assert_eq!(
        contributor_values_by_scope(&database.pool, SCOPE_TWO, ACCOUNT_ONE).await?,
        ("31".to_owned(), Some("41".to_owned()))
    );
    assert_table_count(&database.pool, "onchain_refresh_data_metric_task", 1).await?;
    age_data_metric_refresh_tasks(&database.pool).await?;
    let empty_report = worker.run_once().await?;

    assert_eq!(empty_report.claimed, 0);
    assert_eq!(empty_report.data_metric_refreshes, 1);
    assert_eq!(
        data_metric_values_by_scope(&database.pool, SCOPE_ONE).await?,
        ("11".to_owned(), Some(1))
    );
    assert_eq!(
        data_metric_values_by_scope(&database.pool, SCOPE_TWO).await?,
        ("31".to_owned(), Some(1))
    );
    assert_table_count(&database.pool, "contributor", 2).await?;
    assert_power_checkpoint(&database.pool, ACCOUNT_ONE, "3", "11", "8").await?;
    assert_balance_checkpoint(&database.pool, ACCOUNT_ONE, "4", "17", "13").await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_reschedules_pending_after_lock_with_debounce()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        0,
        false,
        true,
    )
    .await?;
    sqlx::query(
        "UPDATE onchain_refresh_task
         SET pending_after_lock = TRUE,
             pending_after_lock_block_number = 13::NUMERIC(78, 0),
             pending_after_lock_block_timestamp = 13000::NUMERIC(78, 0),
             pending_after_lock_transaction_hash = '0xnew'
         WHERE id = 'task-one'",
    )
    .execute(&database.pool)
    .await?;
    let before = unix_time_millis_for_test();

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([(
            "task-one",
            OnchainRefreshReadValue {
                task_id: "task-one".to_owned(),
                balance: None,
                power: Some("11".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        )]),
    );

    let report = worker.run_once().await?;
    let after = unix_time_millis_for_test();

    assert_eq!(report.completed, 0);
    assert_eq!(report.debounced_tasks, 1);
    assert_eq!(report.skipped_tasks, 1);
    let row = sqlx::query(
        "SELECT status, next_run_at::TEXT AS next_run_at, processed_at::TEXT AS processed_at,
                last_seen_block_number::TEXT AS last_seen_block_number,
                last_seen_block_timestamp::TEXT AS last_seen_block_timestamp,
                last_seen_transaction_hash, pending_after_lock
         FROM onchain_refresh_task
         WHERE id = 'task-one'",
    )
    .fetch_one(&database.pool)
    .await?;
    let next_run_at = row.get::<String, _>("next_run_at").parse::<i64>()?;
    assert_eq!(row.get::<String, _>("status"), "pending");
    assert!(next_run_at >= before + 120_000);
    assert!(next_run_at <= after + 120_000);
    assert_eq!(row.get::<Option<String>, _>("processed_at"), None);
    assert_eq!(row.get::<String, _>("last_seen_block_number"), "13");
    assert_eq!(row.get::<String, _>("last_seen_block_timestamp"), "13000");
    assert_eq!(row.get::<String, _>("last_seen_transaction_hash"), "0xnew");
    assert!(!row.get::<bool, _>("pending_after_lock"));

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_resets_attempts_for_pending_after_lock()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task(
        &database.pool,
        "task-one",
        ACCOUNT_ONE,
        "pending",
        2,
        false,
        true,
    )
    .await?;
    sqlx::query(
        "UPDATE onchain_refresh_task
         SET pending_after_lock = TRUE,
             pending_after_lock_block_number = 13::NUMERIC(78, 0),
             pending_after_lock_block_timestamp = 13000::NUMERIC(78, 0),
             pending_after_lock_transaction_hash = '0xnew'
         WHERE id = 'task-one'",
    )
    .execute(&database.pool)
    .await?;

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::ZERO,
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([(
            "task-one",
            OnchainRefreshReadValue {
                task_id: "task-one".to_owned(),
                balance: None,
                power: Some("11".to_owned()),
                ..OnchainRefreshReadValue::default()
            },
        )]),
    );

    let first_report = worker.run_once().await?;

    assert_eq!(first_report.completed, 0);
    assert_eq!(first_report.debounced_tasks, 1);
    let row = sqlx::query(
        "SELECT status, attempts
         FROM onchain_refresh_task
         WHERE id = 'task-one'",
    )
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(row.get::<String, _>("status"), "pending");
    assert_eq!(row.get::<i32, _>("attempts"), 0);

    let second_report = worker.run_once().await?;

    assert_eq!(second_report.claimed, 1);
    assert_eq!(second_report.completed, 1);
    assert_completed_task(&database.pool, "task-one", 1).await?;

    database.cleanup().await?;

    Ok(())
}

#[test]
fn test_multi_chain_reader_routes_tasks_to_matching_chain_tool() {
    let ethereum_tool = StaticValueChainTool::new("101");
    let lisk_tool = StaticValueChainTool::new("202");
    let reader = MultiChainToolOnchainRefreshReader::new(
        BTreeMap::from([(1, ethereum_tool.clone()), (1135, lisk_tool.clone())]),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );

    let values = reader
        .read_tasks(&[
            task_for_chain("task-one", 1, ACCOUNT_ONE),
            task_for_chain("task-two", 1135, ACCOUNT_TWO),
        ])
        .expect("read tasks");
    let values = values
        .into_iter()
        .map(|value| (value.task_id.clone(), value))
        .collect::<BTreeMap<_, _>>();

    assert_eq!(
        values.get("task-one").expect("task-one").power.as_deref(),
        Some("101")
    );
    assert_eq!(
        values.get("task-two").expect("task-two").power.as_deref(),
        Some("202")
    );

    for plan in ethereum_tool
        .captured_plans()
        .into_iter()
        .chain(lisk_tool.captured_plans())
    {
        let block_modes = plan
            .reads
            .iter()
            .map(|read| read.key.block_mode)
            .collect::<Vec<_>>();
        assert!(block_modes.contains(&BlockReadMode::Latest));
        assert!(block_modes.contains(&BlockReadMode::AtBlock(12)));
    }
}

#[test]
fn test_chain_tool_onchain_refresh_reader_reads_current_latest_and_checkpoint_at_activity_block() {
    let chain_tool = BlockModeValueChainTool::new();
    let reader = degov_datalens_indexer::ChainToolOnchainRefreshReader::new(
        chain_tool.clone(),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let mut task = task_for_chain("task-one", 1, ACCOUNT_ONE);
    task.refresh_balance = true;
    task.refresh_power = true;

    let values = reader.read_tasks(&[task]).expect("read tasks");

    assert_eq!(values.len(), 1);
    assert_eq!(values[0].power.as_deref(), Some("latest"));
    assert_eq!(values[0].balance.as_deref(), Some("latest"));
    assert_eq!(values[0].checkpoint_power.as_deref(), Some("12"));
    assert_eq!(values[0].checkpoint_balance.as_deref(), Some("12"));

    let plans = chain_tool.captured_plans();
    assert_eq!(plans.len(), 1);
    assert!(
        plans[0]
            .reads
            .iter()
            .any(|read| read.key.method == ChainReadMethod::GetVotes
                && read.key.block_mode == BlockReadMode::Latest)
    );
    assert!(
        plans[0]
            .reads
            .iter()
            .any(|read| read.key.method == ChainReadMethod::GetVotes
                && read.key.block_mode == BlockReadMode::AtBlock(12))
    );
    assert!(
        plans[0]
            .reads
            .iter()
            .any(|read| read.key.method == ChainReadMethod::BalanceOf
                && read.key.block_mode == BlockReadMode::Latest)
    );
    assert!(
        plans[0]
            .reads
            .iter()
            .any(|read| read.key.method == ChainReadMethod::BalanceOf
                && read.key.block_mode == BlockReadMode::AtBlock(12))
    );
}

#[test]
fn test_chain_tool_onchain_refresh_reader_dedupes_duplicate_reads_in_one_batch() {
    let chain_tool = StaticValueChainTool::new("101");
    let reader = degov_datalens_indexer::ChainToolOnchainRefreshReader::new(
        chain_tool.clone(),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );

    let values = reader
        .read_tasks(&[
            task_for_chain("task-one", 1, ACCOUNT_ONE),
            task_for_chain("task-two", 1, ACCOUNT_ONE),
        ])
        .expect("read tasks");

    assert_eq!(values.len(), 2);
    assert!(
        values
            .iter()
            .all(|value| value.power.as_deref() == Some("101"))
    );
    let plans = chain_tool.captured_plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].metrics.requested_reads, 4);
    assert_eq!(plans[0].metrics.deduped_reads, 2);
    assert_eq!(plans[0].reads.len(), 2);
}

#[test]
fn test_chain_tool_onchain_refresh_reader_keeps_same_account_activity_blocks_distinct() {
    let chain_tool = BlockModeValueChainTool::new();
    let reader = degov_datalens_indexer::ChainToolOnchainRefreshReader::new(
        chain_tool.clone(),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let mut earlier = task_for_chain("task-earlier", 1, ACCOUNT_ONE);
    earlier.last_seen_block_number = "200".to_owned();
    let mut later = task_for_chain("task-later", 1, ACCOUNT_ONE);
    later.last_seen_block_number = "201".to_owned();

    let values = reader
        .read_tasks(&[earlier, later])
        .expect("read block-specific tasks")
        .into_iter()
        .map(|value| (value.task_id.clone(), value))
        .collect::<BTreeMap<_, _>>();

    assert_eq!(
        values
            .get("task-earlier")
            .expect("earlier")
            .checkpoint_power
            .as_deref(),
        Some("200")
    );
    assert_eq!(
        values
            .get("task-later")
            .expect("later")
            .checkpoint_power
            .as_deref(),
        Some("201")
    );
    let plans = chain_tool.captured_plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].reads.len(), 3);
}

#[test]
fn test_chain_tool_onchain_refresh_reader_keeps_current_value_when_checkpoint_read_fails() {
    let chain_tool = HistoricalFailureChainTool;
    let reader = degov_datalens_indexer::ChainToolOnchainRefreshReader::new(
        chain_tool,
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let mut task = task_for_chain("task-one", 1, ACCOUNT_ONE);
    task.refresh_balance = true;
    task.refresh_power = true;

    let report = reader
        .read_tasks_with_report(&[task])
        .expect("historical failure is optional");

    assert_eq!(report.failures, vec![]);
    assert_eq!(report.values.len(), 1);
    assert_eq!(report.values[0].power.as_deref(), Some("latest"));
    assert_eq!(report.values[0].balance.as_deref(), Some("latest"));
    assert_eq!(report.values[0].checkpoint_power, None);
    assert_eq!(report.values[0].checkpoint_balance, None);
}

#[test]
fn test_chain_tool_onchain_refresh_reader_keeps_successes_when_required_read_fails() {
    let chain_tool = PartialFailureChainTool::new(ACCOUNT_TWO);
    let reader = degov_datalens_indexer::ChainToolOnchainRefreshReader::new(
        chain_tool.clone(),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );

    let report = reader
        .read_tasks_with_report(&[
            task_for_chain("task-one", 1, ACCOUNT_ONE),
            task_for_chain("task-two", 1, ACCOUNT_TWO),
        ])
        .expect("read tasks with partial failure");

    assert_eq!(report.values.len(), 1);
    assert_eq!(report.values[0].task_id, "task-one");
    assert_eq!(report.values[0].power.as_deref(), Some("101"));
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].task_id, "task-two");
    assert!(
        report.failures[0]
            .message
            .contains("multicall subcall reverted")
    );
}

#[test]
fn test_live_power_overlay_reader_uses_latest_block_mode_and_dedupes_accounts() {
    let chain_tool = StaticValueChainTool::new("19");
    let reader = LivePowerOverlayReader::new(
        chain_tool.clone(),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let account = "0xabc0000000000000000000000000000000000000";

    let writes = reader
        .read_power_overlays(&[
            task_for_chain("task-one", 46, account),
            task_for_chain("task-two", 46, account),
        ])
        .expect("reads live overlays");

    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].account, account);
    assert_eq!(writes[0].power, "19");
    assert_eq!(writes[0].balance.as_deref(), Some("19"));
    assert_eq!(writes[0].source, "live-onchain");
    assert_eq!(writes[0].status, "available");
    assert_eq!(writes[0].segment_id, None);

    let plans = chain_tool.captured_plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].reads.len(), 2);
    assert!(
        plans[0]
            .reads
            .iter()
            .any(|read| read.key.method == ChainReadMethod::GetVotes
                && read.key.block_mode == BlockReadMode::Latest)
    );
    assert!(
        plans[0]
            .reads
            .iter()
            .any(|read| read.key.method == ChainReadMethod::BalanceOf
                && read.key.block_mode == BlockReadMode::Latest)
    );
}

#[test]
fn test_refresh_live_power_overlays_writes_provisional_store_only() {
    let chain_tool = MethodValueChainTool::new("11", "23");
    let reader = LivePowerOverlayReader::new(
        chain_tool,
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let mut store =
        RecordingPowerOverlayStore::with_relations([ProvisionalDelegatePowerOverlayRelation {
            contract_set_id: "scope-46".to_owned(),
            chain_id: Some(46),
            chain_name: None,
            dao_code: Some("dao-46".to_owned()),
            governor_address: Some(GOVERNOR.to_owned()),
            token_address: Some(TOKEN.to_owned()),
            delegator: "0xabc0000000000000000000000000000000000000".to_owned(),
            delegate: "0xdef0000000000000000000000000000000000000".to_owned(),
            is_current: true,
        }]);

    let written = refresh_live_power_overlays(
        &reader,
        &mut store,
        &[task_for_chain(
            "task-one",
            46,
            "0xabc0000000000000000000000000000000000000",
        )],
    )
    .expect("refresh writes overlay");

    assert_eq!(written, 2);
    assert_eq!(store.contributors.len(), 1);
    assert_eq!(store.contributors[0].power, "11");
    assert_eq!(store.contributors[0].balance.as_deref(), Some("23"));
    assert_eq!(store.delegates.len(), 1);
    assert_eq!(store.delegates[0].delegator, store.contributors[0].account);
    assert_eq!(
        store.delegates[0].delegate,
        "0xdef0000000000000000000000000000000000000"
    );
    assert_eq!(store.delegates[0].power, "23");
    assert_eq!(store.delegates[0].source, "live-onchain");
    assert_eq!(store.delegates[0].status, "available");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_refresh_live_power_overlays_writes_delegate_overlay_from_current_final_delegate()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_final_delegate(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "7").await?;
    let reader = LivePowerOverlayReader::new(
        MethodValueChainTool::new("11", "23"),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let mut store = PostgresProvisionalPowerOverlayStore::new(database.pool.clone());

    let written = refresh_live_power_overlays(
        &reader,
        &mut store,
        &[task_for_chain("task-one", 46, ACCOUNT_ONE)],
    )
    .expect("refresh writes overlay");

    assert_eq!(written, 2);
    assert_table_count(
        &database.pool,
        "degov_provisional_contributor_power_overlay",
        1,
    )
    .await?;
    assert_table_count(
        &database.pool,
        "degov_provisional_delegate_power_overlay",
        1,
    )
    .await?;
    assert_contributor_overlay_with_scope(&database.pool, "scope-46", ACCOUNT_ONE, "11").await?;
    assert_delegate_overlay(&database.pool, ACCOUNT_ONE, ACCOUNT_TWO, "23").await?;
    assert_table_count(&database.pool, "delegate", 1).await?;
    assert_table_count(&database.pool, "vote_power_checkpoint", 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_refresh_live_power_overlays_does_not_emit_delegate_without_durable_relation()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    let reader = LivePowerOverlayReader::new(
        MethodValueChainTool::new("11", "23"),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let mut store = PostgresProvisionalPowerOverlayStore::new(database.pool.clone());

    let written = refresh_live_power_overlays(
        &reader,
        &mut store,
        &[task_for_chain("task-one", 46, ACCOUNT_ONE)],
    )
    .expect("refresh writes contributor overlay");

    assert_eq!(written, 1);
    assert_table_count(
        &database.pool,
        "degov_provisional_delegate_power_overlay",
        0,
    )
    .await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_drains_deferred_tasks_to_claim_budget_in_small_writes()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    for index in 0..10 {
        seed_deferred_task(
            &database.pool,
            &format!("deferred-{index}"),
            &format!("0x{index:040x}"),
        )
        .await?;
    }

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 3,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 10);
    assert_eq!(report.failed, 10);
    assert_table_count(&database.pool, "onchain_refresh_deferred_candidate", 0).await?;
    assert_table_count(&database.pool, "onchain_refresh_task", 10).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_skips_stale_completed_deferred_task()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    let task_id = "completed-task";
    seed_task(
        &database.pool,
        task_id,
        ACCOUNT_ONE,
        "completed",
        1,
        false,
        true,
    )
    .await?;
    seed_deferred_task(&database.pool, "stale-deferred", ACCOUNT_ONE).await?;

    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::new([]),
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 0);
    assert_eq!(report.completed, 0);
    assert_eq!(report.failed, 0);
    assert_task_status(&database.pool, task_id, "completed", 1).await?;
    assert_table_count(&database.pool, "onchain_refresh_deferred_candidate", 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_repairs_missing_contributor_coverage()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "0", Some("0")).await?;

    let task_id = format!("demo-dao:demo-dao:46:{GOVERNOR}:{TOKEN}:{ACCOUNT_ONE}");
    seed_task(
        &database.pool,
        &task_id,
        ACCOUNT_ONE,
        "completed",
        1,
        true,
        true,
    )
    .await?;
    seed_contributor_overlay_with_balance(&database.pool, ACCOUNT_ONE, "9", None).await?;

    let reader = MockOnchainRefreshReader::from_values(BTreeMap::from([(
        task_id.clone(),
        OnchainRefreshReadValue {
            task_id: task_id.clone(),
            balance: Some("17".to_owned()),
            power: Some("11".to_owned()),
            checkpoint_balance: Some("17".to_owned()),
            checkpoint_power: Some("11".to_owned()),
        },
    )]));
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_ONE).await?,
        ("11".to_owned(), Some("17".to_owned()))
    );
    assert_completed_task(&database.pool, &task_id, 1).await?;
    assert_task_refresh_flags(&database.pool, &task_id, true, true).await?;
    assert_contributor_overlay(&database.pool, ACCOUNT_ONE, "11").await?;
    assert_contributor_overlay_balance(&database.pool, ACCOUNT_ONE, "17").await?;
    assert_table_count(&database.pool, "onchain_refresh_deferred_candidate", 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_repairs_missing_contributor_coverage_without_backlog()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_contributor(&database.pool, ACCOUNT_ONE, "0", Some("0")).await?;

    let task_id = format!("demo-dao:demo-dao:46:{GOVERNOR}:{TOKEN}:{ACCOUNT_ONE}");
    seed_task(
        &database.pool,
        &task_id,
        ACCOUNT_ONE,
        "completed",
        1,
        true,
        true,
    )
    .await?;
    seed_contributor_overlay_with_balance(&database.pool, ACCOUNT_ONE, "9", None).await?;

    let reader = MockOnchainRefreshReader::from_values(BTreeMap::from([(
        task_id.clone(),
        OnchainRefreshReadValue {
            task_id: task_id.clone(),
            balance: Some("17".to_owned()),
            power: Some("11".to_owned()),
            checkpoint_balance: Some("17".to_owned()),
            checkpoint_power: Some("11".to_owned()),
        },
    )]));
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker
        .run_once_with_batch_size_for_scope_without_backlog(
            10,
            &OnchainRefreshTaskScope {
                chain_id: 46,
                contract_set_id: "demo-dao".to_owned(),
                dao_code: "demo-dao".to_owned(),
            },
        )
        .await?;

    assert_eq!(report.claimed, 1);
    assert_eq!(report.completed, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(
        contributor_values(&database.pool, ACCOUNT_ONE).await?,
        ("11".to_owned(), Some("17".to_owned()))
    );
    assert_completed_task(&database.pool, &task_id, 1).await?;
    assert_table_count(&database.pool, "onchain_refresh_deferred_candidate", 0).await?;

    database.cleanup().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_refresh_worker_fails_only_missing_rpc_chain_group()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::connect().await?;
    seed_task_with_scope(
        &database.pool,
        "task-one",
        "ethereum-dao",
        1,
        "ethereum-dao",
        GOVERNOR,
        TOKEN,
        ACCOUNT_ONE,
        "pending",
        0,
        false,
        true,
    )
    .await?;
    seed_task_with_scope(
        &database.pool,
        "task-two",
        "lisk-dao",
        1135,
        "lisk-dao",
        GOVERNOR_TWO,
        TOKEN_TWO,
        ACCOUNT_TWO,
        "pending",
        0,
        false,
        true,
    )
    .await?;

    let reader = MultiChainToolOnchainRefreshReader::new(
        BTreeMap::from([(1, StaticValueChainTool::new("101"))]),
        BatchReadPlanConfig::default(),
        ChainReadMethod::GetVotes,
    );
    let worker = OnchainRefreshWorker::new(
        database.pool.clone(),
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        reader,
    );

    let report = worker.run_once().await?;

    assert_eq!(report.claimed, 2);
    assert_eq!(report.completed, 1);
    assert_eq!(report.failed, 1);
    assert_completed_task(&database.pool, "task-one", 1).await?;
    assert_failed_task_error_contains(&database.pool, "task-two", "chain_id 1135").await?;

    database.cleanup().await?;

    Ok(())
}

#[derive(Clone, Debug)]
struct MockOnchainRefreshReader {
    values: BTreeMap<String, OnchainRefreshReadValue>,
}

impl MockOnchainRefreshReader {
    fn new<const N: usize>(values: [(&'static str, OnchainRefreshReadValue); N]) -> Self {
        Self {
            values: values
                .into_iter()
                .map(|(task_id, value)| (task_id.to_owned(), value))
                .collect(),
        }
    }

    fn from_values(values: BTreeMap<String, OnchainRefreshReadValue>) -> Self {
        Self { values }
    }
}

impl OnchainRefreshReader for MockOnchainRefreshReader {
    fn read_tasks(
        &self,
        tasks: &[OnchainRefreshTask],
    ) -> Result<Vec<OnchainRefreshReadValue>, OnchainRefreshReaderError> {
        tasks
            .iter()
            .map(|task| {
                self.values.get(&task.id).cloned().ok_or_else(|| {
                    OnchainRefreshReaderError::new(format!("missing mock value for {}", task.id))
                })
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
struct FailingOnchainRefreshReader;

impl OnchainRefreshReader for FailingOnchainRefreshReader {
    fn read_tasks(
        &self,
        _tasks: &[OnchainRefreshTask],
    ) -> Result<Vec<OnchainRefreshReadValue>, OnchainRefreshReaderError> {
        Err(OnchainRefreshReaderError::new("mock reader failed"))
    }
}

#[derive(Clone, Debug)]
struct StaticValueChainTool {
    value: String,
    plans: Arc<StdMutex<Vec<ChainReadPlan>>>,
}

#[derive(Clone, Debug)]
struct BlockModeValueChainTool {
    plans: Arc<StdMutex<Vec<ChainReadPlan>>>,
}

#[derive(Clone, Debug)]
struct MethodValueChainTool {
    power: String,
    balance: String,
    plans: Arc<StdMutex<Vec<ChainReadPlan>>>,
}

#[derive(Clone, Debug)]
struct PartialFailureChainTool {
    failed_account: String,
}

#[derive(Clone, Debug)]
struct HistoricalFailureChainTool;

impl PartialFailureChainTool {
    fn new(failed_account: &str) -> Self {
        Self {
            failed_account: failed_account.to_owned(),
        }
    }
}

impl ChainTool for PartialFailureChainTool {
    fn execute_read_plan(
        &self,
        plan: &ChainReadPlan,
    ) -> Result<ChainReadExecutionReport, PartialChainReadFailureReport> {
        let report = self.execute_read_plan_partial(plan);
        if report.partial_failures.required_failures.is_empty() {
            Ok(report)
        } else {
            Err(report.partial_failures)
        }
    }

    fn execute_read_plan_partial(&self, plan: &ChainReadPlan) -> ChainReadExecutionReport {
        let mut results = Vec::new();
        let mut failures = PartialChainReadFailureReport::default();

        for (read_index, read) in plan.reads.iter().enumerate() {
            if read
                .key
                .args
                .first()
                .is_some_and(|account| account.eq_ignore_ascii_case(&self.failed_account))
            {
                failures.required_failures.push(ChainReadFailure {
                    key: read.key.clone(),
                    kind: ChainReadFailureKind::Reverted,
                    retryable: false,
                    message: "multicall subcall reverted".to_owned(),
                });
            } else {
                results.push(ChainReadResult {
                    read_index,
                    key: read.key.clone(),
                    value: ChainReadValue::Integer("101".to_owned()),
                });
            }
        }

        ChainReadExecutionReport {
            metrics: ChainReadMetrics {
                requested_reads: plan.metrics.requested_reads,
                deduped_reads: plan.metrics.deduped_reads,
                executed_rpc_calls: plan.reads.len(),
                multicall_batch_size: plan.metrics.multicall_batch_size,
                failures: failures.required_failures.len(),
                ..ChainReadMetrics::default()
            },
            results,
            partial_failures: failures,
            ..ChainReadExecutionReport::default()
        }
    }
}

impl ChainTool for HistoricalFailureChainTool {
    fn execute_read_plan(
        &self,
        plan: &ChainReadPlan,
    ) -> Result<ChainReadExecutionReport, PartialChainReadFailureReport> {
        Ok(self.execute_read_plan_partial(plan))
    }

    fn execute_read_plan_partial(&self, plan: &ChainReadPlan) -> ChainReadExecutionReport {
        let mut results = Vec::new();
        let mut failures = PartialChainReadFailureReport::default();

        for (read_index, read) in plan.reads.iter().enumerate() {
            match read.key.block_mode {
                BlockReadMode::AtBlock(_) => {
                    failures.optional_failures.push(ChainReadFailure {
                        key: read.key.clone(),
                        kind: ChainReadFailureKind::Reverted,
                        retryable: false,
                        message: "historical read unavailable".to_owned(),
                    });
                }
                BlockReadMode::Latest => {
                    results.push(ChainReadResult {
                        read_index,
                        key: read.key.clone(),
                        value: ChainReadValue::Integer("latest".to_owned()),
                    });
                }
                _ => {}
            }
        }

        ChainReadExecutionReport {
            metrics: ChainReadMetrics {
                requested_reads: plan.metrics.requested_reads,
                deduped_reads: plan.metrics.deduped_reads,
                executed_rpc_calls: plan.reads.len(),
                multicall_batch_size: plan.metrics.multicall_batch_size,
                failures: failures.optional_failures.len(),
                ..ChainReadMetrics::default()
            },
            results,
            partial_failures: failures,
            ..ChainReadExecutionReport::default()
        }
    }
}

#[derive(Default)]
struct RecordingPowerOverlayStore {
    relations: Vec<ProvisionalDelegatePowerOverlayRelation>,
    contributors: Vec<ProvisionalContributorPowerOverlayWrite>,
    delegates: Vec<ProvisionalDelegatePowerOverlayWrite>,
}

impl RecordingPowerOverlayStore {
    fn with_relations<const N: usize>(
        relations: [ProvisionalDelegatePowerOverlayRelation; N],
    ) -> Self {
        Self {
            relations: Vec::from(relations),
            contributors: Vec::new(),
            delegates: Vec::new(),
        }
    }
}

impl ProvisionalPowerOverlayStore for RecordingPowerOverlayStore {
    type Error = String;

    fn current_delegate_power_overlay_relations(
        &mut self,
        scopes: &[ProvisionalPowerOverlayScope],
    ) -> Result<Vec<ProvisionalDelegatePowerOverlayRelation>, Self::Error> {
        Ok(self
            .relations
            .iter()
            .filter(|relation| {
                scopes.iter().any(|scope| {
                    relation.contract_set_id == scope.contract_set_id
                        && relation.chain_id == Some(scope.chain_id)
                        && relation.dao_code == scope.dao_code
                        && relation.governor_address.as_deref()
                            == Some(scope.governor_address.as_str())
                        && relation.token_address.as_deref() == Some(scope.token_address.as_str())
                        && relation.delegator == scope.account
                })
            })
            .cloned()
            .collect())
    }

    fn write_power_overlays(
        &mut self,
        contributors: &[ProvisionalContributorPowerOverlayWrite],
        delegates: &[ProvisionalDelegatePowerOverlayWrite],
    ) -> Result<(), Self::Error> {
        self.contributors.extend_from_slice(contributors);
        self.delegates.extend_from_slice(delegates);
        Ok(())
    }
}

impl MethodValueChainTool {
    fn new(power: &str, balance: &str) -> Self {
        Self {
            power: power.to_owned(),
            balance: balance.to_owned(),
            plans: Arc::new(StdMutex::new(Vec::new())),
        }
    }
}

impl ChainTool for MethodValueChainTool {
    fn execute_read_plan(
        &self,
        plan: &ChainReadPlan,
    ) -> Result<ChainReadExecutionReport, PartialChainReadFailureReport> {
        self.plans.lock().expect("plans lock").push(plan.clone());
        Ok(ChainReadExecutionReport {
            metrics: ChainReadMetrics {
                requested_reads: plan.metrics.requested_reads,
                deduped_reads: plan.metrics.deduped_reads,
                executed_rpc_calls: plan.reads.len(),
                multicall_batch_size: plan.metrics.multicall_batch_size,
                ..ChainReadMetrics::default()
            },
            results: plan
                .reads
                .iter()
                .enumerate()
                .map(|(read_index, read)| ChainReadResult {
                    read_index,
                    key: read.key.clone(),
                    value: ChainReadValue::Integer(match read.key.method {
                        ChainReadMethod::BalanceOf => self.balance.clone(),
                        ChainReadMethod::GetVotes | ChainReadMethod::CurrentVotes => {
                            self.power.clone()
                        }
                        _ => self.power.clone(),
                    }),
                })
                .collect(),
            ..ChainReadExecutionReport::default()
        })
    }
}

impl StaticValueChainTool {
    fn new(value: &str) -> Self {
        Self {
            value: value.to_owned(),
            plans: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    fn captured_plans(&self) -> Vec<ChainReadPlan> {
        self.plans.lock().expect("plans lock").clone()
    }
}

impl BlockModeValueChainTool {
    fn new() -> Self {
        Self {
            plans: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    fn captured_plans(&self) -> Vec<ChainReadPlan> {
        self.plans.lock().expect("plans lock").clone()
    }
}

impl ChainTool for BlockModeValueChainTool {
    fn execute_read_plan(
        &self,
        plan: &ChainReadPlan,
    ) -> Result<ChainReadExecutionReport, PartialChainReadFailureReport> {
        self.plans.lock().expect("plans lock").push(plan.clone());
        Ok(ChainReadExecutionReport {
            metrics: ChainReadMetrics {
                requested_reads: plan.metrics.requested_reads,
                deduped_reads: plan.metrics.deduped_reads,
                executed_rpc_calls: plan.reads.len(),
                multicall_batch_size: plan.metrics.multicall_batch_size,
                ..ChainReadMetrics::default()
            },
            results: plan
                .reads
                .iter()
                .enumerate()
                .map(|(read_index, read)| {
                    let value = match read.key.block_mode {
                        BlockReadMode::AtBlock(block_number) => block_number.to_string(),
                        BlockReadMode::Safe => "safe".to_owned(),
                        BlockReadMode::Latest => "latest".to_owned(),
                        BlockReadMode::Finalized => "finalized".to_owned(),
                        BlockReadMode::Fresh => "fresh".to_owned(),
                    };
                    ChainReadResult {
                        read_index,
                        key: read.key.clone(),
                        value: ChainReadValue::Integer(value),
                    }
                })
                .collect(),
            ..ChainReadExecutionReport::default()
        })
    }
}

impl ChainTool for StaticValueChainTool {
    fn execute_read_plan(
        &self,
        plan: &ChainReadPlan,
    ) -> Result<ChainReadExecutionReport, PartialChainReadFailureReport> {
        self.plans.lock().expect("plans lock").push(plan.clone());
        Ok(ChainReadExecutionReport {
            metrics: ChainReadMetrics {
                requested_reads: plan.metrics.requested_reads,
                deduped_reads: plan.metrics.deduped_reads,
                executed_rpc_calls: plan.reads.len(),
                multicall_batch_size: plan.metrics.multicall_batch_size,
                ..ChainReadMetrics::default()
            },
            results: plan
                .reads
                .iter()
                .enumerate()
                .map(|(read_index, read)| ChainReadResult {
                    read_index,
                    key: read.key.clone(),
                    value: ChainReadValue::Integer(self.value.clone()),
                })
                .collect(),
            ..ChainReadExecutionReport::default()
        })
    }
}

fn task_for_chain(task_id: &str, chain_id: i32, account: &str) -> OnchainRefreshTask {
    OnchainRefreshTask {
        id: task_id.to_owned(),
        contract_set_id: format!("scope-{chain_id}"),
        chain_id,
        dao_code: Some(format!("dao-{chain_id}")),
        governor_address: GOVERNOR.to_owned(),
        token_address: TOKEN.to_owned(),
        account: account.to_owned(),
        refresh_balance: false,
        refresh_power: true,
        last_seen_block_number: "12".to_owned(),
        last_seen_block_timestamp: "12000".to_owned(),
        last_seen_transaction_hash: "0xtask".to_owned(),
        attempts: 0,
    }
}

async fn seed_contributor(
    pool: &PgPool,
    account: &str,
    power: &str,
    balance: Option<&str>,
) -> Result<(), sqlx::Error> {
    seed_contributor_with_scope(
        pool, "demo-dao", 46, "demo-dao", GOVERNOR, TOKEN, account, power, balance,
    )
    .await
}

async fn seed_contributor_with_scope(
    pool: &PgPool,
    contract_set_id: &str,
    chain_id: i32,
    dao_code: &str,
    governor: &str,
    token: &str,
    account: &str,
    power: &str,
    balance: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO contributor (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address, contract_address,
            log_index, transaction_index, block_number, block_timestamp, transaction_hash,
            power, balance, delegates_count_all, delegates_count_effective
         )
         VALUES (
            $1, $2, $3, $4, $5, $6, $6, 0, 0, 10::NUMERIC(78, 0),
            1000::NUMERIC(78, 0), '0xseed', $7::NUMERIC(78, 0), $8::NUMERIC(78, 0), 0, 0
         )",
    )
    .bind(account)
    .bind(contract_set_id)
    .bind(chain_id)
    .bind(dao_code)
    .bind(governor)
    .bind(token)
    .bind(power)
    .bind(balance)
    .execute(pool)
    .await?;

    Ok(())
}

async fn set_contributor_delegate_counts(
    pool: &PgPool,
    account: &str,
    all: i32,
    effective: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE contributor
         SET delegates_count_all = $2, delegates_count_effective = $3
         WHERE contract_set_id = 'demo-dao' AND id = $1",
    )
    .bind(account)
    .bind(all)
    .bind(effective)
    .execute(pool)
    .await?;

    Ok(())
}

async fn seed_final_delegate(
    pool: &PgPool,
    delegator: &str,
    delegate: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    seed_final_delegate_with_scope(pool, "scope-46", "dao-46", 46, delegator, delegate, power).await
}

async fn seed_final_delegate_with_scope(
    pool: &PgPool,
    contract_set_id: &str,
    dao_code: &str,
    chain_id: i32,
    delegator: &str,
    delegate: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO delegate (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address,
            from_delegate, to_delegate, block_number, block_timestamp, transaction_hash,
            is_current, power
         )
         VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8,
            12::NUMERIC(78, 0), 12000::NUMERIC(78, 0), '0xdelegate', TRUE,
            $9::NUMERIC(78, 0)
         )",
    )
    .bind(format!("{delegator}_{delegate}"))
    .bind(contract_set_id)
    .bind(chain_id)
    .bind(dao_code)
    .bind(GOVERNOR)
    .bind(TOKEN)
    .bind(delegator)
    .bind(delegate)
    .bind(power)
    .execute(pool)
    .await?;

    Ok(())
}

async fn seed_final_delegate_mapping(
    pool: &PgPool,
    delegator: &str,
    delegate: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO delegate_mapping (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address,
            "from", "to", power, block_number, block_timestamp, transaction_hash
         )
         VALUES (
            $1, 'demo-dao', 46, 'demo-dao', $2, $3, $4, $5, $6::NUMERIC(78, 0),
            12::NUMERIC(78, 0), 12000::NUMERIC(78, 0), '0xdelegate-mapping'
         )"#,
    )
    .bind(delegator)
    .bind(GOVERNOR)
    .bind(TOKEN)
    .bind(delegator)
    .bind(delegate)
    .bind(power)
    .execute(pool)
    .await?;

    Ok(())
}

async fn seed_data_metric(pool: &PgPool, power_sum: &str) -> Result<(), sqlx::Error> {
    seed_data_metric_with_scope(pool, "demo-dao", power_sum, 1, 7).await
}

async fn seed_data_metric_refresh_task(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO onchain_refresh_data_metric_task (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address,
            created_at, updated_at
         )
         VALUES (
            $1, 'demo-dao', 46, 'demo-dao', $2, $3, 10000::NUMERIC(78, 0),
            10000::NUMERIC(78, 0)
         )",
    )
    .bind(format!("demo-dao:46:demo-dao:{GOVERNOR}"))
    .bind(GOVERNOR)
    .bind(TOKEN)
    .execute(pool)
    .await?;

    Ok(())
}

async fn seed_data_metric_refresh_task_with_scope(
    pool: &PgPool,
    contract_set_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO onchain_refresh_data_metric_task (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address,
            created_at, updated_at
         ) VALUES ($1, $2, 46, 'demo-dao', $3, $4, 10000, 10000)",
    )
    .bind(format!("{contract_set_id}:46:demo-dao:{GOVERNOR}"))
    .bind(contract_set_id)
    .bind(GOVERNOR)
    .bind(TOKEN)
    .execute(pool)
    .await?;
    Ok(())
}

fn test_data_metric_refresh_worker(pool: PgPool) -> OnchainRefreshWorker<MockOnchainRefreshReader> {
    OnchainRefreshWorker::new(
        pool,
        OnchainRefreshWorkerConfig {
            batch_size: 10,
            apply_batch_size: 1_000,
            max_attempts: 3,
            deferred_drain_batch_size: 100,
            debounce: Duration::from_secs(120),
            lock_ttl: Duration::from_secs(60),
            retry_delay: Duration::from_secs(30),
            lock_owner: "test-worker".to_owned(),
        },
        MockOnchainRefreshReader::from_values(BTreeMap::new()),
    )
}

async fn named_test_pool(
    database_url: &str,
    application_name: &str,
) -> Result<PgPool, sqlx::Error> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database_url)
        .await?;
    sqlx::query("SELECT set_config('application_name', $1, FALSE)")
        .bind(application_name)
        .execute(&pool)
        .await?;
    Ok(pool)
}

async fn wait_for_advisory_lock(
    pool: &PgPool,
    application_name: &str,
) -> Result<(), Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                   SELECT 1 FROM pg_stat_activity
                   WHERE application_name = $1 AND wait_event = 'advisory'
                 )",
            )
            .bind(application_name)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "connection did not wait on advisory lock")??;
    Ok(())
}

async fn delegate_profile_metric_counts(pool: &PgPool) -> Result<Vec<Option<i32>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT delegate_profiles_count
         FROM data_metric
         WHERE chain_id = 46 AND dao_code = 'demo-dao' AND lower(governor_address) = $1
         ORDER BY contract_set_id",
    )
    .bind(GOVERNOR)
    .fetch_all(pool)
    .await
}

async fn seed_recent_data_metric_refresh_task(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO onchain_refresh_data_metric_task (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address,
            created_at, updated_at
         )
         VALUES (
            $1, 'demo-dao', 46, 'demo-dao', $2, $3, 10000::NUMERIC(78, 0),
            $4::NUMERIC(78, 0)
         )",
    )
    .bind(format!("demo-dao:46:demo-dao:{GOVERNOR}"))
    .bind(GOVERNOR)
    .bind(TOKEN)
    .bind(unix_time_millis_for_test().to_string())
    .execute(pool)
    .await?;

    Ok(())
}

async fn age_data_metric_refresh_tasks(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE onchain_refresh_data_metric_task
         SET updated_at = 10000::NUMERIC(78, 0)",
    )
    .execute(pool)
    .await?;

    Ok(())
}

async fn seed_data_metric_with_scope(
    pool: &PgPool,
    contract_set_id: &str,
    power_sum: &str,
    member_count: i32,
    votes_count: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO data_metric (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address, power_sum,
            contributor_count, holders_count, member_count, votes_count
         )
         VALUES (
            'global',
            $1, 46, 'demo-dao', $2, $3, $4::NUMERIC(78, 0), $5, $5, $5, $6
         )",
    )
    .bind(contract_set_id)
    .bind(GOVERNOR)
    .bind(TOKEN)
    .bind(power_sum)
    .bind(member_count)
    .bind(votes_count)
    .execute(pool)
    .await?;

    Ok(())
}

async fn seed_task(
    pool: &PgPool,
    task_id: &str,
    account: &str,
    status: &str,
    attempts: i32,
    refresh_balance: bool,
    refresh_power: bool,
) -> Result<(), sqlx::Error> {
    seed_task_with_scope(
        pool,
        task_id,
        "demo-dao",
        46,
        "demo-dao",
        GOVERNOR,
        TOKEN,
        account,
        status,
        attempts,
        refresh_balance,
        refresh_power,
    )
    .await
}

async fn seed_task_with_scope(
    pool: &PgPool,
    task_id: &str,
    contract_set_id: &str,
    chain_id: i32,
    dao_code: &str,
    governor: &str,
    token: &str,
    account: &str,
    status: &str,
    attempts: i32,
    refresh_balance: bool,
    refresh_power: bool,
) -> Result<(), sqlx::Error> {
    seed_task_with_contract_set(
        pool,
        task_id,
        contract_set_id,
        chain_id,
        dao_code,
        governor,
        token,
        account,
        status,
        attempts,
        refresh_balance,
        refresh_power,
    )
    .await
}

async fn seed_task_with_contract_set(
    pool: &PgPool,
    task_id: &str,
    contract_set_id: &str,
    chain_id: i32,
    dao_code: &str,
    governor: &str,
    token: &str,
    account: &str,
    status: &str,
    attempts: i32,
    refresh_balance: bool,
    refresh_power: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO onchain_refresh_task (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address, account,
            refresh_balance, refresh_power, reason, first_seen_block_number,
            last_seen_block_number, last_seen_block_timestamp, last_seen_transaction_hash,
            status, attempts, next_run_at, pending_after_lock, created_at, updated_at
         )
         VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, 'token-activity',
            10::NUMERIC(78, 0), 12::NUMERIC(78, 0), 12000::NUMERIC(78, 0),
            '0xtask', $10, $11, 0::NUMERIC(78, 0), false, 10000::NUMERIC(78, 0),
            10000::NUMERIC(78, 0)
         )",
    )
    .bind(task_id)
    .bind(contract_set_id)
    .bind(chain_id)
    .bind(dao_code)
    .bind(governor)
    .bind(token)
    .bind(account)
    .bind(refresh_balance)
    .bind(refresh_power)
    .bind(status)
    .bind(attempts)
    .execute(pool)
    .await?;

    Ok(())
}

async fn seed_deferred_task(
    pool: &PgPool,
    task_id: &str,
    account: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO onchain_refresh_deferred_candidate (
            id, contract_set_id, chain_id, dao_code, governor_address, token_address, account,
            refresh_balance, refresh_power, reason, first_seen_block_number,
            last_seen_block_number, last_seen_block_timestamp, last_seen_transaction_hash,
            next_run_at, created_at, updated_at
         )
         VALUES (
            $1, 'demo-dao', 46, 'demo-dao', $2, $3, $4,
            false, true, 'token-activity', 10::NUMERIC(78, 0),
            12::NUMERIC(78, 0), 12000::NUMERIC(78, 0), '0xdeferred',
            0::NUMERIC(78, 0), 10000::NUMERIC(78, 0), 10000::NUMERIC(78, 0)
         )",
    )
    .bind(task_id)
    .bind(GOVERNOR)
    .bind(TOKEN)
    .bind(account)
    .execute(pool)
    .await?;

    Ok(())
}

async fn contributor_values(
    pool: &PgPool,
    account: &str,
) -> Result<(String, Option<String>), sqlx::Error> {
    let row = sqlx::query(
        "SELECT power::TEXT AS power, balance::TEXT AS balance
         FROM contributor
         WHERE id = $1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;

    Ok((
        row.get::<String, _>("power"),
        row.get::<Option<String>, _>("balance"),
    ))
}

async fn contributor_values_by_scope(
    pool: &PgPool,
    contract_set_id: &str,
    account: &str,
) -> Result<(String, Option<String>), sqlx::Error> {
    let row = sqlx::query(
        "SELECT power::TEXT AS power, balance::TEXT AS balance
         FROM contributor
         WHERE contract_set_id = $1 AND id = $2",
    )
    .bind(contract_set_id)
    .bind(account)
    .fetch_one(pool)
    .await?;

    Ok((
        row.get::<String, _>("power"),
        row.get::<Option<String>, _>("balance"),
    ))
}

async fn assert_contributor_delegate_counts(
    pool: &PgPool,
    account: &str,
    all: i32,
    effective: i32,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT delegates_count_all, delegates_count_effective
         FROM contributor
         WHERE contract_set_id = 'demo-dao' AND id = $1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<i32, _>("delegates_count_all"), all);
    assert_eq!(row.get::<i32, _>("delegates_count_effective"), effective);

    Ok(())
}

async fn data_metric_values_by_scope(
    pool: &PgPool,
    contract_set_id: &str,
) -> Result<(String, Option<i32>), sqlx::Error> {
    let row = sqlx::query(
        "SELECT power_sum::TEXT AS power_sum, member_count
         FROM data_metric
         WHERE contract_set_id = $1",
    )
    .bind(contract_set_id)
    .fetch_one(pool)
    .await?;

    Ok((
        row.get::<String, _>("power_sum"),
        row.get::<Option<i32>, _>("member_count"),
    ))
}

async fn assert_completed_task(
    pool: &PgPool,
    task_id: &str,
    attempts: i32,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT
            status,
            attempts,
            error,
            locked_at::TEXT AS locked_at,
            locked_by,
            processed_at::TEXT AS processed_at
         FROM onchain_refresh_task
         WHERE id = $1",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("status"), "completed");
    assert_eq!(row.get::<i32, _>("attempts"), attempts);
    assert_eq!(row.get::<Option<String>, _>("error"), None);
    assert_eq!(row.get::<Option<String>, _>("locked_at"), None);
    assert_eq!(row.get::<Option<String>, _>("locked_by"), None);
    assert!(row.get::<Option<String>, _>("processed_at").is_some());

    Ok(())
}

async fn assert_failed_task_error_contains(
    pool: &PgPool,
    task_id: &str,
    expected_error: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT status, attempts, error
         FROM onchain_refresh_task
         WHERE id = $1",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("status"), "failed");
    assert_eq!(row.get::<i32, _>("attempts"), 1);
    assert!(
        row.get::<Option<String>, _>("error")
            .expect("error")
            .contains(expected_error)
    );

    Ok(())
}

async fn task_error(pool: &PgPool, task_id: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query("SELECT error FROM onchain_refresh_task WHERE id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .map(|row| row.get("error"))
}

async fn assert_task_status(
    pool: &PgPool,
    task_id: &str,
    expected_status: &str,
    expected_attempts: i32,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT status, attempts
         FROM onchain_refresh_task
         WHERE id = $1",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("status"), expected_status);
    assert_eq!(row.get::<i32, _>("attempts"), expected_attempts);

    Ok(())
}

async fn assert_task_refresh_flags(
    pool: &PgPool,
    task_id: &str,
    expected_refresh_balance: bool,
    expected_refresh_power: bool,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT refresh_balance, refresh_power
         FROM onchain_refresh_task
         WHERE id = $1",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await?;

    assert_eq!(
        row.get::<bool, _>("refresh_balance"),
        expected_refresh_balance
    );
    assert_eq!(row.get::<bool, _>("refresh_power"), expected_refresh_power);

    Ok(())
}

async fn idle_transaction_count(_pool: &PgPool) -> Result<i64, sqlx::Error> {
    let database_url = env::var("DEGOV_INDEXER_TEST_DATABASE_URL").map_err(|error| {
        sqlx::Error::Configuration(
            format!("DEGOV_INDEXER_TEST_DATABASE_URL is required: {error}").into(),
        )
    })?;
    let probe_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await?;
    let row = sqlx::query(
        "SELECT count(*)::BIGINT AS count
         FROM pg_stat_activity
         WHERE datname = current_database()
           AND pid <> pg_backend_pid()
           AND state = 'idle in transaction'",
    )
    .fetch_one(&probe_pool)
    .await?;

    Ok(row.get("count"))
}

async fn assert_data_metric(
    pool: &PgPool,
    power_sum: &str,
    member_count: i32,
    votes_count: i32,
) -> Result<(), sqlx::Error> {
    assert_data_metric_counts(
        pool,
        power_sum,
        member_count,
        member_count,
        member_count,
        votes_count,
    )
    .await
}

async fn assert_data_metric_counts(
    pool: &PgPool,
    power_sum: &str,
    contributor_count: i32,
    holders_count: i32,
    member_count: i32,
    votes_count: i32,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT power_sum::TEXT AS power_sum, contributor_count, holders_count, member_count,
                votes_count
         FROM data_metric
         WHERE chain_id = 46 AND governor_address = $1 AND dao_code = 'demo-dao'",
    )
    .bind(GOVERNOR)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("power_sum"), power_sum);
    assert_eq!(row.get::<i32, _>("contributor_count"), contributor_count);
    assert_eq!(row.get::<i32, _>("holders_count"), holders_count);
    assert_eq!(row.get::<i32, _>("member_count"), member_count);
    assert_eq!(row.get::<i32, _>("votes_count"), votes_count);

    Ok(())
}

async fn assert_power_checkpoint(
    pool: &PgPool,
    account: &str,
    previous_power: &str,
    new_power: &str,
    delta: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT previous_power::TEXT AS previous_power, new_power::TEXT AS new_power,
                delta::TEXT AS delta, source, cause, block_number::TEXT AS block_number,
                block_timestamp::TEXT AS block_timestamp, transaction_hash
         FROM vote_power_checkpoint
         WHERE account = $1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("previous_power"), previous_power);
    assert_eq!(row.get::<String, _>("new_power"), new_power);
    assert_eq!(row.get::<String, _>("delta"), delta);
    assert_eq!(row.get::<String, _>("source"), "getVotes");
    assert_eq!(row.get::<String, _>("cause"), "onchain-refresh");
    assert_eq!(row.get::<String, _>("block_number"), "12");
    assert_eq!(row.get::<String, _>("block_timestamp"), "12000");
    assert_eq!(row.get::<String, _>("transaction_hash"), "onchain-refresh");

    Ok(())
}

async fn assert_power_checkpoint_source(
    pool: &PgPool,
    account: &str,
    source: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT source
         FROM vote_power_checkpoint
         WHERE account = $1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("source"), source);

    Ok(())
}

async fn assert_balance_checkpoint(
    pool: &PgPool,
    account: &str,
    previous_balance: &str,
    new_balance: &str,
    delta: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT previous_balance::TEXT AS previous_balance,
                new_balance::TEXT AS new_balance, delta::TEXT AS delta, source, cause,
                block_number::TEXT AS block_number, block_timestamp::TEXT AS block_timestamp,
                transaction_hash
         FROM token_balance_checkpoint
         WHERE account = $1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("previous_balance"), previous_balance);
    assert_eq!(row.get::<String, _>("new_balance"), new_balance);
    assert_eq!(row.get::<String, _>("delta"), delta);
    assert_eq!(row.get::<String, _>("source"), "balanceOf");
    assert_eq!(row.get::<String, _>("cause"), "onchain-refresh");
    assert_eq!(row.get::<String, _>("block_number"), "12");
    assert_eq!(row.get::<String, _>("block_timestamp"), "12000");
    assert_eq!(row.get::<String, _>("transaction_hash"), "onchain-refresh");

    Ok(())
}

async fn assert_table_count(pool: &PgPool, table: &str, expected: i64) -> Result<(), sqlx::Error> {
    let count: i64 = sqlx::query(AssertSqlSafe(format!("SELECT count(*)::BIGINT FROM {table}")))
        .fetch_one(pool)
        .await?
        .get(0);

    assert_eq!(count, expected);

    Ok(())
}

async fn assert_delegate_overlay(
    pool: &PgPool,
    delegator: &str,
    delegate: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    assert_delegate_overlay_with_scope(pool, "scope-46", delegator, delegate, power).await
}

async fn assert_delegate_overlay_with_scope(
    pool: &PgPool,
    contract_set_id: &str,
    delegator: &str,
    delegate: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT delegator, delegate, power::TEXT AS power, source, status,
                segment_id, anchor_block_number::TEXT AS anchor_block_number,
                anchor_block_timestamp::TEXT AS anchor_block_timestamp
         FROM degov_provisional_delegate_power_overlay
         WHERE contract_set_id = $1
           AND delegator = $2
           AND delegate = $3",
    )
    .bind(contract_set_id)
    .bind(delegator)
    .bind(delegate)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("delegator"), delegator);
    assert_eq!(row.get::<String, _>("delegate"), delegate);
    assert_eq!(row.get::<String, _>("power"), power);
    assert_eq!(row.get::<String, _>("source"), "live-onchain");
    assert_eq!(row.get::<String, _>("status"), "available");
    assert_eq!(row.get::<Option<String>, _>("segment_id"), None);
    assert_eq!(
        row.get::<Option<String>, _>("anchor_block_number"),
        Some("12".to_owned())
    );
    assert_eq!(
        row.get::<Option<String>, _>("anchor_block_timestamp"),
        Some("12000".to_owned())
    );

    Ok(())
}

async fn assert_final_delegate(
    pool: &PgPool,
    delegator: &str,
    delegate: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT from_delegate, to_delegate, power::TEXT AS power
         FROM delegate
         WHERE contract_set_id = 'demo-dao'
           AND from_delegate = $1
           AND to_delegate = $2
           AND is_current = TRUE",
    )
    .bind(delegator)
    .bind(delegate)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("from_delegate"), delegator);
    assert_eq!(row.get::<String, _>("to_delegate"), delegate);
    assert_eq!(row.get::<String, _>("power"), power);

    Ok(())
}

async fn assert_final_delegate_mapping(
    pool: &PgPool,
    delegator: &str,
    delegate: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        r#"SELECT "from", "to", power::TEXT AS power
         FROM delegate_mapping
         WHERE contract_set_id = 'demo-dao' AND id = $1"#,
    )
    .bind(delegator)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("from"), delegator);
    assert_eq!(row.get::<String, _>("to"), delegate);
    assert_eq!(row.get::<String, _>("power"), power);

    Ok(())
}

async fn assert_contributor_overlay(
    pool: &PgPool,
    account: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    assert_contributor_overlay_with_scope(pool, "demo-dao", account, power).await
}

async fn assert_contributor_overlay_with_scope(
    pool: &PgPool,
    contract_set_id: &str,
    account: &str,
    power: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT account, power::TEXT AS power, source, status, anchor_block_number::TEXT AS anchor_block_number
         FROM degov_provisional_contributor_power_overlay
         WHERE contract_set_id = $1 AND account = $2",
    )
    .bind(contract_set_id)
    .bind(account)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("account"), account);
    assert_eq!(row.get::<String, _>("power"), power);
    assert_eq!(row.get::<String, _>("source"), "live-onchain");
    assert_eq!(row.get::<String, _>("status"), "available");
    assert_eq!(row.get::<String, _>("anchor_block_number"), "12");

    Ok(())
}

async fn assert_contributor_overlay_balance(
    pool: &PgPool,
    account: &str,
    balance: &str,
) -> Result<(), sqlx::Error> {
    let row = sqlx::query(
        "SELECT account, balance::TEXT AS balance
         FROM degov_provisional_contributor_power_overlay
         WHERE contract_set_id = 'demo-dao' AND account = $1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;

    assert_eq!(row.get::<String, _>("account"), account);
    assert_eq!(row.get::<String, _>("balance"), balance);

    Ok(())
}

async fn seed_contributor_overlay_with_balance(
    pool: &PgPool,
    account: &str,
    power: &str,
    balance: Option<&str>,
) -> Result<(), sqlx::Error> {
    seed_contributor_overlay_with_scope_and_balance(
        pool, "demo-dao", 46, "demo-dao", GOVERNOR, TOKEN, account, power, balance,
    )
    .await
}

async fn seed_contributor_overlay_with_scope_and_balance(
    pool: &PgPool,
    contract_set_id: &str,
    chain_id: i32,
    dao_code: &str,
    governor_address: &str,
    token_address: &str,
    account: &str,
    power: &str,
    balance: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO degov_provisional_contributor_power_overlay (
             id, contract_set_id, chain_id, dao_code, governor_address, token_address,
             account, power, balance, delegates_count_all, delegates_count_effective, source,
             status, anchor_block_number, anchor_block_timestamp
         )
         VALUES (
             $1, $2, $3, $4, $5, $6, $7, $8::NUMERIC(78, 0),
             $9::NUMERIC(78, 0), 0, 0, 'live-onchain', 'available',
             12::NUMERIC(78, 0), 12000::NUMERIC(78, 0)
         )",
    )
    .bind(format!(
        "live-onchain:{contract_set_id}:{chain_id}:{governor_address}:{token_address}:{account}"
    ))
    .bind(contract_set_id)
    .bind(chain_id)
    .bind(dao_code)
    .bind(governor_address)
    .bind(token_address)
    .bind(account)
    .bind(power)
    .bind(balance)
    .execute(pool)
    .await?;

    Ok(())
}

async fn assert_scoped_checkpoint_count(
    pool: &PgPool,
    table: &str,
    account: &str,
    expected: i64,
) -> Result<(), sqlx::Error> {
    let count: i64 = sqlx::query(AssertSqlSafe(format!(
        "SELECT count(*)::BIGINT FROM {table} WHERE account = $1"
    )))
    .bind(account)
    .fetch_one(pool)
    .await?
    .get(0);

    assert_eq!(count, expected);

    Ok(())
}

fn unique_schema_name() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis();
    let sequence = SCHEMA_COUNTER.fetch_add(1, Ordering::Relaxed);

    format!(
        "degov_onchain_refresh_worker_test_{}_{}_{}",
        std::process::id(),
        millis,
        sequence
    )
}

fn database_url_with_search_path(database_url: &str, schema: &str) -> String {
    let separator = if database_url.contains('?') { '&' } else { '?' };
    format!("{database_url}{separator}options=-csearch_path%3D{schema}")
}

fn unix_time_millis_for_test() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[derive(Default)]
struct FakeTickClock {
    elapsed: Duration,
    step: Duration,
}

impl FakeTickClock {
    fn with_step(step: Duration) -> Self {
        Self {
            elapsed: Duration::ZERO,
            step,
        }
    }
}

impl OnchainRefreshTickClock for FakeTickClock {
    fn elapsed(&mut self) -> Duration {
        let elapsed = self.elapsed;
        self.elapsed += self.step;
        elapsed
    }
}

struct ScriptedTickRunner {
    reports: Vec<OnchainRefreshRunReport>,
    calls: Vec<usize>,
}

impl ScriptedTickRunner {
    fn new<const N: usize>(reports: [OnchainRefreshRunReport; N]) -> Self {
        Self {
            reports: reports.into_iter().rev().collect(),
            calls: Vec::new(),
        }
    }
}

impl OnchainRefreshTickRunner for ScriptedTickRunner {
    type Error = String;

    fn run_once(&mut self, max_tasks: usize) -> Result<OnchainRefreshRunReport, Self::Error> {
        self.calls.push(max_tasks);
        Ok(self.reports.pop().unwrap_or_default())
    }
}

#[derive(Default)]
struct FailingTickRunner;

impl OnchainRefreshTickRunner for FailingTickRunner {
    type Error = String;

    fn run_once(&mut self, _max_tasks: usize) -> Result<OnchainRefreshRunReport, Self::Error> {
        Err("mock tick failure".to_owned())
    }
}

const GOVERNOR: &str = "0x1111111111111111111111111111111111111111";
const GOVERNOR_TWO: &str = "0x3333333333333333333333333333333333333333";
const TOKEN: &str = "0x2222222222222222222222222222222222222222";
const TOKEN_TWO: &str = "0x4444444444444444444444444444444444444444";
const SCOPE_ONE: &str = "scope:timelock-a:erc20:dataset-a";
const SCOPE_TWO: &str = "scope:timelock-b:erc721:dataset-b";
const ACCOUNT_ONE: &str = "0x0000000000000000000000000000000000000001";
const ACCOUNT_TWO: &str = "0x0000000000000000000000000000000000000002";
const ACCOUNT_THREE: &str = "0x0000000000000000000000000000000000000003";
