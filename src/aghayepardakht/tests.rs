use super::*;
use crate::{
    CallbackPayload, Rial,
    http::fixture::{order, record, response},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const ID: &str = "Aqapa98765Test";
fn driver(fixture: crate::http::provider::Fixture) -> AghayePardakhtDriver {
    let mut driver = AghayePardakhtDriver::new(AghayePardakhtConfig::sandbox()).unwrap();
    driver.transport.fixture = Some(fixture);
    driver
}

#[tokio::test]
async fn wire_contract_and_callback_uses_trusted_tomans() {
    let calls = Arc::new(AtomicUsize::new(0));
    let remote = calls.clone();
    let driver = driver(Arc::new(move |method, url, _, body| {
        assert_eq!(*method, Method::POST);
        let payload: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(payload["pin"], "sandbox");
        assert_eq!(payload["amount"], 25_000);
        remote.fetch_add(1, Ordering::SeqCst);
        match url {
            "https://panel.aqayepardakht.ir/api/v2/create" => {
                assert_eq!(payload["invoice_id"], "checkout-01");
                assert_eq!(payload["callback_method"], "POST");
                Ok(response(200, json!({"status":"success","transid":ID})))
            }
            "https://panel.aqayepardakht.ir/api/v2/verify" => {
                assert_eq!(payload["transid"], ID);
                Ok(response(200, json!({"status":"success","code":"1"})))
            }
            _ => panic!("unexpected route"),
        }
    }));
    let session = driver.create(&order()).await.unwrap();
    assert_eq!(session.payment_id().as_str(), ID);
    assert_eq!(
        session.redirect_url().as_str(),
        format!("{HOST}/startpay/sandbox/{ID}")
    );
    let trusted = record(ID);
    for payload in [
        CallbackPayload::GetQuery(
            "transid=Aqapa98765Test&status=1&amount=1&tracking_number=forged",
        ),
        CallbackPayload::PostForm("transid=Aqapa98765Test&status=1&tracking_number=forged"),
    ] {
        assert!(
            driver
                .validate_callback(CallbackRequest::new(payload, &[]), &trusted)
                .unwrap()
        );
    }
    for query in [
        "transid=wrong&status=1",
        "transid=Aqapa98765Test&status=1&status=0",
        "transid=Aqapa98765Test&status=2",
        "transid=../escape&status=1",
    ] {
        assert_eq!(
            driver.validate_callback(CallbackRequest::get(query), &trusted),
            Err(DriverError::Callback)
        );
    }
    assert!(
        !driver
            .validate_callback(
                CallbackRequest::get("transid=Aqapa98765Test&status=0"),
                &trusted
            )
            .unwrap()
    );
    assert_eq!(
        driver.verify(&trusted).await.unwrap(),
        VerificationReceipt::Verified(ProviderReference::new(ID).unwrap())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!driver.capabilities().repeatable_verification);
    let inquiry = TransactionRequest {
        payment: trusted,
        reference: None,
    };
    assert_eq!(
        driver.inquiry(&inquiry).await,
        Err(DriverError::Unsupported(Operation::Inquiry))
    );
}

#[tokio::test]
async fn errors_invalid_amounts_and_duplicate_remain_safe() {
    for (http, code) in [(422, -6), (422, -15), (422, -5)] {
        let d = driver(Arc::new(move |_, _, _, _| {
            Ok(response(http, json!({"status":"error","code":code})))
        }));
        assert_eq!(
            d.create(&order()).await.unwrap_err(),
            reject(Operation::Create, Rejection::ProviderCode(code))
        );
    }
    let d = driver(Arc::new(|_, _, _, _| {
        Ok(response(422, json!({"status":"error","code":"-10"})))
    }));
    assert_eq!(
        d.verify(&record(ID)).await,
        Err(reject(Operation::Verify, Rejection::AmountMismatch))
    );
    let d = driver(Arc::new(|_, _, _, _| {
        Ok(response(422, json!({"status":"error","code":"2"})))
    }));
    assert_eq!(
        d.verify(&record(ID)).await,
        Err(unknown(Operation::Verify, Failure::ProviderCode(2)))
    );
    let d = driver(Arc::new(|_, _, _, _| Err(Failure::Timeout)));
    assert_eq!(
        d.create(&order()).await.unwrap_err(),
        unknown(Operation::Create, Failure::Timeout)
    );
    assert_eq!(
        d.verify(&record(ID)).await,
        Err(unknown(Operation::Verify, Failure::Timeout))
    );
    let d = driver(Arc::new(|_, _, _, _| {
        panic!("fractional toman must not reach network")
    }));
    let invalid_amount = CreatePayment::new(
        Rial::new(250_001).unwrap(),
        "order",
        "https://merchant.example/callback",
    )
    .unwrap();
    assert!(d.create(&invalid_amount).await.is_err());
    let d = driver(Arc::new(|_, _, _, _| {
        Ok(response(200, json!({"status":"success","transid":"../x"})))
    }));
    assert!(d.create(&order()).await.is_err());
    let d = driver(Arc::new(|_, _, _, _| {
        Ok(response(
            200,
            json!({"status":"success","code":"1","transid":"wrong"}),
        ))
    }));
    assert!(d.verify(&record(ID)).await.is_err());
    assert!(AghayePardakhtConfig::production("sandbox").is_err());
}

#[tokio::test]
async fn optional_production_inquiry_does_not_claim_verification() {
    let cfg = AghayePardakhtConfig::production("merchant-pin")
        .unwrap()
        .with_inquiry_credentials("account-1", "inquiry-key")
        .unwrap();
    let mut driver = AghayePardakhtDriver::new(cfg).unwrap();
    driver.transport.fixture = Some(Arc::new(|method, url, _, bytes| {
        assert_eq!(*method, Method::POST);
        assert!(url.ends_with("/api/v2/transinquiry"));
        let body: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            body,
            json!({"account":"account-1","code":"inquiry-key","transid":ID})
        );
        Ok(response(200, json!({"status":"success","code":"1"})))
    }));
    assert!(driver.operations().inquiry);
    let observation = driver
        .inquiry(&TransactionRequest {
            payment: record(ID),
            reference: None,
        })
        .await
        .unwrap();
    assert_eq!(
        observation,
        InquiryReceipt {
            status: InquiryStatus::Paid,
            reference: None
        }
    );
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn lifecycle_duplicate_callback_and_interruption() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{Reconciler, ReconciliationConfig},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let remote = count.clone();
    let driver = driver(Arc::new(move |_, url, _, body| {
        let index = remote.fetch_add(1, Ordering::SeqCst);
        let payload: Value = serde_json::from_slice(body).unwrap();
        match index {
            0 | 2 => {
                assert!(url.ends_with("/create"));
                assert_eq!(payload["invoice_id"].as_str().unwrap().len(), 48);
                Ok(response(
                    200,
                    json!({"status":"success","transid":if index==0 {ID}else{"AqapaSecond123"}}),
                ))
            }
            1 => {
                assert_eq!(payload["amount"], 25_000);
                Ok(response(200, json!({"status":"success","code":"1"})))
            }
            3 => Err(Failure::Timeout),
            _ => panic!("unexpected repeat"),
        }
    }));
    let (_db, manager) = manager(driver).await;
    assert_eq!(
        manager
            .create("aghaye-one", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    let cb = CallbackRequest::new(
        CallbackPayload::PostForm("transid=Aqapa98765Test&status=1&amount=1"),
        &[],
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", cb)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", cb)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert!(
        manager
            .fulfill_once("aghaye-one", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert!(
        !manager
            .fulfill_once("aghaye-one", |_| Box::pin(async { panic!("duplicate") }))
            .await
            .unwrap()
    );
    manager.create("aghaye-two", None, &order()).await.unwrap();
    let cb = CallbackRequest::get("transid=AqapaSecond123&status=1");
    assert!(
        manager
            .handle_gateway_callback("fixture", cb)
            .await
            .is_err()
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", cb)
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
    assert_eq!(count.load(Ordering::SeqCst), 4);
}
