//! A complete offline Laravel Rust payment flow with an isolated SQLite writer.
use laravel::{
    Application,
    config::{Env, database::ConnectionConfig},
    db::{DatabaseManager, Migrations},
};
use laravel_database::db::migrations::Migrator;
use laravel_rust_iran_payment::{
    CreatePayment, DriverError, FinancialRequest, GatewayCapabilities, GatewayDriver,
    GatewayFuture, GatewayOperations, GatewayProtocol, Operation, OperationReceipt, PaymentGateway,
    PaymentSession, PaymentState, ProviderReference, ReferenceId, Rial, Verification,
    VerificationReceipt, VerifyPayment,
    laravel::{
        AttemptOutcome, GatewayRegistry, PaymentError, PaymentManager, PaymentServiceProvider,
        reconciliation::{Reconciler, ReviewDecision},
    },
    mock::MockGateway,
    zarinpal::Callback,
};
use std::{error::Error, sync::Arc};

/// Each registry entry has its own in-memory terminal. Confirmation here
/// simulates a separate settlement operation without contacting a PSP.
struct OfflineTerminal {
    gateway: Arc<MockGateway>,
    settlement_required: bool,
    repeatable_verification: bool,
}

impl GatewayDriver for OfflineTerminal {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Offline,
            repeatable_verification: self.repeatable_verification,
        }
    }

    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            settle: self.settlement_required,
            settlement_required: self.settlement_required,
            ..GatewayOperations::default()
        }
    }

    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move { Ok(self.gateway.create(request).await?) })
    }

    fn callback_allows_verification(
        &self,
        query: &str,
        payment: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        Callback::parse(query)
            .and_then(|callback| callback.should_verify(payment))
            .map_err(|_| DriverError::Callback)
    }

    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            Ok(match self.gateway.verify(request).await? {
                Verification::Verified { reference } => {
                    VerificationReceipt::Verified(provider_reference(reference)?)
                }
                Verification::AlreadyVerified { reference } => {
                    VerificationReceipt::AlreadyVerified(
                        reference.map(provider_reference).transpose()?,
                    )
                }
            })
        })
    }

    fn settle<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            if !self.settlement_required {
                return Err(DriverError::Unsupported(Operation::Settle));
            }
            let reference = request
                .transaction
                .reference
                .clone()
                .ok_or(DriverError::Unknown(None))?;
            Ok(OperationReceipt {
                reference: Some(reference),
            })
        })
    }
}

fn provider_reference(reference: ReferenceId) -> Result<ProviderReference, DriverError> {
    ProviderReference::new(reference.get().to_string()).map_err(|_| DriverError::Unknown(None))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let standard = Arc::new(MockGateway::default());
    let settlement = Arc::new(MockGateway::default());
    let mut registry = GatewayRegistry::default();
    registry.register(
        "standard",
        "offline_standard_terminal",
        OfflineTerminal {
            gateway: standard.clone(),
            settlement_required: false,
            repeatable_verification: true,
        },
    )?;
    registry.register(
        "settlement",
        "offline_settlement_terminal",
        OfflineTerminal {
            gateway: settlement.clone(),
            settlement_required: true,
            repeatable_verification: false,
        },
    )?;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("payments.sqlite");
    let database = ConnectionConfig::new(format!(
        "sqlite:{}?mode=rwc&busy_timeout=5000",
        path.to_string_lossy().replace('\\', "/")
    ));
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("PAYMENT_DB_CONNECTION", "payments"),
            ("PAYMENT_DEFAULT_GATEWAY", "standard"),
            ("PAYMENT_RECONCILIATION_ENABLED", "true"),
            ("PAYMENT_RECONCILIATION_MIN_AGE", "0"),
            ("PAYMENT_RECONCILIATION_RATE", "0"),
        ]))
        .with_providers(|providers| {
            providers.add(PaymentServiceProvider::with_registry(registry));
        })
        .with_config(move |config, _| {
            config.database.add_connection("payments", database);
            config.database.default = "payments".to_owned();
        })
        .create();
    app.boot().await?;
    let connection = app
        .resolve::<DatabaseManager>()
        .await
        .connection("payments")?;
    let migrations = app.resolve::<Migrations>().await;
    Migrator {
        connection: connection.clone(),
        migrations: &migrations,
    }
    .migrate(|_| {})
    .await?;
    connection
        .query("CREATE TABLE example_outbox (event TEXT PRIMARY KEY)")
        .statement()
        .await?;
    let payments = app.resolve::<PaymentManager>().await;
    let reconciler = app.resolve::<Reconciler>().await;
    let amount = Rial::new(250_000)?;
    let request = CreatePayment::new(
        amount,
        "Offline cart",
        "https://shop.example/payment/return",
    )?;

    // The default account receives the first checkout. A stable order key
    // deduplicates creation even if the application resubmits the request.
    let first = payments.create("cart-100", None, &request).await?;
    let authority = first.authority.ok_or("missing offline authority")?;
    assert_eq!(
        payments
            .create("cart-100", None, &request)
            .await?
            .authority
            .as_ref(),
        Some(&authority)
    );
    standard.mark_paid(&authority)?;
    assert_eq!(reconciler.run_batch().await?.completed, 1);
    assert_eq!(
        payments
            .lookup("cart-100")
            .await?
            .ok_or("missing cart")?
            .state,
        PaymentState::Verified
    );

    // The second account may issue the same opaque authority. The stored
    // account binding distinguishes the two checkouts.
    let second = payments
        .create("cart-101", Some("settlement"), &request)
        .await?;
    let authority = second.authority.ok_or("missing offline authority")?;
    let _browser_destination = payments.redirect("cart-101").await?;
    settlement.mark_paid(&authority)?;
    let query = format!("Status=OK&Authority={}", authority.as_str());
    assert_eq!(
        payments.handle_callback("cart-101", &query).await?.state,
        PaymentState::Verified
    );
    assert_eq!(
        payments
            .fulfill_once("cart-101", |_| Box::pin(async { Ok(()) }))
            .await,
        Err(PaymentError::NotVerified)
    );
    assert_eq!(
        payments.settle("cart-101", "confirm-101").await?.outcome,
        AttemptOutcome::Succeeded
    );
    assert!(
        payments
            .fulfill_once("cart-101", |tx| Box::pin(async move {
                tx.query("INSERT INTO example_outbox(event) VALUES ('cart-101.fulfilled')")
                    .statement()
                    .await?;
                Ok(())
            }))
            .await?
    );
    assert!(
        !payments
            .fulfill_once("cart-101", |_| Box::pin(async { Ok(()) }))
            .await?
    );

    // Simulate authoritative evidence from the offline terminal when the
    // application's earlier verification result did not reach its database.
    let third = payments
        .create("cart-102", Some("settlement"), &request)
        .await?;
    let authority = third.authority.ok_or("missing offline authority")?;
    settlement.mark_paid(&authority)?;
    let trusted = VerifyPayment::from_trusted_record(authority.clone(), amount);
    let Verification::Verified { reference } = settlement.verify(&trusted).await? else {
        return Err("unexpected offline verification status".into());
    };
    assert_eq!(reconciler.run_batch().await?.manual_review, 1);
    let review = reconciler
        .reviews(None, 1)
        .await?
        .into_iter()
        .next()
        .ok_or("missing review")?;
    reconciler
        .resolve_review(
            &review,
            &ProviderReference::new("offline-operator")?,
            &ProviderReference::new("offline-terminal-proof")?,
            ReviewDecision::ConfirmVerified {
                authority,
                amount,
                reference: provider_reference(reference)?,
            },
        )
        .await?;
    assert_eq!(
        payments
            .lookup("cart-102")
            .await?
            .ok_or("missing cart")?
            .state,
        PaymentState::Verified
    );
    assert_eq!(
        payments.settle("cart-102", "confirm-102").await?.outcome,
        AttemptOutcome::Succeeded
    );

    connection.close().await;
    println!("Offline migrations, callback, settlement, fulfillment, and recovery completed");
    Ok(())
}
