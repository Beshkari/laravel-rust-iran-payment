use super::*;
use laravel_database::db::migrations::MigrationsInternals;
use laravel_rust_iran_payment::laravel::reconciliation::{
    Job, JobKey, JobKind, Reconciler, ReconciliationConfig, ReviewDecision,
};

fn config() -> ReconciliationConfig {
    ReconciliationConfig {
        enabled: true,
        pending_age_seconds: 0,
        default_rate_seconds: 0,
        backoff_seconds: 1,
        max_backoff_seconds: 4,
        max_attempts: 2,
        ..ReconciliationConfig::default()
    }
}
fn worker(manager: &PaymentManager) -> Reconciler {
    Reconciler::new(manager.clone(), config()).unwrap()
}
fn verify_key(key: &str, checkout_number: i64) -> JobKey {
    JobKey {
        order_key: key.into(),
        checkout_number,
        kind: JobKind::Verify,
        target_revision: 0,
    }
}
fn proof(value: &str) -> ProviderReference {
    ProviderReference::new(value).unwrap()
}
async fn due(connection: &Connection) {
    connection
        .query("UPDATE iran_payment_reconciliation_jobs SET due_at=0 WHERE status='scheduled'")
        .statement()
        .await
        .unwrap();
}
async fn expire_leases(connection: &Connection) {
    connection
        .query("UPDATE iran_payment_reconciliation_jobs SET lease_until=0 WHERE status='running'")
        .statement()
        .await
        .unwrap();
    connection
        .query("UPDATE iran_payment_transactions SET verify_until=0 WHERE verify_until IS NOT NULL")
        .statement()
        .await
        .unwrap();
}
async fn review(worker: &Reconciler) -> Job {
    let reviews = worker.reviews(None, 10).await.unwrap();
    assert_eq!(reviews.len(), 1);
    reviews[0].clone()
}

#[tokio::test]
async fn missing_callback_is_verified_by_one_of_two_independent_workers() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Success);
    let harness = Harness::new(driver.clone()).await;
    harness
        .manager
        .create("missing", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let disabled =
        Reconciler::new(harness.manager.clone(), ReconciliationConfig::default()).unwrap();
    assert_eq!(
        disabled.run_batch().await,
        Err(PaymentError::ReconciliationDisabled)
    );
    let (_app, _conn, peer) = harness.independent().await;
    let a = worker(&harness.manager);
    let b = worker(&peer);
    let (a_result, b_result) = tokio::join!(a.run_batch(), b.run_batch());
    a_result.unwrap();
    b_result.unwrap();
    let persisted = b.job(&verify_key("missing", 1)).await.unwrap().unwrap();
    assert_eq!(persisted.status, "completed");
    assert_eq!(
        peer.lookup("missing").await.unwrap().unwrap().state,
        PaymentState::Verified
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 1);
    assert!(!peer.lookup("missing").await.unwrap().unwrap().fulfilled);
}

#[tokio::test]
async fn nonrepeatable_verification_requires_audited_manual_proof() {
    let mut driver = Driver::new(CreateMode::Success, VerifyMode::Success);
    Arc::get_mut(&mut driver.0).unwrap().repeatable = false;
    let harness = Harness::new(driver.clone()).await;
    harness
        .manager
        .create("single", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let a = worker(&harness.manager);
    assert_eq!(a.run_batch().await.unwrap().manual_review, 1);
    let job = review(&a).await;
    assert_eq!(job.reason, "nonrepeatable_verification");
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 0);
    let authority = PaymentId::parse("offline-1").unwrap();
    let decision = |amount| ReviewDecision::ConfirmVerified {
        authority: authority.clone(),
        amount: Rial::new(amount).unwrap(),
        reference: proof("provider-verification-reference"),
    };
    assert!(matches!(
        a.resolve_review(
            &job,
            &proof("operator-1"),
            &proof("provider-evidence"),
            decision(1)
        )
        .await,
        Err(PaymentError::InvalidTransition)
    ));
    let (_app, _conn, peer) = harness.independent().await;
    let b = worker(&peer);
    let operator = proof("operator-1");
    let evidence = proof("provider-evidence");
    let (first, second) = tokio::join!(
        a.resolve_review(&job, &operator, &evidence, decision(ORDER_AMOUNT)),
        b.resolve_review(&job, &operator, &evidence, decision(ORDER_AMOUNT))
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let audit = a.resolution(&job.key).await.unwrap().unwrap();
    assert_eq!(audit.operator, operator);
    assert_eq!(audit.evidence, evidence);
    assert_eq!(
        peer.lookup("single").await.unwrap().unwrap().state,
        PaymentState::Verified
    );
    assert!(
        harness
            .connection
            .query("UPDATE iran_payment_reconciliation_resolutions SET decision='tampered'")
            .statement()
            .await
            .is_err()
    );
    assert!(
        harness
            .connection
            .query("DELETE FROM iran_payment_reconciliation_resolutions")
            .statement()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn timeout_retries_exhaust_without_declaring_failure() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Timeout);
    let harness = Harness::new(driver.clone()).await;
    harness
        .manager
        .create("timeout", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let a = worker(&harness.manager);
    assert_eq!(a.run_batch().await.unwrap().retried, 1);
    let first = a.job(&verify_key("timeout", 1)).await.unwrap().unwrap();
    assert!(first.due_at > first.updated_at);
    due(&harness.connection).await;
    assert_eq!(a.run_batch().await.unwrap().manual_review, 1);
    let job = review(&a).await;
    assert_eq!(job.reason, "retry_exhausted");
    assert_eq!(job.attempts, 2);
    assert_eq!(
        harness
            .manager
            .lookup("timeout")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Unknown
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 2);
    assert_eq!(a.run_batch().await.unwrap().claimed, 0);
}

#[tokio::test]
async fn uncertain_creation_is_never_recreated_and_authority_recovery_is_audited() {
    let driver = Driver::new(CreateMode::Timeout, VerifyMode::Success);
    let harness = Harness::new(driver.clone()).await;
    assert!(
        harness
            .manager
            .create("create", None, &order(ORDER_AMOUNT))
            .await
            .is_err()
    );
    let a = worker(&harness.manager);
    assert_eq!(a.run_batch().await.unwrap().manual_review, 1);
    let job = review(&a).await;
    assert_eq!(job.key.kind, JobKind::Create);
    assert_eq!(driver.0.create_calls.load(Ordering::SeqCst), 1);
    a.resolve_review(
        &job,
        &proof("operator"),
        &proof("provider-ledger"),
        ReviewDecision::RecoverAuthority(PaymentId::parse("original-authority").unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(a.run_batch().await.unwrap().completed, 1);
    assert_eq!(
        harness
            .manager
            .lookup("create")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(driver.0.create_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn expired_worker_and_verification_leases_fence_a_late_result() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Wait);
    let harness = Harness::new(driver.clone()).await;
    harness
        .manager
        .create("lease42", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let a = worker(&harness.manager);
    let (_app, conn, peer) = harness.independent().await;
    let b = worker(&peer);
    let (first, ()) = tokio::join!(a.run_batch(), async {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            driver.0.verify_started.notified(),
        )
        .await
        .unwrap();
        expire_leases(&conn).await;
        let result = b.run_batch().await.unwrap();
        assert_eq!(result.completed, 1);
        driver.0.verify_release.notify_one();
    });
    assert_eq!(first.unwrap().stale, 1);
    assert_eq!(
        peer.lookup("lease42").await.unwrap().unwrap().state,
        PaymentState::Verified
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        b.job(&verify_key("lease42", 1))
            .await
            .unwrap()
            .unwrap()
            .fence,
        2
    );
}

#[tokio::test]
async fn callback_race_and_storage_loss_after_response_recover_safely() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Wait);
    let harness = Harness::new(driver.clone()).await;
    harness
        .manager
        .create("loss42", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let a = worker(&harness.manager);
    let (_app, conn, peer) = harness.independent().await;
    let b = worker(&peer);
    let (first, ()) = tokio::join!(a.run_batch(), async {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            driver.0.verify_started.notified(),
        )
        .await
        .unwrap();
        assert_eq!(
            peer.handle_callback("loss42", "Authority=offline-1&Status=OK")
                .await
                .unwrap()
                .state,
            PaymentState::Pending
        );
        assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 1);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            harness.connection.close(),
        )
        .await
        .unwrap();
        driver.0.verify_release.notify_one();
    });
    assert_eq!(first.unwrap().storage_errors, 1);
    expire_leases(&conn).await;
    assert_eq!(b.run_batch().await.unwrap().completed, 1);
    assert_eq!(
        peer.lookup("loss42").await.unwrap().unwrap().state,
        PaymentState::Verified
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn stale_checkout_is_not_verified_and_discovery_is_bounded() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Timeout);
    let harness = Harness::new(driver.clone()).await;
    let request = order(ORDER_AMOUNT);
    harness
        .manager
        .create("retired", None, &request)
        .await
        .unwrap();
    let a = worker(&harness.manager);
    assert_eq!(a.run_batch().await.unwrap().retried, 1);
    harness
        .manager
        .confirm_closed(
            "retired",
            1,
            PaymentState::Expired,
            &proof("provider-closed"),
        )
        .await
        .unwrap();
    harness
        .manager
        .start_attempt("retired", "second", None, &request)
        .await
        .unwrap();
    due(&harness.connection).await;
    assert_eq!(a.run_batch().await.unwrap().completed, 1);
    assert_eq!(
        a.job(&verify_key("retired", 1))
            .await
            .unwrap()
            .unwrap()
            .status,
        "completed"
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 2);
    let cfg = ReconciliationConfig {
        batch_size: 1,
        concurrency: 1,
        ..config()
    };
    let bounded = Reconciler::new(harness.manager.clone(), cfg).unwrap();
    harness.manager.create("a", None, &request).await.unwrap();
    harness.manager.create("b", None, &request).await.unwrap();
    assert_eq!(bounded.run_batch().await.unwrap().discovered, 1);
    assert_eq!(bounded.run_batch().await.unwrap().discovered, 1);
}

#[tokio::test]
async fn migration_preserves_phase41_existing_payment() {
    let harness = Harness::unmigrated(Driver::new(CreateMode::Success, VerifyMode::Success)).await;
    let registered = harness.app.resolve::<Migrations>().await;
    let previous = Migrations::__new(
        1,
        true,
        registered
            .by_name()
            .into_iter()
            .filter(|(name, _)| !name.starts_with("2026_12_20"))
            .map(|(_, m)| *m)
            .collect(),
    );
    let migrator = Migrator {
        connection: harness.connection.clone(),
        migrations: &previous,
    };
    assert_eq!(migrator.migrate(|_| {}).await.unwrap(), 3);
    harness
        .manager
        .create("legacy42", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    assert_eq!(harness.migrate().await, 1);
    assert_eq!(harness.migrate().await, 0);
    assert_eq!(
        worker(&harness.manager)
            .run_batch()
            .await
            .unwrap()
            .completed,
        1
    );
    assert_eq!(
        harness
            .manager
            .lookup("legacy42")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Verified
    );
}

#[tokio::test]
async fn cli_disabled_by_default_and_continuous_worker_drains_on_shutdown() {
    use laravel::{console::Signal, testing::MakesConsoleRequests};
    let harness = Harness::new(Driver::new(CreateMode::Success, VerifyMode::Success)).await;
    harness
        .app
        .command("payment:reconcile")
        .await
        .assert_failed();
    let database = harness.database.config.clone();
    let registry = harness.registry.clone();
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("PAYMENT_RECONCILIATION_ENABLED", "true"),
            ("PAYMENT_DEFAULT_GATEWAY", "fixture"),
        ]))
        .with_providers(|providers| {
            providers.add(PaymentServiceProvider::with_registry(registry));
        })
        .with_config(move |cfg, _| {
            cfg.database.add_connection("payments", database);
            cfg.database.default = "payments".to_owned();
        })
        .create();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        app.command("payment:reconcile --continuous")
            .sends_signal(Signal::Interrupt),
    )
    .await
    .expect("continuous worker must drain and exit after signal");
    result.assert_successful();
}
