use super::*;
use crate::http::{
    fixture::{order, record, response},
    provider::Fixture,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const ID: &str = "payment-123";
const REF: i64 = 123456;
fn trusted() -> VerifyPayment {
    record(ID).with_order_id("checkout-01").unwrap()
}
fn driver(config: PayPingConfig, fixture: Fixture) -> PayPingDriver {
    let mut driver = PayPingDriver::new(config).unwrap();
    driver.transport.fixture = Some(fixture);
    driver
}
fn sandbox(fixture: Fixture) -> PayPingDriver {
    driver(PayPingConfig::sandbox("test-token").unwrap(), fixture)
}
fn report(invoice: &str, state: i32, try_state: i32, amount: u64) -> Value {
    json!({"code":ID,"amount":amount,"clientRefId":invoice,"paymentStatus":state,
        "tries":[{"id":REF,"status":try_state}],"version":2,"multipleType":0,"isReversible":true})
}
fn receipt(invoice: &str, amount: u64) -> Value {
    json!({"amount":amount,"clientRefId":invoice,"paymentRefId":REF,"code":ID})
}
fn callback_form(invoice: &str, amount: u64) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("status", "1")
        .append_pair(
            "data",
            &json!({"clientRefId":invoice,"paymentCode":ID,"paymentRefId":777,"amount":amount})
                .to_string(),
        )
        .finish()
}

#[tokio::test]
async fn wire_contract_and_verified_duplicate_use_report_reference() {
    let count = Arc::new(AtomicUsize::new(0));
    let remote = count.clone();
    let driver = sandbox(Arc::new(move |method, url, headers, body| {
        assert_eq!(headers[AUTHORIZATION], "Bearer test-token");
        assert!(headers[AUTHORIZATION].is_sensitive());
        let index = remote.fetch_add(1, Ordering::SeqCst);
        match index {
            0 => {
                assert_eq!(
                    (*method == Method::POST, url),
                    (true, "https://api.payping.ir/v3/pay")
                );
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap(),
                    json!({"amount":25000,"returnUrl":"https://merchant.example/callback","description":"Offline test","clientRefId":"checkout-01","isReversible":false})
                );
                Ok(response(
                    200,
                    json!({"paymentCode":ID,"amount":25000,"url":"https://example.invalid/"}),
                ))
            }
            1 | 3 => {
                assert_eq!(*method, Method::GET);
                assert!(url.ends_with("/report/payment-123"));
                assert!(body.is_empty());
                Ok(response(
                    200,
                    report(
                        "checkout-01",
                        if index == 1 { 5 } else { 25 },
                        if index == 1 { 3 } else { 5 },
                        250000,
                    ),
                ))
            }
            2 | 4 => {
                assert_eq!(*method, Method::POST);
                assert!(url.ends_with("/pay/verify"));
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap(),
                    json!({"paymentRefId":REF,"paymentCode":ID,"amount":25000})
                );
                if index == 2 {
                    Ok(response(200, receipt("checkout-01", 25000)))
                } else {
                    Ok(response(
                        409,
                        json!({"status":409,"metaData":{"code":110,"message":{"Amount":25000,"ClientRefId":"checkout-01","PaymentRefId":REF,"Code":ID}}}),
                    ))
                }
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
        "https://api.payping.ir/v3/pay/start/payment-123"
    );
    let form = callback_form("checkout-01", 25000);
    let callback = CallbackRequest::new(CallbackPayload::PostForm(&form), &[]);
    assert_eq!(driver.callback_authority(callback).unwrap().as_str(), ID);
    assert!(driver.validate_callback(callback, &trusted()).unwrap());
    assert_eq!(
        driver.verify(&trusted()).await.unwrap(),
        VerificationReceipt::Verified(ProviderReference::new(REF.to_string()).unwrap())
    );
    assert_eq!(
        driver.verify(&trusted()).await.unwrap(),
        VerificationReceipt::AlreadyVerified(Some(
            ProviderReference::new(REF.to_string()).unwrap()
        ))
    );
    assert_eq!(count.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn malformed_callbacks_and_untrusted_amounts_stop_before_dispatch() {
    let driver = sandbox(Arc::new(|_, _, _, _| panic!("must not dispatch")));
    for form in [
        callback_form("wrong", 25000),
        callback_form("checkout-01", 1),
        format!("{}&status=1", callback_form("checkout-01", 25000)),
        "status=1&data=bad".to_owned(),
    ] {
        assert_eq!(
            driver.validate_callback(
                CallbackRequest::new(CallbackPayload::PostForm(&form), &[]),
                &trusted()
            ),
            Err(DriverError::Callback)
        );
    }
    assert!(
        driver
            .validate_callback(
                CallbackRequest::get(&callback_form("checkout-01", 25000)),
                &trusted()
            )
            .is_err()
    );
    let amount = CreatePayment::new(
        Rial::new(250001).unwrap(),
        "Test",
        "https://merchant.example/callback",
    )
    .unwrap()
    .with_order_id("checkout-01")
    .unwrap();
    assert_eq!(
        driver.create(&amount).await.err().unwrap(),
        reject(Operation::Create, Rejection::AmountMismatch)
    );
    let huge = CreatePayment::new(
        Rial::new(i32::MAX as u64 + 3).unwrap(),
        "Test",
        "https://merchant.example/callback",
    )
    .unwrap()
    .with_order_id("checkout-01")
    .unwrap();
    assert!(driver.create(&huge).await.is_err());
    assert!(PayPingConfig::production("bad\nsecret").is_err());
    assert!(
        PayPingConfig::sandbox("test")
            .unwrap()
            .with_timeout(Duration::ZERO)
            .is_err()
    );
    assert!(!driver.operations().refund);
    assert!(!driver.operations().reverse);
    let request = FinancialRequest {
        transaction: TransactionRequest {
            payment: trusted(),
            reference: None,
        },
        operation_key: "op".into(),
    };
    assert_eq!(
        driver.reverse(&request).await,
        Err(DriverError::Unsupported(Operation::Reverse))
    );
}

#[tokio::test]
async fn rejects_wrong_report_amount_and_ambiguous_transaction_identity() {
    for mut observed in [
        report("checkout-01", 5, 3, 250001),
        report("wrong", 5, 3, 250000),
        report("checkout-01", 5, 3, 250000),
    ] {
        if observed["amount"] == 250000 && observed["clientRefId"] == "checkout-01" {
            observed["tries"] = json!([{"id":REF,"status":3},{"id":REF+1,"status":3}]);
        }
        let driver = sandbox(Arc::new(move |method, _, _, _| {
            assert_eq!(*method, Method::GET);
            Ok(response(200, observed.clone()))
        }));
        assert!(driver.verify(&trusted()).await.is_err());
    }
}

#[tokio::test]
async fn provider_errors_are_typed_and_mutations_are_not_retried() {
    let driver = sandbox(Arc::new(|_, _, _, _| {
        Ok(response(
            401,
            json!({"status":401,"metaData":{"code":103,"message":"secret"}}),
        ))
    }));
    assert_eq!(
        driver.create(&order()).await.err().unwrap(),
        reject(Operation::Create, Rejection::ProviderCode(103))
    );
    let driver = sandbox(Arc::new(|_, _, _, _| Err(Failure::Timeout)));
    assert_eq!(
        driver.create(&order()).await.err().unwrap(),
        unknown(Operation::Create, Failure::Timeout)
    );
    for status in [202, 502, 409, 200] {
        let calls = Arc::new(AtomicUsize::new(0));
        let remote = calls.clone();
        let driver = sandbox(Arc::new(move |method, _, _, _| {
            remote.fetch_add(1, Ordering::SeqCst);
            if *method == Method::GET {
                Ok(response(200, report("checkout-01", 5, 3, 250000)))
            } else {
                Ok(response(
                    status,
                    match status {
                        409 => {
                            json!({"status":409,"metaData":{"code":110,"message":receipt("checkout-01",123)}})
                        }
                        200 => json!({"malformed":true}),
                        _ => json!({}),
                    },
                ))
            }
        }));
        assert!(matches!(
            driver.verify(&trusted()).await,
            Err(DriverError::Core(GatewayError::Indeterminate { .. }))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn cancellation_and_opt_in_reversal_validate_authenticated_identity() {
    let driver = sandbox(Arc::new(|method, url, _, body| {
        if *method == Method::GET {
            return Ok(response(200, report("checkout-01", 0, 0, 250000)));
        }
        assert_eq!(*method, Method::DELETE);
        assert!(url.ends_with("/pay"));
        assert_eq!(
            serde_json::from_slice::<Value>(body).unwrap(),
            json!({"paymentCode":ID})
        );
        let mut reply = response(204, json!(null));
        reply.body.clear();
        Ok(reply)
    }));
    let request = FinancialRequest {
        transaction: TransactionRequest {
            payment: trusted(),
            reference: None,
        },
        operation_key: "cancel-1".into(),
    };
    assert!(driver.cancel(&request).await.is_ok());
    let rejected = sandbox(Arc::new(|method, _, _, _| {
        assert_eq!(*method, Method::GET);
        Ok(response(200, report("checkout-01", 0, 1, 250000)))
    }));
    assert_eq!(
        rejected.cancel(&request).await,
        Err(reject(Operation::Cancel, Rejection::ProviderCode(129)))
    );
    let mut request = request;
    request.transaction.reference = Some(ProviderReference::new(REF.to_string()).unwrap());
    let reverse = self::driver(
        PayPingConfig::production("live-fixture")
            .unwrap()
            .with_reversal(true),
        Arc::new(|method, url, headers, body| {
            assert_eq!(headers[AUTHORIZATION], "Bearer live-fixture");
            if *method == Method::GET {
                return Ok(response(200, report("checkout-01", 25, 5, 250000)));
            }
            assert!(url.ends_with("/pay/reverse"));
            assert_eq!(
                serde_json::from_slice::<Value>(body).unwrap(),
                json!({"paymentCode":ID,"paymentRefId":REF})
            );
            Ok(response(200, receipt("checkout-01", 25000)))
        }),
    );
    assert!(reverse.operations().reverse);
    assert_eq!(
        reverse.reverse(&request).await.unwrap().reference,
        request.transaction.reference
    );
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn lifecycle_recovery_and_deduplication_use_managed_order() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{Reconciler, ReconciliationConfig},
    };
    let invoice = Arc::new(std::sync::Mutex::new(String::new()));
    let merchant = invoice.clone();
    let verifies = Arc::new(AtomicUsize::new(0));
    let remote = verifies.clone();
    let driver = sandbox(Arc::new(move |method, url, _, body| {
        let mut invoice = merchant.lock().unwrap();
        if *method == Method::GET {
            let count = remote.load(Ordering::SeqCst);
            return Ok(response(
                200,
                report(
                    &invoice,
                    if count == 0 { 5 } else { 25 },
                    if count == 0 { 3 } else { 5 },
                    250000,
                ),
            ));
        }
        let payload: Value = serde_json::from_slice(body).unwrap();
        if url.ends_with("/pay") {
            assert!(invoice.is_empty());
            *invoice = payload["clientRefId"].as_str().unwrap().to_owned();
            assert_eq!(invoice.len(), 48);
            return Ok(response(200, json!({"paymentCode":ID,"amount":25000})));
        }
        assert!(url.ends_with("/pay/verify"));
        assert_eq!(payload["paymentRefId"], REF);
        if remote.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(response(202, json!({})))
        } else {
            Ok(response(
                409,
                json!({"metaData":{"code":110,"message":receipt(&invoice,25000)}}),
            ))
        }
    }));
    let (_db, manager) = manager(driver).await;
    assert_eq!(
        manager
            .create("payping-one", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    let invalid = callback_form("checkout-01", 25000);
    assert!(
        manager
            .handle_gateway_callback(
                "fixture",
                CallbackRequest::new(CallbackPayload::PostForm(&invalid), &[])
            )
            .await
            .is_err()
    );
    let form = callback_form(&invoice.lock().unwrap(), 25000);
    let callback = CallbackRequest::new(CallbackPayload::PostForm(&form), &[]);
    assert!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .is_err()
    );
    assert_eq!(
        manager.lookup("payping-one").await.unwrap().unwrap().state,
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
            .fulfill_once("payping-one", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert!(
        !manager
            .fulfill_once("payping-one", |_| Box::pin(async { panic!("duplicate") }))
            .await
            .unwrap()
    );
    assert_eq!(verifies.load(Ordering::SeqCst), 2);
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn uncertain_creation_recovers_only_through_audited_authority() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{Reconciler, ReconciliationConfig, ReviewDecision},
    };
    let invoice = std::sync::Mutex::new(String::new());
    let created = Arc::new(AtomicUsize::new(0));
    let remote = created.clone();
    let driver = sandbox(Arc::new(move |method, url, _, body| {
        let mut invoice = invoice.lock().unwrap();
        if *method == Method::GET {
            return Ok(response(200, report(&invoice, 5, 3, 250000)));
        }
        let payload: Value = serde_json::from_slice(body).unwrap();
        if url.ends_with("/pay") {
            remote.fetch_add(1, Ordering::SeqCst);
            *invoice = payload["clientRefId"].as_str().unwrap().to_owned();
            return Err(Failure::Timeout);
        }
        assert!(url.ends_with("/verify"));
        assert_eq!(payload["paymentRefId"], REF);
        Ok(response(200, receipt(&invoice, 25000)))
    }));
    let (_db, manager) = manager(driver).await;
    assert!(
        manager
            .create("payping-recover", None, &order())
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
            .lookup("payping-recover")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn durable_cancellation_never_sends_duplicate_delete() {
    use crate::{PaymentState, http::fixture::manager, laravel::AttemptOutcome};
    let invoice = std::sync::Mutex::new(String::new());
    let deleted = Arc::new(AtomicUsize::new(0));
    let remote = deleted.clone();
    let driver = sandbox(Arc::new(move |method, url, _, body| {
        let mut invoice = invoice.lock().unwrap();
        if *method == Method::GET {
            return Ok(response(200, report(&invoice, 0, 0, 250000)));
        }
        let payload: Value = serde_json::from_slice(body).unwrap();
        if *method == Method::DELETE {
            remote.fetch_add(1, Ordering::SeqCst);
            assert_eq!(payload["paymentCode"], ID);
            let mut reply = response(204, json!(null));
            reply.body.clear();
            return Ok(reply);
        }
        assert!(url.ends_with("/pay"));
        *invoice = payload["clientRefId"].as_str().unwrap().to_owned();
        Ok(response(200, json!({"paymentCode":ID,"amount":25000})))
    }));
    let (_db, manager) = manager(driver).await;
    manager
        .create("payping-cancel", None, &order())
        .await
        .unwrap();
    let attempt = manager
        .cancel_payment("payping-cancel", "cancel-once")
        .await
        .unwrap();
    assert_eq!(attempt.outcome, AttemptOutcome::Succeeded);
    assert_eq!(
        manager
            .cancel_payment("payping-cancel", "cancel-once")
            .await
            .unwrap()
            .revision,
        attempt.revision
    );
    assert_eq!(
        manager
            .lookup("payping-cancel")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Cancelled
    );
    assert_eq!(deleted.load(Ordering::SeqCst), 1);
}
