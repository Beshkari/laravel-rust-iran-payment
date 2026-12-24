use super::*;
use crate::{
    Rial, Toman,
    http::fixture::{order, record, response},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const TOKEN: &str = "vandarOpaque123";
const KEY: &str = "offline-vandar-secret";

fn driver(fixture: crate::http::provider::Fixture) -> VandarDriver {
    let mut driver = VandarDriver::new(VandarConfig::sandbox(KEY).unwrap()).unwrap();
    driver.transport.fixture = Some(fixture);
    driver
}

fn transaction(code: u8, amount: &str) -> Value {
    json!({"status":1,"amount":amount,"transId":123456789,"code":code})
}

fn verified(amount: &str) -> Value {
    json!({"status":1,"amount":amount,"realAmount":249500,"wage":"500","transId":123456789})
}

#[tokio::test]
async fn documented_wire_contract_and_callbacks() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let driver = driver(Arc::new(move |method, url, _, bytes| {
        assert_eq!(*method, Method::POST);
        let body: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(body["api_key"], KEY);
        observed.fetch_add(1, Ordering::SeqCst);
        let value = match url {
            "https://ipg.vandar.io/api/v3/send" => {
                assert_eq!(body["amount"], 250_000);
                assert_eq!(body["factorNumber"], "checkout-01");
                json!({"status":1,"token":TOKEN})
            }
            "https://ipg.vandar.io/api/v3/transaction" => {
                assert_eq!(body["token"], TOKEN);
                transaction(1, "250000")
            }
            "https://ipg.vandar.io/api/v3/verify" => {
                assert_eq!(body["token"], TOKEN);
                assert!(body.get("amount").is_none());
                verified("250000.00")
            }
            _ => panic!("unexpected route"),
        };
        Ok(response(200, value))
    }));
    let created = driver.create(&order()).await.unwrap();
    assert_eq!(created.payment_id().as_str(), TOKEN);
    assert_eq!(
        created.redirect_url().as_str(),
        format!("{HOST}/v3/{TOKEN}")
    );
    let trusted = record(TOKEN);
    assert!(
        driver
            .validate_callback(
                CallbackRequest::get("token=vandarOpaque123&payment_status=OK&amount=1"),
                &trusted
            )
            .unwrap()
    );
    assert!(
        !driver
            .validate_callback(
                CallbackRequest::get("token=vandarOpaque123&payment_status=FAILED"),
                &trusted
            )
            .unwrap()
    );
    for query in [
        "token=other&payment_status=OK",
        "token=vandarOpaque123&token=other&payment_status=OK",
        "token=vandarOpaque123",
    ] {
        assert_eq!(
            driver.validate_callback(CallbackRequest::get(query), &trusted),
            Err(DriverError::Callback)
        );
    }
    assert_eq!(
        driver.verify(&trusted).await.unwrap(),
        VerificationReceipt::Verified(ProviderReference::new("123456789").unwrap())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(!driver.capabilities().repeatable_verification);
    assert!(!driver.operations().cancel);
    assert_eq!(
        driver.validate_callback(
            CallbackRequest::new(
                CallbackPayload::PostForm("token=vandarOpaque123&payment_status=OK"),
                &[]
            ),
            &trusted
        ),
        Err(DriverError::Callback)
    );
    assert_eq!(
        Rial::try_from(Toman::new(25_000).unwrap()).unwrap(),
        trusted.original_amount()
    );
    let request = crate::FinancialRequest {
        transaction: TransactionRequest {
            payment: trusted,
            reference: None,
        },
        operation_key: "cancel-1".into(),
    };
    assert_eq!(
        driver.cancel(&request).await,
        Err(DriverError::Unsupported(Operation::Cancel))
    );
}

#[tokio::test]
async fn rejection_timeout_duplicate_and_amount_mismatch_fail_closed() {
    for (http, json) in [
        (400, json!({"status":0,"errors":["invalid API key"]})),
        (422, json!({"status":0,"errors":["invalid"]})),
    ] {
        let d = driver(Arc::new(move |_, _, _, _| Ok(response(http, json.clone()))));
        let error = d.create(&order()).await.unwrap_err();
        assert!(matches!(
            error,
            DriverError::Core(GatewayError::Rejected { .. })
        ));
        assert!(!format!("{error:?}").contains(KEY));
    }
    let timed_out = driver(Arc::new(|_, _, _, _| Err(Failure::Timeout)));
    assert!(matches!(
        timed_out.create(&order()).await,
        Err(DriverError::Core(GatewayError::Indeterminate {
            cause: Failure::Timeout,
            ..
        }))
    ));
    for json in [
        json!({"status":1,"token":"../bad"}),
        json!({"status":1}),
        json!({"unexpected":true}),
    ] {
        let d = driver(Arc::new(move |_, _, _, _| Ok(response(200, json.clone()))));
        assert!(d.create(&order()).await.is_err());
    }
    for (code, amount) in [
        (2, "250000"),
        (1, "250001"),
        (3, "250000"),
        (1, "250000.01"),
    ] {
        let d = driver(Arc::new(move |_, url, _, _| {
            assert!(url.ends_with("/transaction"));
            Ok(response(200, transaction(code, amount)))
        }));
        assert!(d.verify(&record(TOKEN)).await.is_err());
    }
    let d = driver(Arc::new(|_, url, _, _| {
        Ok(response(
            200,
            if url.ends_with("/verify") {
                verified("250001")
            } else {
                transaction(1, "250000")
            },
        ))
    }));
    assert!(matches!(
        d.verify(&record(TOKEN)).await,
        Err(DriverError::Core(GatewayError::Indeterminate { .. }))
    ));
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn durable_lifecycle_never_reconciles_one_shot_verification() {
    use crate::http::fixture::manager;
    use crate::{
        PaymentState,
        laravel::reconciliation::{Reconciler, ReconciliationConfig},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let driver = driver(Arc::new(move |_, url, _, body| {
        let value: Value = serde_json::from_slice(body).unwrap();
        requests.fetch_add(1, Ordering::SeqCst);
        Ok(response(
            200,
            if url.ends_with("/send") {
                assert_eq!(value["factorNumber"].as_str().unwrap().len(), 48);
                json!({"status":1,"token":TOKEN})
            } else if url.ends_with("/transaction") {
                transaction(1, "250000")
            } else {
                verified("250000.00")
            },
        ))
    }));
    let (_db, manager) = manager(driver).await;
    assert_eq!(
        manager
            .create("vandar-1", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    let reconciler = Reconciler::new(
        (*manager).clone(),
        ReconciliationConfig {
            enabled: true,
            pending_age_seconds: 0,
            default_rate_seconds: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let summary = reconciler.run_batch().await.unwrap();
    assert_eq!(summary.manual_review, 1);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let callback = CallbackRequest::get("token=vandarOpaque123&payment_status=OK&amount=1");
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert!(
        manager
            .fulfill_once("vandar-1", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert!(
        !manager
            .fulfill_once("vandar-1", |_| Box::pin(async {
                panic!("duplicate fulfillment")
            }))
            .await
            .unwrap()
    );
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn premature_callback_can_retry_only_after_durable_non_dispatch_proof() {
    use crate::{PaymentState, http::fixture::manager, laravel::AttemptOutcome};
    let count = Arc::new(AtomicUsize::new(0));
    let remote = count.clone();
    let driver = driver(Arc::new(move |_, url, _, _| {
        let index = remote.fetch_add(1, Ordering::SeqCst);
        match index {
            0 => {
                assert!(url.ends_with("/send"));
                Ok(response(200, json!({"status":1,"token":TOKEN})))
            }
            1 => {
                assert!(url.ends_with("/transaction"));
                Ok(response(
                    400,
                    json!({"status":0,"errors":["transaction unavailable"]}),
                ))
            }
            2 => {
                assert!(url.ends_with("/transaction"));
                Ok(response(200, transaction(1, "250000")))
            }
            3 => {
                assert!(url.ends_with("/verify"));
                Ok(response(200, verified("250000.00")))
            }
            _ => panic!("one-shot verification was replayed"),
        }
    }));
    let (_db, manager) = manager(driver).await;
    manager
        .create("vandar-premature", None, &order())
        .await
        .unwrap();
    let callback = CallbackRequest::get("token=vandarOpaque123&payment_status=OK");
    assert!(matches!(
        manager.handle_gateway_callback("fixture", callback).await,
        Err(crate::laravel::PaymentError::Gateway(DriverError::Core(
            GatewayError::VerificationNotDispatched { .. }
        )))
    ));
    let current = manager.lookup("vandar-premature").await.unwrap().unwrap();
    assert_eq!(current.state, PaymentState::Pending);
    let attempt = manager
        .attempts("vandar-premature")
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(attempt.outcome, AttemptOutcome::Rejected);
    assert_eq!(
        attempt.provider_code.unwrap().as_str(),
        "verification_not_dispatched"
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(count.load(Ordering::SeqCst), 4);
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn interrupted_one_shot_verification_is_never_reclaimed() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{Reconciler, ReconciliationConfig},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let remote = count.clone();
    let driver = driver(Arc::new(move |_, url, _, _| {
        let index = remote.fetch_add(1, Ordering::SeqCst);
        match index {
            0 => {
                assert!(url.ends_with("/send"));
                Ok(response(200, json!({"status":1,"token":TOKEN})))
            }
            1 => {
                assert!(url.ends_with("/transaction"));
                Ok(response(200, transaction(1, "250000")))
            }
            2 => {
                assert!(url.ends_with("/verify"));
                Err(Failure::Timeout)
            }
            _ => panic!("ambiguous verification was replayed"),
        }
    }));
    let (_db, manager) = manager(driver).await;
    manager
        .create("vandar-uncertain", None, &order())
        .await
        .unwrap();
    let callback = CallbackRequest::get("token=vandarOpaque123&payment_status=OK");
    assert!(matches!(
        manager.handle_gateway_callback("fixture", callback).await,
        Err(crate::laravel::PaymentError::Gateway(DriverError::Core(
            GatewayError::Indeterminate {
                cause: Failure::Timeout,
                ..
            }
        )))
    ));
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Unknown
    );
    let reconciler = Reconciler::new(
        (*manager).clone(),
        ReconciliationConfig {
            enabled: true,
            pending_age_seconds: 0,
            default_rate_seconds: 0,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(reconciler.run_batch().await.unwrap().manual_review, 1);
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn preflight_timeout_and_unpaid_observation_never_dispatch_mutation() {
    let d = driver(Arc::new(|_, url, _, _| {
        assert!(url.ends_with("/transaction"));
        Err(Failure::Timeout)
    }));
    assert_eq!(
        d.verify(&record(TOKEN)).await,
        Err(GatewayError::VerificationNotDispatched {
            cause: Failure::Timeout
        }
        .into())
    );
    let d = driver(Arc::new(|_, url, _, _| {
        assert!(url.ends_with("/transaction"));
        Ok(response(200, transaction(0, "250000")))
    }));
    assert_eq!(
        d.verify(&record(TOKEN)).await,
        Err(GatewayError::VerificationNotDispatched {
            cause: Failure::ProviderCode(0)
        }
        .into())
    );
    let d = driver(Arc::new(|_, url, _, _| {
        assert!(url.ends_with("/transaction"));
        Ok(response(200, transaction(4, "250000")))
    }));
    assert_eq!(
        d.verify(&record(TOKEN)).await,
        Err(unknown(Operation::Verify, Failure::ProviderCode(4)))
    );
}
