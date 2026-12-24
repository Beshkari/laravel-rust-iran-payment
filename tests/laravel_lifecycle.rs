#![cfg(feature = "laravel")]

use laravel::{
    Application,
    config::Env,
    container::Inject,
    db::{Connection, DatabaseManager, Migrations},
    testing::MakesHttpRequests,
};
use laravel_database::db::migrations::Migrator;
use laravel_rust_iran_payment::{
    CreatePayment, Failure, GatewayError, Operation, PaymentId, PaymentSession, Rial,
    VerifyPayment,
    laravel::{
        AttemptOutcome, DriverError, EventKind, GatewayCapabilities, GatewayDriver, GatewayFuture,
        GatewayProtocol, GatewayRegistry, PaymentConfig, PaymentError, PaymentManager,
        PaymentServiceProvider, PaymentState, ProviderReference, VerificationReceipt,
    },
    zarinpal::Callback,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use tokio::sync::Notify;
use url::Url;

#[path = "fixtures/database.rs"]
mod test_database;
use test_database::TestDatabase;

const SYNTHETIC_MERCHANT: &str = "00000000-0000-4000-8000-000000000001";
const ORDER_AMOUNT: u64 = 20_000;

struct Probe {
    create_calls: AtomicUsize,
    verify_calls: AtomicUsize,
    verify_started: Notify,
    verify_release: Notify,
    create_mode: CreateMode,
    verify_mode: VerifyMode,
    repeatable: bool,
}

#[derive(Clone, Copy)]
enum CreateMode {
    Success,
    Timeout,
    Reject,
}

#[derive(Clone, Copy)]
enum VerifyMode {
    Success,
    Wait,
    Duplicate,
    WrongAmount,
    Timeout,
}

#[derive(Clone)]
struct Driver(Arc<Probe>);

impl Driver {
    fn new(create_mode: CreateMode, verify_mode: VerifyMode) -> Self {
        Self(Arc::new(Probe {
            create_calls: AtomicUsize::new(0),
            verify_calls: AtomicUsize::new(0),
            verify_started: Notify::new(),
            verify_release: Notify::new(),
            create_mode,
            verify_mode,
            repeatable: true,
        }))
    }
}

impl GatewayDriver for Driver {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Soap,
            repeatable_verification: self.0.repeatable,
        }
    }

    fn create<'a>(&'a self, _: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            let count = self.0.create_calls.fetch_add(1, Ordering::SeqCst) + 1;
            match self.0.create_mode {
                CreateMode::Timeout => Err(timeout(Operation::Create)),
                CreateMode::Reject => Err(DriverError::Rejected(
                    ProviderReference::new("E-401").unwrap(),
                )),
                CreateMode::Success => Ok(PaymentSession::new(
                    PaymentId::parse(&format!("offline-{count}")).unwrap(),
                    Url::parse("https://checkout.invalid/pay").unwrap(),
                )),
            }
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            let index = self.0.verify_calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.original_amount().get(), ORDER_AMOUNT);
            let reference = ProviderReference::new("provider-reference/801").unwrap();
            match self.0.verify_mode {
                VerifyMode::Wait if index == 0 => {
                    self.0.verify_started.notify_one();
                    self.0.verify_release.notified().await;
                    Ok(VerificationReceipt::Verified(reference))
                }
                VerifyMode::Duplicate => Ok(VerificationReceipt::AlreadyVerified(Some(reference))),
                VerifyMode::WrongAmount => Err(GatewayError::Rejected {
                    operation: Operation::Verify,
                    reason: laravel_rust_iran_payment::Rejection::AmountMismatch,
                }
                .into()),
                VerifyMode::Timeout => Err(timeout(Operation::Verify)),
                VerifyMode::Wait | VerifyMode::Success => {
                    Ok(VerificationReceipt::Verified(reference))
                }
            }
        })
    }

    fn callback_allows_verification(
        &self,
        raw_query: &str,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        Callback::parse(raw_query)
            .and_then(|callback| callback.should_verify(request))
            .map_err(|_| DriverError::Callback)
    }
}

struct Harness {
    app: Application,
    manager: PaymentManager,
    connection: Connection,
    registry: GatewayRegistry,
    database: TestDatabase,
}

impl Harness {
    async fn new(driver: impl GatewayDriver) -> Self {
        let harness = Self::unmigrated(driver).await;
        assert_eq!(harness.migrate().await, 4);
        assert_eq!(harness.migrate().await, 0);
        harness
    }

    async fn unmigrated(driver: impl GatewayDriver) -> Self {
        let database = TestDatabase::new().await;
        let db_config = database.config.clone();
        let mut registry = GatewayRegistry::default();
        registry
            .register("fixture", "provider_account_1", driver)
            .unwrap();
        registry
            .register(
                "alternate",
                "provider_account_2",
                Driver::new(CreateMode::Success, VerifyMode::Success),
            )
            .unwrap();
        let provider = PaymentServiceProvider::with_registry(registry.clone());
        let keys = Env::from_iter([
            ("PAYMENT_ZARINPAL_GATEWAYS", "zarin_test,zarin_live"),
            ("PAYMENT_ZARIN_TEST_ENVIRONMENT", "sandbox"),
            ("PAYMENT_ZARIN_TEST_MERCHANT_ID", SYNTHETIC_MERCHANT),
            ("PAYMENT_ZARIN_LIVE_ENVIRONMENT", "production"),
            ("PAYMENT_ZARIN_LIVE_MERCHANT_ID", SYNTHETIC_MERCHANT),
            ("PAYMENT_DEFAULT_GATEWAY", "fixture"),
            ("PAYMENT_DB_CONNECTION", "payments"),
        ]);
        let app = Application::configure()
            .replace_env(keys)
            .with_providers(|providers| {
                providers.add(provider);
            })
            .with_config(move |cfg, _| {
                cfg.database.add_connection("payments", db_config);
                cfg.database.default = "payments".to_owned();
            })
            .with_routing(|routing, _| {
                routing.api(|route| {
                    route.get("/payment-di", injected);
                });
            })
            .create();
        app.boot().await.unwrap();
        let connection = app
            .resolve::<DatabaseManager>()
            .await
            .connection("payments")
            .unwrap();
        let manager = (*app.resolve::<PaymentManager>().await).clone();
        Self {
            app,
            manager,
            connection,
            registry,
            database,
        }
    }

    async fn independent(&self) -> (Application, Connection, PaymentManager) {
        let (app, connection) = test_database::connect(self.database.config.clone()).await;
        let manager = PaymentManager::new(
            connection.clone(),
            self.registry.clone(),
            Some("fixture".into()),
        )
        .unwrap();
        (app, connection, manager)
    }

    async fn migrate(&self) -> usize {
        let migrations = self.app.resolve::<Migrations>().await;
        Migrator {
            connection: self.connection.clone(),
            migrations: &migrations,
        }
        .migrate(|_| {})
        .await
        .unwrap()
    }
}

async fn injected(manager: Inject<PaymentManager>) -> &'static str {
    if manager.gateways().capabilities("zarin_test").is_some() {
        "registered"
    } else {
        "missing"
    }
}

fn order(amount: u64) -> CreatePayment {
    CreatePayment::new(
        Rial::new(amount).unwrap(),
        "Offline order",
        "https://shop.example/return",
    )
    .unwrap()
}
fn timeout(operation: Operation) -> DriverError {
    GatewayError::Indeterminate {
        operation,
        cause: Failure::Timeout,
    }
    .into()
}

#[tokio::test]
async fn provider_migrations_di_and_zarinpal_registry() {
    let harness = Harness::new(Driver::new(CreateMode::Success, VerifyMode::Success)).await;
    harness
        .app
        .get("/api/payment-di")
        .await
        .assert_ok()
        .assert_see("registered");
    let first = harness.app.resolve::<PaymentManager>().await;
    let second = harness.app.resolve::<PaymentManager>().await;
    assert!(std::ptr::eq(&*first, &*second));
    assert_eq!(
        first.gateways().capabilities("fixture").unwrap().protocol,
        GatewayProtocol::Soap
    );
    assert_eq!(
        first
            .gateways()
            .capabilities("zarin_test")
            .unwrap()
            .protocol,
        GatewayProtocol::Rest
    );
    assert_eq!(
        first
            .gateways()
            .capabilities("zarin_live")
            .unwrap()
            .protocol,
        GatewayProtocol::Rest
    );

    let stored = first
        .prepare("zarin", Some("zarin_test"), &order(ORDER_AMOUNT))
        .await
        .unwrap();
    assert_eq!(stored.state, PaymentState::Created);
    assert_eq!(
        first.cancel("zarin").await.unwrap().state,
        PaymentState::Cancelled
    );
    assert_eq!(
        first
            .create("zarin", Some("zarin_test"), &order(ORDER_AMOUNT))
            .await
            .unwrap()
            .state,
        PaymentState::Cancelled
    );
    first
        .prepare("expires", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    assert_eq!(
        first.expire("expires").await.unwrap().state,
        PaymentState::Expired
    );
    assert!(first.attempts("zarin").await.unwrap().is_empty());
    assert_eq!(
        first.events("zarin").await.unwrap().last().unwrap().kind,
        EventKind::Closed
    );
    assert!(
        !format!("{:?}", harness.app.config().section::<PaymentConfig>())
            .contains(SYNTHETIC_MERCHANT)
    );
}

#[tokio::test]
async fn one_creation_one_verification_and_one_atomic_fulfillment() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Wait);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    let (_peer_app, _peer_connection, peer) = harness.independent().await;
    let request = order(ORDER_AMOUNT);
    let (a, b) = tokio::join!(
        manager.create("same", None, &request),
        peer.create("same", None, &request)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(driver.0.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager.redirect("same").await.unwrap().host_str(),
        Some("checkout.invalid")
    );
    assert_eq!(
        manager.create("same", None, &order(1)).await.unwrap_err(),
        PaymentError::IdempotencyConflict
    );
    assert_eq!(
        manager
            .create("same", Some("alternate"), &request)
            .await
            .unwrap_err(),
        PaymentError::IdempotencyConflict
    );
    assert_eq!(
        manager
            .handle_callback("same", "Authority=wrong&Status=OK")
            .await
            .unwrap_err(),
        PaymentError::Gateway(DriverError::Callback)
    );
    assert_eq!(
        manager
            .handle_callback("same", "Authority=offline-1&Status=NOK")
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    let callback = "Authority=offline-1&Status=OK&amount=1";
    let (verified, _) = tokio::join!(manager.handle_callback("same", callback), async {
        driver.0.verify_started.notified().await;
        assert_eq!(
            peer.handle_callback("same", callback).await.unwrap().state,
            PaymentState::Pending
        );
        driver.0.verify_release.notify_one();
    });
    let payment = verified.unwrap();
    assert_eq!(
        payment.reference.unwrap().as_str(),
        "provider-reference/801"
    );
    assert_eq!(
        manager
            .handle_callback("same", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 1);

    harness
        .connection
        .query("CREATE TABLE example_fulfillment (order_key TEXT NOT NULL)")
        .statement()
        .await
        .unwrap();
    let failure = manager
        .fulfill_once("same", |tx| {
            Box::pin(async move {
                tx.query("INSERT INTO example_fulfillment VALUES ('same')")
                    .statement()
                    .await?;
                Err(std::io::Error::other("deliberate rollback").into())
            })
        })
        .await;
    assert_eq!(failure, Err(PaymentError::FulfillmentFailed));
    let (a, b) = tokio::join!(
        manager.fulfill_once("same", write_fulfillment),
        peer.fulfill_once("same", write_fulfillment)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    let rows = harness
        .connection
        .query("SELECT * FROM example_fulfillment")
        .select()
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        manager
            .events("same")
            .await
            .unwrap()
            .iter()
            .filter(|event| event.kind == EventKind::Fulfilled)
            .count(),
        1
    );
    assert_eq!(manager.attempts("same").await.unwrap().len(), 2);
}

fn write_fulfillment<'a>(
    tx: &'a mut laravel::db::Transaction<'static>,
) -> laravel_rust_iran_payment::laravel::FulfillmentFuture<'a> {
    Box::pin(async move {
        tx.query("INSERT INTO example_fulfillment VALUES ('same')")
            .statement()
            .await?;
        Ok(())
    })
}

#[tokio::test]
async fn uncertain_creation_persists_without_retry_or_failover_and_can_be_reconciled() {
    let driver = Driver::new(CreateMode::Timeout, VerifyMode::Duplicate);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    assert_eq!(
        manager
            .create("uncertain", None, &order(ORDER_AMOUNT))
            .await
            .unwrap_err(),
        PaymentError::Gateway(timeout(Operation::Create))
    );
    let independent_db = DatabaseManager::new(&harness.app.config().database, ".");
    let reopened = PaymentManager::new(
        independent_db.connection("payments").unwrap(),
        harness.registry.clone(),
        Some("alternate".into()),
    )
    .unwrap();
    assert_eq!(
        reopened
            .create("uncertain", None, &order(ORDER_AMOUNT))
            .await
            .unwrap()
            .state,
        PaymentState::Unknown
    );
    assert_eq!(
        reopened.reconcile("uncertain").await.unwrap_err(),
        PaymentError::RecoveryRequired
    );
    assert_eq!(driver.0.create_calls.load(Ordering::SeqCst), 1);
    let stored = reopened
        .recover_authority("uncertain", &PaymentId::parse("trusted-id").unwrap())
        .await
        .unwrap();
    assert_eq!(stored.state, PaymentState::Unknown);
    assert_eq!(stored.gateway, "fixture");
    let mut rotated_registry = GatewayRegistry::default();
    rotated_registry
        .register("fixture", "changed_account", driver.clone())
        .unwrap();
    let rotated = PaymentManager::new(
        independent_db.connection("payments").unwrap(),
        rotated_registry,
        Some("fixture".into()),
    )
    .unwrap();
    assert_eq!(
        rotated.reconcile("uncertain").await.unwrap_err(),
        PaymentError::GatewayBindingChanged
    );
    assert_eq!(
        reopened.reconcile("uncertain").await.unwrap().state,
        PaymentState::Verified
    );
    assert_eq!(
        reopened
            .attempts("uncertain")
            .await
            .unwrap()
            .last()
            .unwrap()
            .outcome,
        AttemptOutcome::Duplicate
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn rejects_amount_mismatch_distinguishes_timeout_and_persists_provider_errors() {
    for mode in [VerifyMode::WrongAmount, VerifyMode::Timeout] {
        let harness = Harness::new(Driver::new(CreateMode::Success, mode)).await;
        let manager = &harness.manager;
        manager
            .create("negative", None, &order(ORDER_AMOUNT))
            .await
            .unwrap();
        let result = manager.reconcile("negative").await;
        assert!(matches!(result, Err(PaymentError::Gateway(_))));
        assert_eq!(
            manager.lookup("negative").await.unwrap().unwrap().state,
            PaymentState::Unknown
        );
        let attempts = manager.attempts("negative").await.unwrap();
        assert_eq!(
            attempts[1].outcome,
            match mode {
                VerifyMode::WrongAmount => AttemptOutcome::Rejected,
                _ => AttemptOutcome::Unknown,
            }
        );
    }
    let harness = Harness::new(Driver::new(CreateMode::Reject, VerifyMode::Success)).await;
    assert!(
        harness
            .manager
            .create("rejected", None, &order(ORDER_AMOUNT))
            .await
            .is_err()
    );
    assert_eq!(
        harness
            .manager
            .lookup("rejected")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Failed
    );
    let attempts = harness.manager.attempts("rejected").await.unwrap();
    assert_eq!(
        attempts[0].provider_code.as_ref().unwrap().as_str(),
        "E-401"
    );
    assert!(!format!("{attempts:?}").contains("E-401"));
}

#[tokio::test]
async fn expired_attempt_is_fenced_and_connection_savepoints_cannot_start_gateway_calls() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Wait);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    let (_peer_app, peer_connection, peer) = harness.independent().await;
    harness
        .connection
        .transaction(async |_| {
            assert_eq!(
                manager
                    .create("inside", None, &order(ORDER_AMOUNT))
                    .await
                    .unwrap_err(),
                PaymentError::NestedTransaction
            );
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(driver.0.create_calls.load(Ordering::SeqCst), 0);
    manager
        .create("lease", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let (first, _) = tokio::join!(manager.reconcile("lease"), async {
        driver.0.verify_started.notified().await;
        peer_connection
            .query(
                "UPDATE iran_payment_transactions SET verify_until = 1 WHERE order_key = 'lease'",
            )
            .statement()
            .await
            .unwrap();
        assert_eq!(
            peer.reconcile("lease").await.unwrap().state,
            PaymentState::Verified
        );
        driver.0.verify_release.notify_one();
    });
    assert_eq!(first.unwrap().state, PaymentState::Verified);
    let attempts = manager.attempts("lease").await.unwrap();
    assert_eq!(attempts[1].outcome, AttemptOutcome::Unknown);
    assert_eq!(attempts[2].outcome, AttemptOutcome::Succeeded);
}

#[tokio::test]
async fn callback_cannot_repeat_a_nonrepeatable_driver() {
    let mut driver = Driver::new(CreateMode::Success, VerifyMode::Timeout);
    Arc::get_mut(&mut driver.0).unwrap().repeatable = false;
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    manager
        .create("nonrepeatable", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let callback = "Authority=offline-1&Status=OK";
    assert!(
        manager
            .handle_callback("nonrepeatable", callback)
            .await
            .is_err()
    );
    assert_eq!(
        manager
            .handle_callback("nonrepeatable", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Unknown
    );
    assert_eq!(
        manager.reconcile("nonrepeatable").await.unwrap_err(),
        PaymentError::ReconciliationUnsupported
    );
    assert_eq!(driver.0.verify_calls.load(Ordering::SeqCst), 1);
}

#[path = "fixtures/phase3.rs"]
mod phase3;

#[path = "fixtures/phase41.rs"]
mod phase41;

#[path = "fixtures/phase42.rs"]
mod phase42;
