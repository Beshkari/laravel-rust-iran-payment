use super::*;
use crate::{
    Rial,
    http::fixture::{order, record, response},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const ID: &str = "15966442233311";
const REF: u64 = 12345678;
fn driver(fixture: crate::http::provider::Fixture) -> ZibalDriver {
    let mut driver = ZibalDriver::new(ZibalConfig::sandbox()).unwrap();
    driver.transport.fixture = Some(fixture);
    driver
}
fn observation(status: i32, amount: u64) -> Value {
    json!({"result":100,"status":status,"amount":amount,"refNumber":REF})
}
fn success(amount: u64) -> Value {
    json!({"result":100,"status":1,"amount":amount,"refNumber":REF})
}

#[tokio::test]
async fn wire_contract_and_duplicate_verification() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let driver = driver(Arc::new(move |method, url, _, bytes| {
        assert_eq!(*method, Method::POST);
        let payload: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(payload["merchant"], "zibal");
        let index = observed.fetch_add(1, Ordering::SeqCst);
        match url {
            "https://gateway.zibal.ir/v1/request" => {
                assert_eq!(payload["amount"], 250_000);
                assert_eq!(payload["orderId"], "checkout-01");
                Ok(response(
                    200,
                    json!({"result":100,"trackId":15966442233311_u64}),
                ))
            }
            "https://gateway.zibal.ir/v1/inquiry" => {
                assert_eq!(payload["trackId"], 15966442233311_u64);
                Ok(response(
                    200,
                    observation(if index == 1 { 2 } else { 1 }, 250000),
                ))
            }
            "https://gateway.zibal.ir/v1/verify" => {
                assert_eq!(payload["trackId"], 15966442233311_u64);
                assert!(payload.get("amount").is_none());
                Ok(response(
                    200,
                    if index == 2 {
                        success(250000)
                    } else {
                        json!({"result":201})
                    },
                ))
            }
            _ => panic!("unexpected route"),
        }
    }));
    let session = driver.create(&order()).await.unwrap();
    assert_eq!(session.payment_id().as_str(), ID);
    assert_eq!(
        session.redirect_url().as_str(),
        format!("{HOST}/start/{ID}")
    );
    let trusted = record(ID);
    assert!(
        driver
            .validate_callback(
                CallbackRequest::get("trackId=15966442233311&success=1&amount=1"),
                &trusted
            )
            .unwrap()
    );
    for query in [
        "trackId=1&success=1",
        "trackId=15966442233311&success=1&success=0",
        "trackId=0&success=1",
        "trackId=15966442233311&success=2",
        "trackId=015966442233311&success=1",
    ] {
        assert_eq!(
            driver.validate_callback(CallbackRequest::get(query), &trusted),
            Err(DriverError::Callback)
        );
    }
    assert!(
        !driver
            .validate_callback(
                CallbackRequest::get("trackId=15966442233311&success=0"),
                &trusted
            )
            .unwrap()
    );
    let reference = ProviderReference::new(REF.to_string()).unwrap();
    assert_eq!(
        driver.verify(&trusted).await.unwrap(),
        VerificationReceipt::Verified(reference.clone())
    );
    assert_eq!(
        driver.verify(&trusted).await.unwrap(),
        VerificationReceipt::AlreadyVerified(Some(reference))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    assert!(driver.capabilities().repeatable_verification);
    assert!(!driver.operations().refund);
}

#[tokio::test]
async fn malformed_rejected_and_inconsistent_replies_are_safe() {
    for code in [102, 104, 105, 113, 115] {
        let d = driver(Arc::new(move |_, _, _, _| {
            Ok(response(200, json!({"result":code})))
        }));
        assert_eq!(
            d.create(&order()).await.unwrap_err(),
            reject(Operation::Create, Rejection::ProviderCode(code))
        );
    }
    let d = driver(Arc::new(|_, _, _, _| Err(Failure::Timeout)));
    assert_eq!(
        d.create(&order()).await.unwrap_err(),
        unknown(Operation::Create, Failure::Timeout)
    );
    let d = driver(Arc::new(|_, _, _, _| {
        Ok(response(200, json!({"result":100,"trackId":0})))
    }));
    assert!(d.create(&order()).await.is_err());
    let d = driver(Arc::new(|_, url, _, _| {
        assert!(url.ends_with("/inquiry"));
        Ok(response(200, observation(-1, 250000)))
    }));
    assert_eq!(
        d.verify(&record(ID)).await,
        Err(reject(Operation::Verify, Rejection::NotPaid))
    );
    let d = driver(Arc::new(|_, url, _, _| {
        assert!(url.ends_with("/inquiry"));
        Ok(response(200, observation(2, 250001)))
    }));
    assert_eq!(
        d.verify(&record(ID)).await,
        Err(reject(Operation::Verify, Rejection::AmountMismatch))
    );
    for reply in [
        success(250001),
        json!({"result":100,"status":1,"amount":250000,"refNumber":0}),
        json!({"result":100,"status":2,"amount":250000,"refNumber":REF}),
    ] {
        let d = driver(Arc::new(move |_, url, _, _| {
            Ok(response(
                200,
                if url.ends_with("/inquiry") {
                    observation(2, 250000)
                } else {
                    reply.clone()
                },
            ))
        }));
        assert!(matches!(
            d.verify(&record(ID)).await,
            Err(DriverError::Core(GatewayError::Indeterminate { .. }))
        ));
    }
    assert!(ZibalConfig::production("zibal").is_err());
    assert!(
        ZibalConfig::sandbox()
            .with_refunds("bank", "token")
            .is_err()
    );
}

#[tokio::test]
async fn optional_refund_is_confirmed_by_exact_split_inquiry() {
    for status in [2, 0] {
        let config = ZibalConfig::production("merchant-1")
            .unwrap()
            .with_refunds("bank-account", "platform-secret")
            .unwrap();
        let mut d = ZibalDriver::new(config).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        d.transport.fixture = Some(Arc::new(move |_, url, headers, bytes| {
            let index = requests.fetch_add(1, Ordering::SeqCst);
            let payload: Value = serde_json::from_slice(bytes).unwrap();
            match index {
                0 => {
                    assert!(url.ends_with("/v1/inquiry"));
                    Ok(response(200, observation(1, 250000)))
                }
                1 => {
                    assert!(url.ends_with("/v1/account/refund"));
                    assert!(headers[AUTHORIZATION].is_sensitive());
                    assert_eq!(
                        payload,
                        json!({"trackId":15966442233311_u64,"accountId":"bank-account","amount":100000,"tryReverse":false})
                    );
                    Ok(response(
                        200,
                        json!({"status":true,"result":1,"data":{"reversed":false,"remaining":150000,"split":[{"amount":100000,"refundId":"4321"}]}}),
                    ))
                }
                2 => {
                    assert!(url.ends_with("/refund/inquiry"));
                    assert_eq!(payload, json!({"refundId":4321}));
                    Ok(response(
                        200,
                        json!({"result":1,"data":[{"refundId":"4321","amount":100000,"status":status,"transactionDetail":{"trackId":15966442233311_u64,"amount":250000}}]}),
                    ))
                }
                _ => panic!("unexpected refund replay"),
            }
        }));
        assert!(d.operations().partial_refunds);
        assert!(!d.operations().reverse);
        let request = RefundPayment {
            payment: crate::FinancialRequest {
                transaction: TransactionRequest {
                    payment: record(ID),
                    reference: Some(ProviderReference::new(REF.to_string()).unwrap()),
                },
                operation_key: "refund-1".into(),
            },
            amount: Rial::new(100000).unwrap(),
        };
        let result = d.refund(&request).await;
        if status == 2 {
            assert_eq!(result.unwrap().reference.unwrap().as_str(), "4321");
        } else {
            assert_eq!(
                result,
                Err(DriverError::Unknown(Some(
                    ProviderReference::new("4321").unwrap()
                )))
            );
        }
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn lifecycle_recovery_requires_verify_and_deduplicates_fulfillment() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{Reconciler, ReconciliationConfig},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let remote = count.clone();
    let driver = driver(Arc::new(move |_, url, _, body| {
        let index = remote.fetch_add(1, Ordering::SeqCst);
        match index {
            0 => {
                assert!(url.ends_with("/request"));
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap()["orderId"]
                        .as_str()
                        .unwrap()
                        .len(),
                    48
                );
                Ok(response(
                    200,
                    json!({"result":100,"trackId":15966442233311_u64}),
                ))
            }
            1 => {
                assert!(url.ends_with("/inquiry"));
                Ok(response(200, observation(2, 250000)))
            }
            2 => {
                assert!(url.ends_with("/verify"));
                Err(Failure::Timeout)
            }
            3 | 4 | 6 => {
                assert!(url.ends_with("/inquiry"));
                Ok(response(200, observation(1, 250000)))
            }
            5 => {
                assert!(url.ends_with("/verify"));
                Ok(response(200, json!({"result":201})))
            }
            _ => panic!("unexpected network call"),
        }
    }));
    let (_db, manager) = manager(driver).await;
    assert_eq!(
        manager
            .create("zibal-one", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    let callback = CallbackRequest::get("trackId=15966442233311&success=1&amount=1");
    assert!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .is_err()
    );
    assert_eq!(
        manager.lookup("zibal-one").await.unwrap().unwrap().state,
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
            .fulfill_once("zibal-one", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert!(
        !manager
            .fulfill_once("zibal-one", |_| Box::pin(async { panic!("duplicate") }))
            .await
            .unwrap()
    );
    assert_eq!(count.load(Ordering::SeqCst), 7);
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn durable_partial_refunds_complete_only_after_each_confirmed_receipt() {
    use crate::{PaymentState, http::fixture::manager, laravel::AttemptOutcome};
    let config = ZibalConfig::production("merchant")
        .unwrap()
        .with_refunds("bank-account", "platform-secret")
        .unwrap();
    let mut driver = ZibalDriver::new(config).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let remote = calls.clone();
    driver.transport.fixture = Some(Arc::new(move |_, url, _, bytes| {
        let index = remote.fetch_add(1, Ordering::SeqCst);
        let body: Value = serde_json::from_slice(bytes).unwrap();
        let reply = match index {
            0 => {
                assert!(url.ends_with("/request"));
                json!({"result":100,"trackId":15966442233311_u64})
            }
            1 => {
                assert!(url.ends_with("/v1/inquiry"));
                observation(2, 250000)
            }
            2 => {
                assert!(url.ends_with("/verify"));
                success(250000)
            }
            3 | 6 => {
                assert!(url.ends_with("/v1/inquiry"));
                observation(if index == 3 { 1 } else { 15 }, 250000)
            }
            4 | 7 => {
                assert!(url.ends_with("/v1/account/refund"));
                let first = index == 4;
                let amount = if first { 100000 } else { 150000 };
                assert_eq!(body["amount"], amount);
                json!({"status":true,"result":1,"data":{"reversed":false,"remaining":if first{150000}else{0},
                    "split":[{"amount":amount,"refundId":if first{"4321"}else{"4322"}}]}})
            }
            5 | 8 => {
                assert!(url.ends_with("/refund/inquiry"));
                let first = index == 5;
                assert_eq!(body["refundId"], if first { 4321 } else { 4322 });
                json!({"result":1,"data":[{"refundId":if first{"4321"}else{"4322"},"amount":if first{100000}else{150000},
                    "status":2,"transactionDetail":{"trackId":15966442233311_u64,"amount":250000}}]})
            }
            _ => panic!("duplicate financial operation"),
        };
        Ok(response(200, reply))
    }));
    let (_db, manager) = manager(driver).await;
    manager
        .create("zibal-refund", None, &order())
        .await
        .unwrap();
    manager.verify_payment("zibal-refund").await.unwrap();
    let first = manager
        .refund("zibal-refund", "first", Rial::new(100000).unwrap())
        .await
        .unwrap();
    assert_eq!(first.outcome, AttemptOutcome::Succeeded);
    assert_eq!(
        manager.lookup("zibal-refund").await.unwrap().unwrap().state,
        PaymentState::PartiallyRefunded
    );
    let replay = manager
        .refund("zibal-refund", "first", Rial::new(100000).unwrap())
        .await
        .unwrap();
    assert_eq!(replay.revision, first.revision);
    assert_eq!(
        manager
            .refund("zibal-refund", "second", Rial::new(150000).unwrap())
            .await
            .unwrap()
            .outcome,
        AttemptOutcome::Succeeded
    );
    assert_eq!(
        manager.lookup("zibal-refund").await.unwrap().unwrap().state,
        PaymentState::Refunded
    );
    assert_eq!(calls.load(Ordering::SeqCst), 9);
}
