use super::*;
use crate::{
    CallbackPayload, Rial,
    http::{
        fixture::{order, record, response},
        provider::Fixture,
    },
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const ID: &str = "123456789012345";
fn trusted() -> VerifyPayment {
    record(ID).with_order_id("checkout-01").unwrap()
}
fn test_driver(config: SepalConfig, fixture: Fixture) -> SepalDriver {
    let mut driver = SepalDriver::new(config).unwrap();
    driver.transport.fixture = Some(fixture);
    driver
}
fn sandbox(fixture: Fixture) -> SepalDriver {
    test_driver(SepalConfig::sandbox("test-key").unwrap(), fixture)
}
fn observed(invoice: &str, state: i32, amount: u64) -> Value {
    json!({"status":true,"items":[{"payment_number":ID,"invoice_number":invoice,"amount":amount,"state":state}],"page":1,"totalPages":1})
}
#[tokio::test]
async fn wire_contract_and_duplicate_verification() {
    let calls = Arc::new(AtomicUsize::new(0));
    let remote = calls.clone();
    let driver = sandbox(Arc::new(move |method, url, _, body| {
        assert_eq!(*method, Method::POST);
        let payload: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(payload["apiKey"], "test-key");
        match remote.fetch_add(1, Ordering::SeqCst) {
            0 => {
                assert_eq!(
                    url,
                    "https://payment.sepal.ir/api/v1/sandbox/payment/request/"
                );
                assert_eq!(payload["amount"], 250000);
                assert_eq!(payload["invoiceNumber"], "checkout-01");
                assert_eq!(payload["callbackMethod"], "post");
                Ok(response(200, json!({"status":true,"paymentNumber":ID})))
            }
            1 | 3 | 5 => {
                assert!(url.ends_with("/payment/inquiry/"));
                assert_eq!(payload["invoiceNumber"], "checkout-01");
                assert_eq!(payload["limit"], 20);
                Ok(response(
                    200,
                    observed(
                        "checkout-01",
                        if remote.load(Ordering::SeqCst) == 2 {
                            13
                        } else {
                            1
                        },
                        250000,
                    ),
                ))
            }
            2 | 4 => {
                assert!(url.ends_with("/payment/verify/"));
                assert_eq!(
                    payload,
                    json!({"apiKey":"test-key","paymentNumber":ID,"invoiceNumber":"checkout-01"})
                );
                Ok(response(
                    200,
                    if remote.load(Ordering::SeqCst) == 3 {
                        json!({"status":true,"amount":250000,"referenceNumber":"9876"})
                    } else {
                        json!({"status":true,"alreadyVerified":true,"referenceNumber":"9876"})
                    },
                ))
            }
            _ => panic!("unexpected dispatch"),
        }
    }));
    assert_eq!(
        driver
            .create(&order())
            .await
            .unwrap()
            .redirect_url()
            .as_str(),
        format!("{SANDBOX}/payment/{ID}/")
    );
    let form = format!("status=1&paymentNumber={ID}&invoiceNumber=checkout-01&amount=250000");
    assert!(
        driver
            .validate_callback(CallbackRequest::get(&form), &trusted())
            .unwrap()
    );
    assert!(
        driver
            .validate_callback(
                CallbackRequest::new(CallbackPayload::PostForm(&form), &[]),
                &trusted()
            )
            .unwrap()
    );
    assert_eq!(
        driver.verify(&trusted()).await.unwrap(),
        VerificationReceipt::Verified(ProviderReference::new("9876").unwrap())
    );
    assert_eq!(
        driver.verify(&trusted()).await.unwrap(),
        VerificationReceipt::AlreadyVerified(Some(ProviderReference::new("9876").unwrap()))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 6);
}

#[tokio::test]
async fn invalid_callbacks_amounts_and_unsupported_operations_fail_closed() {
    let driver = sandbox(Arc::new(|_, _, _, _| panic!("unexpected dispatch")));
    for query in [
        format!("status=1&paymentNumber={ID}&invoiceNumber=wrong"),
        format!("status=1&paymentNumber={ID}&invoiceNumber=checkout-01&amount=9"),
        format!("status=1&status=0&paymentNumber={ID}&invoiceNumber=checkout-01"),
        "status=1&paymentNumber=abc&invoiceNumber=checkout-01".into(),
    ] {
        assert_eq!(
            driver.validate_callback(CallbackRequest::get(&query), &trusted()),
            Err(DriverError::Callback)
        );
    }
    assert!(
        !driver
            .validate_callback(
                CallbackRequest::get(&format!(
                    "status=0&paymentNumber={ID}&invoiceNumber=checkout-01"
                )),
                &trusted()
            )
            .unwrap()
    );
    let small = CreatePayment::new(
        Rial::new(99999).unwrap(),
        "Test",
        "https://merchant.example/callback",
    )
    .unwrap()
    .with_order_id("checkout-01")
    .unwrap();
    assert_eq!(
        driver.create(&small).await.err().unwrap(),
        reject(Operation::Create, Rejection::AmountMismatch)
    );
    assert!(SepalConfig::production("").is_err());
    assert!(!driver.operations().cancel);
    assert!(!driver.operations().refund);
    assert!(!driver.operations().reverse);
}

#[tokio::test]
async fn authenticated_inquiry_rejects_mismatched_or_nonunique_results() {
    let mut duplicate = observed("checkout-01", 13, 250000);
    duplicate["totalPages"] = json!(2);
    for observed in [
        observed("checkout-01", 13, 123),
        observed("wrong", 13, 250000),
        duplicate,
    ] {
        let driver = sandbox(Arc::new(move |_, url, _, _| {
            assert!(url.ends_with("/inquiry/"));
            Ok(response(200, observed.clone()))
        }));
        assert!(driver.verify(&trusted()).await.is_err());
    }
}

#[tokio::test]
async fn errors_and_uncertain_verification_are_never_replayed_inside_driver() {
    let driver = sandbox(Arc::new(|_, _, _, _| {
        Ok(response(
            400,
            json!({"status":false,"message":"invalid key"}),
        ))
    }));
    assert_eq!(
        driver.create(&order()).await.err().unwrap(),
        reject(Operation::Create, Rejection::ProviderCode(400))
    );
    let driver = sandbox(Arc::new(|_, _, _, _| Err(Failure::Timeout)));
    assert_eq!(
        driver.create(&order()).await.err().unwrap(),
        unknown(Operation::Create, Failure::Timeout)
    );
    for result in [
        Err(Failure::Timeout),
        Ok(json!({"invalid":true})),
        Ok(json!({"status":true,"amount":1})),
        Ok(json!({"status":false})),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let remote = calls.clone();
        let driver = sandbox(Arc::new(move |_, url, _, _| {
            remote.fetch_add(1, Ordering::SeqCst);
            if url.ends_with("/inquiry/") {
                return Ok(response(200, observed("checkout-01", 13, 250000)));
            }
            result.clone().map(|value| response(200, value))
        }));
        assert!(matches!(
            driver.verify(&trusted()).await,
            Err(DriverError::Core(GatewayError::Indeterminate { .. }))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn production_and_sandbox_use_different_paths_and_callback_methods() {
    let driver = test_driver(
        SepalConfig::production("production-key")
            .unwrap()
            .with_callback_method(CallbackMethod::Get),
        Arc::new(|_, url, _, body| {
            assert_eq!(url, "https://payment.sepal.ir/api/v1/payment/request/");
            let payload: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(payload["apiKey"], "production-key");
            assert_eq!(payload["callbackMethod"], "get");
            Ok(response(200, json!({"status":true,"paymentNumber":ID})))
        }),
    );
    assert_eq!(
        driver
            .create(&order())
            .await
            .unwrap()
            .redirect_url()
            .as_str(),
        format!("{PRODUCTION}/payment/{ID}/")
    );
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn lifecycle_recovery_checks_managed_invoice_and_fulfills_once() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{Reconciler, ReconciliationConfig},
    };
    use std::sync::Mutex;
    let invoice = Arc::new(Mutex::new(String::new()));
    let remote_invoice = invoice.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let remote = calls.clone();
    let driver = sandbox(Arc::new(move |_, url, _, bytes| {
        let payload: Value = serde_json::from_slice(bytes).unwrap();
        let mut invoice = remote_invoice.lock().unwrap();
        if url.ends_with("/request/") {
            assert!(invoice.is_empty());
            *invoice = payload["invoiceNumber"].as_str().unwrap().to_owned();
            assert_eq!(invoice.len(), 48);
            return Ok(response(200, json!({"status":true,"paymentNumber":ID})));
        }
        assert_eq!(payload["invoiceNumber"], *invoice);
        if url.ends_with("/inquiry/") {
            return Ok(response(
                200,
                observed(
                    &invoice,
                    if remote.load(Ordering::SeqCst) == 0 {
                        13
                    } else {
                        1
                    },
                    250000,
                ),
            ));
        }
        assert!(url.ends_with("/verify/"));
        if remote.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(Failure::Timeout)
        } else {
            Ok(response(
                200,
                json!({"status":true,"alreadyVerified":true,"amount":250000,"referenceNumber":"9876"}),
            ))
        }
    }));
    let (_db, manager) = manager(driver).await;
    assert_eq!(
        manager
            .create("sepal-one", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    assert!(
        manager
            .handle_gateway_callback(
                "fixture",
                CallbackRequest::get(&format!("status=1&paymentNumber={ID}&invoiceNumber=wrong"))
            )
            .await
            .is_err()
    );
    let data = format!(
        "status=1&paymentNumber={ID}&invoiceNumber={}&amount=250000",
        invoice.lock().unwrap()
    );
    let callback = CallbackRequest::new(CallbackPayload::PostForm(&data), &[]);
    assert!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .is_err()
    );
    assert_eq!(
        manager.lookup("sepal-one").await.unwrap().unwrap().state,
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
    assert_eq!(reconciler.run_batch().await.unwrap().completed, 1);
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert!(
        manager
            .fulfill_once("sepal-one", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert!(
        !manager
            .fulfill_once("sepal-one", |_| Box::pin(async { panic!("duplicate") }))
            .await
            .unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn uncertain_creation_uses_recovered_authority_without_recreating() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{Reconciler, ReconciliationConfig, ReviewDecision},
    };
    let invoice = std::sync::Mutex::new(String::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let remote = calls.clone();
    let driver = sandbox(Arc::new(move |_, url, _, body| {
        let mut invoice = invoice.lock().unwrap();
        let data: Value = serde_json::from_slice(body).unwrap();
        if url.ends_with("/request/") {
            remote.fetch_add(1, Ordering::SeqCst);
            *invoice = data["invoiceNumber"].as_str().unwrap().to_owned();
            return Err(Failure::Timeout);
        }
        assert_eq!(data["invoiceNumber"], *invoice);
        if url.ends_with("/inquiry/") {
            return Ok(response(200, observed(&invoice, 13, 250000)));
        }
        assert!(url.ends_with("/verify/"));
        Ok(response(
            200,
            json!({"status":true,"referenceNumber":"9876","amount":250000}),
        ))
    }));
    let (_db, manager) = manager(driver).await;
    assert!(
        manager
            .create("sepal-recover", None, &order())
            .await
            .is_err()
    );
    let worker = Reconciler::new(
        (*manager).clone(),
        ReconciliationConfig {
            enabled: true,
            pending_age_seconds: 0,
            default_rate_seconds: 0,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(worker.run_batch().await.unwrap().manual_review, 1);
    let review = worker.reviews(None, 10).await.unwrap().pop().unwrap();
    worker
        .resolve_review(
            &review,
            &ProviderReference::new("operator").unwrap(),
            &ProviderReference::new("provider-record").unwrap(),
            ReviewDecision::RecoverAuthority(PaymentId::parse(ID).unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(worker.run_batch().await.unwrap().completed, 1);
    assert_eq!(
        manager
            .lookup("sepal-recover")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
