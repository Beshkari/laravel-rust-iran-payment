use super::*;
use crate::{
    CallbackPayload, Rial, Toman,
    http::fixture::{order, record, response},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const AUTHORITY: &str = "2025100121424146HC";
const TOKEN: &str = "idg_test_offline_secret";

fn driver(fixture: crate::http::provider::Fixture) -> IranDargahDriver {
    let mut driver = IranDargahDriver::new(IranDargahConfig::sandbox(TOKEN).unwrap()).unwrap();
    driver.transport.fixture = Some(fixture);
    driver
}

fn created(authority: &str) -> Value {
    json!({"success":true,"data":{"transaction":{"authority":authority,"gateway_url":format!("https://sandbox.irandargah.com/startpay/{authority}")}},"status_code":100})
}

fn verified(authority: &str, amount: u64) -> Value {
    json!({"success":true,"data":{"verification":{"authority":authority,"amount":amount,"ref_id":"123456789"}},"status_code":200})
}
fn observation(status: &str, code: i32, amount: u64) -> Value {
    json!({"success":code==200,"data":{"transaction":{"authority":AUTHORITY,"amount":amount,"ref_id":null,"status":status}},"status_code":code})
}
fn error(code: i32) -> Value {
    json!({"success":false,"error":{"code":code,"message":TOKEN},"status_code":code})
}

#[tokio::test]
async fn wire_contract_idempotency_and_duplicate_verification() {
    let driver = driver(Arc::new(|method, url, headers, body| {
        assert_eq!(headers[AUTHORIZATION], format!("Bearer {TOKEN}"));
        assert!(headers[AUTHORIZATION].is_sensitive());
        let payload: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(*method, Method::POST);
        let value = match url {
            "https://sandbox.irandargah.com/v2/payments" => {
                assert_eq!(payload["amount"], 250_000);
                assert_eq!(payload["order_id"], "checkout-01");
                assert_eq!(payload["direct_verify"], false);
                assert_eq!(payload["action"], "POST");
                assert_eq!(
                    headers["idempotency-key"],
                    hex(digest::digest(&digest::SHA256, b"checkout-01").as_ref())
                );
                created(AUTHORITY)
            }
            "https://sandbox.irandargah.com/v2/verifications" => {
                assert_eq!(payload["authority"], AUTHORITY);
                assert_eq!(payload["amount"], 250_000);
                assert!(!headers.contains_key("idempotency-key"));
                verified(AUTHORITY, 250_000)
            }
            _ => panic!("unexpected route"),
        };
        Ok(response(200, value))
    }));
    let session = driver.create(&order()).await.unwrap();
    assert_eq!(session.payment_id().as_str(), AUTHORITY);
    let trusted = record(AUTHORITY);
    for payload in [
        CallbackPayload::GetQuery("authority=2025100121424146HC&status_code=201&amount=1"),
        CallbackPayload::PostForm("authority=2025100121424146HC&status_code=100&amount=1"),
    ] {
        let callback = CallbackRequest::new(payload, &[]);
        assert!(driver.validate_callback(callback, &trusted).unwrap());
    }
    for query in [
        "authority=other&status_code=100",
        "authority=2025100121424146HC&status_code=100&status_code=201",
        "authority=2025100121424146HC&status_code=bad",
    ] {
        assert_eq!(
            driver.validate_callback(CallbackRequest::get(query), &trusted),
            Err(DriverError::Callback)
        );
    }
    assert!(
        !driver
            .validate_callback(
                CallbackRequest::get("authority=2025100121424146HC&status_code=-1"),
                &trusted
            )
            .unwrap()
    );
    let first = driver.verify(&trusted).await.unwrap();
    assert_eq!(
        first,
        VerificationReceipt::Verified(ProviderReference::new("123456789").unwrap())
    );
    assert_eq!(driver.verify(&trusted).await.unwrap(), first);
    assert!(driver.capabilities().repeatable_verification);
    assert!(driver.should_verify_after_inquiry(InquiryStatus::Pending));
    assert_eq!(
        Rial::try_from(Toman::new(25_000).unwrap()).unwrap(),
        trusted.original_amount()
    );
    let request = FinancialRequest {
        transaction: TransactionRequest {
            payment: trusted,
            reference: None,
        },
        operation_key: "operation1".into(),
    };
    assert_eq!(
        driver.settle(&request).await,
        Err(DriverError::Unsupported(Operation::Settle))
    );
}

#[tokio::test]
async fn provider_errors_and_malformed_receipts_are_safe_to_log() {
    for (http, code) in [(401, -51), (422, -2), (403, -53)] {
        let d = driver(Arc::new(move |_, _, _, _| Ok(response(http, error(code)))));
        let err = d.create(&order()).await.unwrap_err();
        assert_eq!(
            err,
            reject(Operation::Create, Rejection::ProviderCode(code))
        );
        assert!(!format!("{err:?}").contains(TOKEN));
    }
    for (http, code) in [(500, -31), (429, -54), (409, 409), (202, 202)] {
        let d = driver(Arc::new(move |_, _, _, _| Ok(response(http, error(code)))));
        assert!(matches!(
            d.create(&order()).await,
            Err(DriverError::Core(GatewayError::Indeterminate { .. }))
        ));
    }
    let d = driver(Arc::new(|_, _, _, _| Err(Failure::Timeout)));
    assert!(matches!(
        d.create(&order()).await,
        Err(DriverError::Core(GatewayError::Indeterminate {
            cause: Failure::Timeout,
            ..
        }))
    ));
    for value in [
        verified(AUTHORITY, 250001),
        verified("wrong", 250000),
        json!({"success":true,"status_code":200}),
        json!({"garbage":true}),
    ] {
        let d = driver(Arc::new(move |_, _, _, _| Ok(response(200, value.clone()))));
        assert!(d.verify(&record(AUTHORITY)).await.is_err());
    }
    let d = driver(Arc::new(|_, _, _, _| Ok(response(400, error(-19)))));
    assert_eq!(
        d.verify(&record(AUTHORITY)).await,
        Err(reject(Operation::Verify, Rejection::ProviderCode(-19)))
    );
    let d = driver(Arc::new(|_, _, _, _| {
        let mut reply = created(AUTHORITY);
        reply["data"]["transaction"]["gateway_url"] =
            json!("https://evil.example/startpay/2025100121424146HC");
        Ok(response(200, reply))
    }));
    assert!(d.create(&order()).await.is_err());
    assert!(IranDargahConfig::sandbox("idg_live_wrong").is_err());
    assert!(IranDargahConfig::production("idg_test_wrong").is_err());
}

#[tokio::test]
async fn inquiry_and_cancellation_use_authenticated_status() {
    for (status, code, expected) in [
        ("pending", 100, InquiryStatus::Pending),
        ("completed", 200, InquiryStatus::Verified),
        ("failed", 400, InquiryStatus::Failed),
        ("timeout", 408, InquiryStatus::Expired),
        ("cancelled", 409, InquiryStatus::Cancelled),
    ] {
        let d = driver(Arc::new(move |method, url, _, body| {
            assert_eq!(*method, Method::GET);
            assert!(url.ends_with(AUTHORITY));
            assert!(body.is_empty());
            Ok(response(200, observation(status, code, 250000)))
        }));
        let inquiry = d
            .inquiry(&TransactionRequest {
                payment: record(AUTHORITY),
                reference: None,
            })
            .await
            .unwrap();
        assert_eq!(inquiry.status, expected);
    }
    for environment in [Environment::Production, Environment::Sandbox] {
        let mut d = IranDargahDriver::new(match environment {
            Environment::Production => IranDargahConfig::production("idg_live_offline").unwrap(),
            Environment::Sandbox => IranDargahConfig::sandbox(TOKEN).unwrap(),
        })
        .unwrap();
        let count = AtomicUsize::new(0);
        d.transport.fixture = Some(Arc::new(move |method, url, _, body| {
            assert!(url.starts_with(environment.host()));
            let index = count.fetch_add(1, Ordering::SeqCst);
            let value = match index {
                0 => {
                    assert_eq!(*method, Method::GET);
                    observation("pending", 100, 250000)
                }
                1 => {
                    assert!(url.ends_with("/cancel"));
                    if environment == Environment::Production {
                        assert_eq!(*method, Method::POST);
                        assert_eq!(
                            serde_json::from_slice::<Value>(body).unwrap()["force"],
                            false
                        );
                        json!({"success":true,"status_code":200,"data":{"transaction":{"authority":AUTHORITY,"status":"completed","amount":null,"ref_id":null}}})
                    } else {
                        assert_eq!(*method, Method::PUT);
                        json!({"success":true,"status":200,"data":{"authority":AUTHORITY,"status":"cancelled","message":"cancelled"}})
                    }
                }
                2 => {
                    assert_eq!(*method, Method::GET);
                    observation("cancelled", 409, 250000)
                }
                _ => panic!("unexpected retry"),
            };
            Ok(response(200, value))
        }));
        let request = FinancialRequest {
            transaction: TransactionRequest {
                payment: record(AUTHORITY),
                reference: None,
            },
            operation_key: "cancel-1".into(),
        };
        assert_eq!(
            d.cancel(&request).await.unwrap(),
            OperationReceipt::default()
        );
    }
}

#[tokio::test]
async fn signing_verifies_exact_body_nonce_and_response_signature() {
    let secret = "offline-signing-secret";
    let mut d = IranDargahDriver::new(
        IranDargahConfig::sandbox(TOKEN)
            .unwrap()
            .with_signing_secret(secret)
            .unwrap(),
    )
    .unwrap();
    d.transport.fixture = Some(Arc::new(move |method, _, headers, body| {
        let timestamp = headers["x-timestamp"].to_str().unwrap();
        let nonce = headers["x-nonce"].to_str().unwrap();
        assert_eq!(nonce.len(), 32);
        assert_eq!(headers["x-signature-version"], "2");
        let canonical = format!(
            "IRDG-HMAC-SHA256-V2\n{method}\n/v2/verifications\n\n{timestamp}\n{nonce}\n{}",
            hex(digest::digest(&digest::SHA256, body).as_ref())
        );
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        assert_eq!(
            headers["x-signature"],
            hex(hmac::sign(&key, canonical.as_bytes()).as_ref())
        );
        let mut reply = response(200, verified(AUTHORITY, 250000));
        let mut signed = reply.body.clone();
        signed.push(b':');
        signed.extend_from_slice(timestamp.as_bytes());
        reply.headers.insert(
            "x-response-timestamp",
            HeaderValue::from_str(timestamp).unwrap(),
        );
        reply.headers.insert(
            "x-response-signature",
            HeaderValue::from_str(&hex(hmac::sign(&key, &signed).as_ref())).unwrap(),
        );
        Ok(reply)
    }));
    assert!(d.verify(&record(AUTHORITY)).await.is_ok());
    d.transport.fixture = Some(Arc::new(|_, _, _, _| {
        Ok(response(200, verified(AUTHORITY, 250000)))
    }));
    assert!(d.verify(&record(AUTHORITY)).await.is_err());
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn durable_lifecycle_recovers_timeout_with_repeatable_verification() {
    use crate::http::fixture::manager;
    use crate::{
        PaymentState,
        laravel::reconciliation::{Reconciler, ReconciliationConfig},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let driver = driver(Arc::new(move |method, url, headers, body| {
        let index = requests.fetch_add(1, Ordering::SeqCst);
        match index {
            0 => {
                assert_eq!(*method, Method::POST);
                assert!(url.ends_with("/payments"));
                assert!(headers.contains_key("idempotency-key"));
                let payload: Value = serde_json::from_slice(body).unwrap();
                assert_eq!(payload["order_id"].as_str().unwrap().len(), 48);
                Ok(response(200, created(AUTHORITY)))
            }
            1 => Err(Failure::Timeout),
            2 => {
                assert_eq!(*method, Method::GET);
                Ok(response(200, observation("pending", 100, 250000)))
            }
            3 => {
                assert!(url.ends_with("/verifications"));
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap()["amount"],
                    250000
                );
                Ok(response(200, verified(AUTHORITY, 250000)))
            }
            _ => panic!("unexpected remote retry"),
        }
    }));
    let (_db, manager) = manager(driver).await;
    assert_eq!(
        manager
            .create("iran-1", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    let callback = CallbackRequest::new(
        CallbackPayload::PostForm("authority=2025100121424146HC&status_code=201&amount=1"),
        &[],
    );
    assert!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .is_err()
    );
    assert_eq!(
        manager.lookup("iran-1").await.unwrap().unwrap().state,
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
    let result = reconciler.run_batch().await.unwrap();
    assert_eq!(result.completed, 1);
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(count.load(Ordering::SeqCst), 4);
    assert!(
        manager
            .fulfill_once("iran-1", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert!(
        !manager
            .fulfill_once("iran-1", |_| Box::pin(async {
                panic!("duplicate fulfillment")
            }))
            .await
            .unwrap()
    );
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn separate_orders_have_distinct_creation_keys_and_timeout_does_not_replay() {
    use crate::{PaymentState, http::fixture::manager};
    use std::sync::Mutex;
    let keys = Arc::new(Mutex::new(Vec::new()));
    let recorded = keys.clone();
    let driver = driver(Arc::new(move |_, url, headers, body| {
        assert!(url.ends_with("/payments"));
        let payload: Value = serde_json::from_slice(body).unwrap();
        let mut keys = recorded.lock().unwrap();
        let pair = (
            headers["idempotency-key"].to_str().unwrap().to_owned(),
            payload["order_id"].as_str().unwrap().to_owned(),
        );
        assert!(!keys.contains(&pair));
        keys.push(pair);
        if keys.len() == 1 {
            Err(Failure::Timeout)
        } else {
            Ok(response(200, created(AUTHORITY)))
        }
    }));
    let (_db, manager) = manager(driver).await;
    assert!(manager.create("first", None, &order()).await.is_err());
    assert_eq!(
        manager.create("first", None, &order()).await.unwrap().state,
        PaymentState::Unknown
    );
    assert_eq!(
        manager
            .create("second", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    let keys = keys.lock().unwrap();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0].0, keys[1].0);
    assert_ne!(keys[0].1, keys[1].1);
}

#[tokio::test]
async fn oversized_and_malformed_wire_responses_are_indeterminate() {
    let d = driver(Arc::new(|_, _, _, _| {
        let mut reply = response(200, created(AUTHORITY));
        reply.body = vec![b'x'; 65537];
        Ok(reply)
    }));
    assert_eq!(
        d.create(&order()).await.unwrap_err(),
        unknown(Operation::Create, Failure::ResponseTooLarge)
    );
    let d = driver(Arc::new(|_, _, _, _| {
        let mut reply = response(200, created(AUTHORITY));
        reply.body = b"not a JSON response".to_vec();
        Ok(reply)
    }));
    assert_eq!(
        d.create(&order()).await.unwrap_err(),
        invalid(Operation::Create)
    );
}
