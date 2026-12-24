use super::*;
use laravel::db::Driver as DatabaseDriver;
#[cfg(feature = "postgres")]
use laravel::db::query;
use laravel_database::db::migrations::MigrationsInternals;

#[tokio::test]
async fn historical_authority_is_reserved_across_instances_and_attempts() {
    let harness = Harness::new(Driver::new(CreateMode::Success, VerifyMode::Success)).await;
    let request = order(ORDER_AMOUNT);
    harness
        .manager
        .create("reserve", None, &request)
        .await
        .unwrap();
    let evidence = ProviderReference::new("authoritative-terminal-closure").unwrap();
    harness
        .manager
        .confirm_closed("reserve", 1, PaymentState::Expired, &evidence)
        .await
        .unwrap();

    let (_app, connection) = test_database::connect(harness.database.config.clone()).await;
    let restarted_driver = Driver::new(CreateMode::Success, VerifyMode::Success);
    let mut registry = GatewayRegistry::default();
    registry
        .register("fixture", "provider_account_1", restarted_driver.clone())
        .unwrap();
    let peer = PaymentManager::new(connection, registry, Some("fixture".into())).unwrap();
    assert!(matches!(
        peer.start_attempt("reserve", "replacement", None, &request)
            .await,
        Err(PaymentError::DatabaseConstraint)
    ));
    assert_eq!(
        peer.start_attempt("reserve", "replacement", None, &request)
            .await
            .unwrap()
            .state,
        PaymentState::Unknown
    );
    assert_eq!(restarted_driver.0.create_calls.load(Ordering::SeqCst), 1);
    let old = PaymentId::parse("offline-1").unwrap();
    assert!(matches!(
        peer.recover_authority("reserve", &old).await,
        Err(PaymentError::DatabaseConstraint)
    ));
    let replacement = PaymentId::parse("recovered-from-original-account").unwrap();
    peer.recover_authority("reserve", &replacement)
        .await
        .unwrap();
    let history = peer.checkout_attempts("reserve").await.unwrap();
    assert_eq!(history[0].transaction.as_ref().unwrap().authority, old);
    assert_eq!(
        history[1].transaction.as_ref().unwrap().authority,
        replacement
    );
}

#[tokio::test]
async fn checkout_lock_conflict_is_typed_and_does_not_dispatch() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Success);
    let harness = Harness::new(driver.clone()).await;
    let request = order(ORDER_AMOUNT);
    harness
        .manager
        .prepare("locked", None, &request)
        .await
        .unwrap();
    let lock_timeout = match harness.connection.driver() {
        DatabaseDriver::Postgres => "SET lock_timeout = '200ms'",
        DatabaseDriver::Sqlite => "PRAGMA busy_timeout = 200",
        _ => unreachable!("only the supported test backends are selected"),
    };
    let (_peer_app, peer_connection) =
        test_database::connect(harness.database.config.clone().initialize(lock_timeout)).await;
    let manager = PaymentManager::new(
        peer_connection,
        harness.registry.clone(),
        Some("fixture".into()),
    )
    .unwrap();
    let mut lock = harness.connection.begin().await.unwrap();
    lock.query(
        "UPDATE iran_payment_transactions SET revision = revision WHERE order_key = 'locked'",
    )
    .update()
    .await
    .unwrap();

    assert!(matches!(
        manager.create("locked", None, &request).await,
        Err(PaymentError::DatabaseConflict)
    ));
    assert_eq!(driver.0.create_calls.load(Ordering::SeqCst), 0);
    lock.rollback().await.unwrap();
    assert_eq!(
        manager
            .create("locked", None, &request)
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    assert_eq!(driver.0.create_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn redirect_requires_the_original_gateway_account() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Success);
    let harness = Harness::new(driver.clone()).await;
    harness
        .manager
        .create("redirect", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let mut registry = GatewayRegistry::default();
    registry
        .register("fixture", "different_gateway_account", driver)
        .unwrap();
    let (_app, connection) = test_database::connect(harness.database.config.clone()).await;
    let peer = PaymentManager::new(connection, registry, Some("fixture".into())).unwrap();
    assert_eq!(
        peer.redirect("redirect").await,
        Err(PaymentError::GatewayBindingChanged)
    );
    assert!(matches!(
        peer.create("redirect", None, &order(ORDER_AMOUNT)).await,
        Err(PaymentError::GatewayBindingChanged)
    ));
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_connection_termination_rolls_back_fulfillment_and_outbox() {
    if std::env::var("IRAN_PAYMENT_TEST_BACKEND").as_deref() != Ok("postgres") {
        return;
    }
    let harness = Harness::new(Driver::new(CreateMode::Success, VerifyMode::Success)).await;
    let (_app, admin, peer) = harness.independent().await;
    harness
        .manager
        .create("lost", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    harness.manager.verify_payment("lost").await.unwrap();
    admin
        .query("CREATE TABLE example_fulfillment (order_key TEXT PRIMARY KEY)")
        .statement()
        .await
        .unwrap();
    let disconnector = admin.clone();
    let failed = harness
        .manager
        .fulfill_once("lost", move |tx| {
            Box::pin(async move {
                tx.query("INSERT INTO example_fulfillment VALUES ('lost')")
                    .statement()
                    .await?;
                let row = tx
                    .query("SELECT pg_backend_pid() AS pid")
                    .select_one()
                    .await?
                    .unwrap();
                let pid: i32 = row.try_get("pid")?;
                let terminated = query!(
                    disconnector,
                    "SELECT pg_terminate_backend({pid}, 5000) AS terminated"
                )
                .select_one()
                .await?
                .unwrap()
                .try_get::<bool>("terminated")?;
                assert!(terminated);
                tx.query("SELECT 1").select().await?;
                panic!("terminated connection remained usable");
            })
        })
        .await;
    assert!(matches!(
        failed,
        Err(PaymentError::DatabaseUnavailable | PaymentError::FulfillmentFailed)
    ));
    assert!(!peer.lookup("lost").await.unwrap().unwrap().fulfilled);
    assert!(
        admin
            .query("SELECT * FROM example_fulfillment")
            .select()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        peer.fulfill_once("lost", |tx| Box::pin(async move {
            tx.query("INSERT INTO example_fulfillment VALUES ('lost')")
                .statement()
                .await?;
            Ok(())
        }))
        .await
        .unwrap()
    );
    assert_eq!(
        admin
            .query("SELECT * FROM example_fulfillment")
            .select()
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn phase_three_upgrade_retains_checkout_and_fulfillment_history() {
    let harness = Harness::unmigrated(Driver::new(CreateMode::Success, VerifyMode::Success)).await;
    let registered = harness.app.resolve::<Migrations>().await;
    let historical = registered
        .by_name()
        .into_iter()
        .filter(|(name, _)| name.starts_with("2026_12_17") || name.starts_with("2026_12_18"))
        .map(|(_, migration)| *migration)
        .collect();
    let history = Migrations::__new(1, true, historical);
    let migrator = Migrator {
        connection: harness.connection.clone(),
        migrations: &history,
    };
    assert_eq!(migrator.migrate(|_| {}).await.unwrap(), 2);

    let manager = &harness.manager;
    manager
        .create("historical", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    manager.verify_payment("historical").await.unwrap();
    assert!(
        manager
            .fulfill_once("historical", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    let latest_event = manager
        .events("historical")
        .await
        .unwrap()
        .last()
        .unwrap()
        .id;
    let before = migrator.ran().await.unwrap();
    assert_eq!(harness.migrate().await, 2);
    assert_eq!(harness.migrate().await, 0);
    for (old, preserved) in before.iter().zip(migrator.ran().await.unwrap()) {
        assert_eq!(
            (old.name.as_str(), old.batch),
            (preserved.name.as_str(), preserved.batch)
        );
    }
    assert!(
        manager
            .intent("historical")
            .await
            .unwrap()
            .unwrap()
            .fulfilled
    );
    assert_eq!(
        manager
            .events("historical")
            .await
            .unwrap()
            .last()
            .unwrap()
            .id,
        latest_event
    );
    assert_eq!(
        manager.checkout_attempts("historical").await.unwrap()[0]
            .transaction
            .as_ref()
            .unwrap()
            .authority
            .as_str(),
        "offline-1"
    );
    assert_eq!(manager.attempts("historical").await.unwrap().len(), 2);
}
