use super::*;
use crate::{
    Rial,
    http::{
        Response,
        fixture::{order, record, response},
        provider::Fixture,
    },
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const ID: &str = "8dcc5cd0ef7348548f8dc2ab29ebe11a7ad3eaad000000006217318";
const REF: &str = "141010031417";
const TERMINAL: u64 = 12345678;
const BASE: &str = "https://pep.shaparak.ir/dorsa1";
const LOGIN: &str = "/token/getToken";
const PURCHASE: &str = "/api/payment/purchase";
const SEARCH: &str = "/api/payment/payment-inquiry";
const VERIFY: &str = "/api/payment/verify-payment";
const CONFIRM: &str = "/api/payment/confirm-transactions";
const REVERSE: &str = "/api/payment/reverse-transactions";

fn config(endpoint: DorsaEndpoint) -> DorsaConfig {
    DorsaConfig::production(
        endpoint,
        TERMINAL,
        "offline-user",
        "offline-password",
        "https://merchant.example",
    )
    .unwrap()
}
fn driver(fixture: Fixture) -> DorsaDriver {
    let mut driver = DorsaDriver::new(config(DorsaEndpoint::Dorsa1).with_reversal(true)).unwrap();
    driver.transport.fixture = Some(fixture);
    driver
}
fn trusted() -> VerifyPayment {
    record(ID).with_order_id("checkout-01").unwrap()
}
fn receipt_ref() -> ProviderReference {
    ProviderReference::new(REF).unwrap()
}
fn login() -> Response {
    response(200, json!({"resultCode":0,"token":"offline-token"}))
}
fn success(data: Value) -> Response {
    response(200, json!({"resultCode":0,"data":data}))
}
fn created() -> Response {
    success(json!({"urlId":ID,"url":format!("{BASE}/{ID}")}))
}
fn observed(invoice: &str, status: i32, amount: u64) -> Response {
    success(
        json!({"status":status,"invoice":invoice,"url":ID,"amount":amount,"referenceNumber":REF}),
    )
}
fn receipt(invoice: &str, amount: u64) -> Response {
    success(json!({"invoice":invoice,"amount":amount,"referenceNumber":REF,"trackId":"8"}))
}
fn code(code: i32) -> Response {
    response(
        200,
        json!({"resultCode":code,"resultMsg":"ignored description"}),
    )
}

#[tokio::test]
async fn phase71_nested_receipt_fields_must_be_unique() {
    let driver = driver(Arc::new(|_, url, _, _| {
        match url.strip_prefix(BASE).unwrap() {
            LOGIN => Ok(login()),
            SEARCH => Ok(observed("checkout-01", 0, order().amount().get())),
            VERIFY => {
                let mut reply = receipt("checkout-01", order().amount().get());
                reply.body = format!(r#"{{"resultCode":0,"data":{{"invoice":"checkout-01","amount":1,"amount":{},"referenceNumber":"{REF}"}}}}"#, order().amount().get()).into_bytes();
                Ok(reply)
            }
            _ => panic!("unexpected fixture request"),
        }
    }));
    assert_eq!(
        driver.verify(&trusted()).await.unwrap_err(),
        invalid(Operation::Verify)
    );
}
fn financial() -> FinancialRequest {
    FinancialRequest {
        transaction: TransactionRequest {
            payment: trusted(),
            reference: Some(receipt_ref()),
        },
        operation_key: "operation-1".into(),
    }
}

#[tokio::test]
async fn wire_contract_create_verify_duplicate_and_confirm() {
    let calls = Arc::new(AtomicUsize::new(0));
    let remote = calls.clone();
    let driver = driver(Arc::new(move |method, url, headers, bytes| {
        assert_eq!(*method, Method::POST);
        assert_eq!(headers[REFERER], "https://merchant.example");
        let body: Value = serde_json::from_slice(bytes).unwrap();
        let path = url.strip_prefix(BASE).unwrap();
        if path == LOGIN {
            assert!(headers.get(AUTHORIZATION).is_none());
            assert_eq!(
                body,
                json!({"username":"offline-user","password":"offline-password"})
            );
            return Ok(login());
        }
        assert_eq!(headers[AUTHORIZATION], "Bearer offline-token");
        assert!(headers[AUTHORIZATION].is_sensitive());
        match remote.fetch_add(1, Ordering::SeqCst) {
            0 => {
                assert_eq!(path, PURCHASE);
                assert_eq!(body["invoice"], "checkout-01");
                assert_eq!(body["amount"], 250000);
                assert_eq!(body["serviceCode"], "8");
                assert_eq!(body["serviceType"], "PURCHASE");
                assert_eq!(body["terminalNumber"], TERMINAL);
                assert_eq!(body["callbackApi"], "https://merchant.example/callback");
                let date = body["invoiceDate"].as_str().unwrap().as_bytes();
                assert_eq!(date.len(), 10);
                assert_eq!((date[4], date[7]), (b'-', b'-'));
                assert!(
                    date.iter()
                        .enumerate()
                        .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
                );
                assert_eq!(body["description"], "Offline test");
                Ok(created())
            }
            1 | 3 | 5 | 6 => {
                assert_eq!(path, SEARCH);
                assert_eq!(body, json!({"invoiceId":"checkout-01","checkVerify":true}));
                Ok(observed(
                    "checkout-01",
                    if remote.load(Ordering::SeqCst) == 2 {
                        0
                    } else {
                        13034
                    },
                    250000,
                ))
            }
            2 | 4 => {
                assert_eq!(path, VERIFY);
                assert_eq!(
                    body,
                    json!({"invoice":"checkout-01","urlId":ID,"checkVerify":true})
                );
                Ok(if remote.load(Ordering::SeqCst) == 3 {
                    receipt("checkout-01", 250000)
                } else {
                    code(13428)
                })
            }
            7 => {
                assert_eq!(path, CONFIRM);
                assert_eq!(body, json!({"invoice":"checkout-01","urlId":ID}));
                Ok(receipt("checkout-01", 250000))
            }
            _ => panic!("unexpected dispatch"),
        }
    }));
    let payment = driver.create(&order()).await.unwrap();
    assert_eq!(payment.payment_id().as_str(), ID);
    assert_eq!(payment.redirect_url().as_str(), format!("{BASE}/{ID}"));
    assert!(driver.operations().settlement_required);
    assert!(driver.capabilities().repeatable_verification);
    let callback = CallbackRequest::get(
        "invoiceId=checkout-01&status=success&referenceNumber=forged&trackId=1",
    );
    assert!(driver.validate_callback(callback, &trusted()).unwrap());
    assert_eq!(
        driver.callback_authority(callback),
        Err(DriverError::Callback)
    );
    assert_eq!(
        driver.verify(&trusted()).await.unwrap(),
        VerificationReceipt::Verified(receipt_ref())
    );
    assert_eq!(
        driver.verify(&trusted()).await.unwrap(),
        VerificationReceipt::AlreadyVerified(Some(receipt_ref()))
    );
    assert_eq!(
        driver.settle(&financial()).await.unwrap().reference,
        Some(receipt_ref())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn rejects_malformed_callbacks_config_and_wrong_origin_without_dispatch() {
    let driver = driver(Arc::new(|_, _, _, _| panic!("must not dispatch")));
    for query in [
        "invoiceId=other&status=success",
        "invoiceId=checkout-01&status=success&status=failed",
        "invoiceId=checkout-01&invoiceId=other&status=success",
        "invoiceId=checkout-01&status=unknown&referenceNumber=1&referenceNumber=2",
        "invoiceId=checkout-01&status=paid",
        "status=success",
    ] {
        assert_eq!(
            driver.validate_callback(CallbackRequest::get(query), &trusted()),
            Err(DriverError::Callback)
        );
    }
    assert!(
        driver
            .validate_callback(
                CallbackRequest::get("invoiceId=checkout-01&status=unknown"),
                &trusted()
            )
            .unwrap()
    );
    for status in ["failed", "cancel", "expire"] {
        assert!(
            !driver
                .validate_callback(
                    CallbackRequest::get(&format!("invoiceId=checkout-01&status={status}")),
                    &trusted()
                )
                .unwrap()
        );
    }
    assert!(
        driver
            .validate_callback(
                CallbackRequest::new(
                    CallbackPayload::PostForm("invoiceId=checkout-01&status=success"),
                    &[]
                ),
                &trusted()
            )
            .is_err()
    );
    let wrong = CreatePayment::new(
        Rial::new(250000).unwrap(),
        "Order",
        "https://other.example/callback",
    )
    .unwrap()
    .with_order_id("checkout-01")
    .unwrap();
    assert_eq!(
        driver.create(&wrong).await.err().unwrap(),
        GatewayError::InvalidCallbackUrl.into()
    );
    for origin in [
        "http://merchant.example",
        "https://merchant.example/callback",
        "https://u@merchant.example",
        "https://merchant.example/?secret=1",
    ] {
        assert!(
            DorsaConfig::production(DorsaEndpoint::Dorsa1, TERMINAL, "user", "password", origin)
                .is_err()
        );
    }
    assert!(
        DorsaConfig::production(
            DorsaEndpoint::Dorsa1,
            0,
            "u",
            "p",
            "https://merchant.example"
        )
        .is_err()
    );
    assert!(
        config(DorsaEndpoint::Dorsa1)
            .with_timeout(Duration::ZERO)
            .is_err()
    );
    let disabled = DorsaDriver::new(config(DorsaEndpoint::Dorsa1)).unwrap();
    assert!(!disabled.operations().reverse);
    assert_eq!(
        disabled.reverse(&financial()).await,
        Err(DriverError::Unsupported(Operation::Reverse))
    );
    assert!(!driver.operations().cancel);
    assert!(!driver.operations().refund);
    assert_eq!(
        driver.cancel(&financial()).await,
        Err(DriverError::Unsupported(Operation::Cancel))
    );
    assert_eq!(
        driver
            .refund(&crate::RefundPayment {
                payment: financial(),
                amount: order().amount()
            })
            .await,
        Err(DriverError::Unsupported(Operation::Refund))
    );
}

#[tokio::test]
async fn invalid_credentials_create_rejection_and_ambiguity_have_no_internal_retry() {
    let rejected = driver(Arc::new(|_, url, _, _| {
        assert!(url.ends_with(LOGIN));
        Ok(code(13352))
    }));
    assert_eq!(
        rejected.create(&order()).await.err().unwrap(),
        reject(Operation::Create, Rejection::ProviderCode(13352))
    );
    for (result, expected) in [
        (
            Ok(code(13055)),
            reject(Operation::Create, Rejection::ProviderCode(13055)),
        ),
        (
            Ok(code(13003)),
            unknown(Operation::Create, Failure::ProviderCode(13003)),
        ),
        (
            Ok(code(13005)),
            unknown(Operation::Create, Failure::ProviderCode(13005)),
        ),
        (
            Err(Failure::Timeout),
            unknown(Operation::Create, Failure::Timeout),
        ),
        (
            Ok(success(
                json!({"urlId":ID,"url":"https://attacker.example/payment"}),
            )),
            invalid(Operation::Create),
        ),
        (
            Ok(response(200, json!({"resultCode":0}))),
            invalid(Operation::Create),
        ),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let remote = calls.clone();
        let result = std::sync::Mutex::new(Some(result));
        let driver = driver(Arc::new(move |_, url, _, _| {
            if url.ends_with(LOGIN) {
                return Ok(login());
            }
            assert!(url.ends_with(PURCHASE));
            remote.fetch_add(1, Ordering::SeqCst);
            result.lock().unwrap().take().expect("only one mutation")
        }));
        assert_eq!(driver.create(&order()).await.err().unwrap(), expected);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn authenticated_inquiry_and_receipts_enforce_invoice_authority_amount_reference() {
    for case in 0..4 {
        let driver = driver(Arc::new(move |_, url, _, _| {
            if url.ends_with(LOGIN) {
                return Ok(login());
            }
            assert!(url.ends_with(SEARCH));
            Ok(match case {
                0 => observed("checkout-01", 0, 250001),
                1 => observed("wrong", 0, 250000),
                2 => success(
                    json!({"status":0,"invoice":"checkout-01","url":"other-id","amount":250000,"referenceNumber":REF}),
                ),
                _ => observed("checkout-01", 13025, 250000),
            })
        }));
        assert!(driver.verify(&trusted()).await.is_err());
    }
    for case in 0..4 {
        let count = Arc::new(AtomicUsize::new(0));
        let remote = count.clone();
        let driver = driver(Arc::new(move |_, url, _, _| {
            if url.ends_with(LOGIN) {
                return Ok(login());
            }
            if url.ends_with(SEARCH) {
                return Ok(observed(
                    "checkout-01",
                    if remote.load(Ordering::SeqCst) == 0 {
                        0
                    } else {
                        13033
                    },
                    250000,
                ));
            }
            assert!(url.ends_with(VERIFY));
            remote.fetch_add(1, Ordering::SeqCst);
            match case {
                0 => Ok(receipt("checkout-01", 1)),
                1 => Ok(success(
                    json!({"invoice":"checkout-01","amount":250000,"referenceNumber":"other"}),
                )),
                2 => Ok(code(13029)), // duplicate needs a verified/confirmed observation
                _ => Err(Failure::Timeout),
            }
        }));
        assert!(matches!(
            driver.verify(&trusted()).await,
            Err(DriverError::Core(GatewayError::Indeterminate { .. }))
        ));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn inquiry_finalization_duplicate_and_reversal_use_authenticated_state() {
    let count = Arc::new(AtomicUsize::new(0));
    let remote = count.clone();
    let driver = driver(Arc::new(move |_, url, _, body| {
        if url.ends_with(LOGIN) {
            return Ok(login());
        }
        let body: Value = serde_json::from_slice(body).unwrap();
        match remote.fetch_add(1, Ordering::SeqCst) {
            0 | 1 | 3 | 4 => {
                assert!(url.ends_with(SEARCH));
                assert_eq!(body, json!({"invoiceId":"checkout-01","checkVerify":true}));
                Ok(observed("checkout-01", 13029, 250000))
            }
            2 => {
                assert!(url.ends_with(CONFIRM));
                assert_eq!(body, json!({"invoice":"checkout-01","urlId":ID}));
                Ok(code(13029))
            }
            _ => panic!("already confirmed links cannot be reversed"),
        }
    }));
    assert_eq!(
        driver
            .inquiry(&financial().transaction)
            .await
            .unwrap()
            .status,
        InquiryStatus::Settled
    );
    assert_eq!(
        driver.settle(&financial()).await.unwrap().reference,
        Some(receipt_ref())
    );
    assert_eq!(
        driver.reverse(&financial()).await,
        Err(reject(Operation::Reverse, Rejection::ProviderCode(13029)))
    );
    assert_eq!(count.load(Ordering::SeqCst), 5);
    for verified_reverse in [true, false] {
        let reversed = Arc::new(AtomicUsize::new(0));
        let remote = reversed.clone();
        let driver = self::driver(Arc::new(move |_, url, _, body| {
            if url.ends_with(LOGIN) {
                return Ok(login());
            }
            if url.ends_with(SEARCH) {
                let state = if remote.load(Ordering::SeqCst) == 0 || !verified_reverse {
                    13034
                } else {
                    13033
                };
                return Ok(observed("checkout-01", state, 250000));
            }
            assert!(url.ends_with(REVERSE));
            assert_eq!(
                serde_json::from_slice::<Value>(body).unwrap(),
                json!({"invoice":"checkout-01","urlId":ID})
            );
            remote.fetch_add(1, Ordering::SeqCst);
            Ok(code(0))
        }));
        let result = driver.reverse(&financial()).await;
        if verified_reverse {
            assert_eq!(result.unwrap().reference, Some(receipt_ref()));
        } else {
            assert!(matches!(
                result,
                Err(DriverError::Core(GatewayError::Indeterminate { .. }))
            ));
        }
        assert_eq!(reversed.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn only_documented_terminal_base_paths_are_selectable() {
    for endpoint in [
        DorsaEndpoint::Dorsa1,
        DorsaEndpoint::Dorsa2,
        DorsaEndpoint::Dorsa3,
        DorsaEndpoint::NvcService,
    ] {
        let base = format!("{HOST}/{}", endpoint.as_str());
        let expected = base.clone();
        let mut driver = DorsaDriver::new(config(endpoint)).unwrap();
        driver.transport.fixture = Some(Arc::new(move |_, url, _, _| {
            let path = url.strip_prefix(&base).unwrap();
            match path {
                LOGIN => Ok(login()),
                PURCHASE => Ok(success(json!({"urlId":ID,"url":format!("{base}/{ID}")}))),
                _ => panic!("undocumented endpoint"),
            }
        }));
        assert_eq!(
            driver
                .create(&order())
                .await
                .unwrap()
                .redirect_url()
                .as_str(),
            format!("{expected}/{ID}")
        );
    }
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn durable_concurrent_callbacks_require_final_confirmation_before_fulfillment() {
    use crate::{PaymentState, http::fixture::manager, laravel::AttemptOutcome};
    let invoice = Arc::new(std::sync::Mutex::new(String::new()));
    let merchant = invoice.clone();
    let verifies = Arc::new(AtomicUsize::new(0));
    let confirms = Arc::new(AtomicUsize::new(0));
    let remote_verify = verifies.clone();
    let remote_confirm = confirms.clone();
    let driver = driver(Arc::new(move |_, url, _, body| {
        if url.ends_with(LOGIN) {
            return Ok(login());
        }
        let body: Value = serde_json::from_slice(body).unwrap();
        let mut invoice = merchant.lock().unwrap();
        if url.ends_with(PURCHASE) {
            assert!(invoice.is_empty());
            *invoice = body["invoice"].as_str().unwrap().to_owned();
            assert_eq!(invoice.len(), 48);
            return Ok(created());
        }
        if url.ends_with(SEARCH) {
            assert_eq!(body["invoiceId"], *invoice);
            let state = if remote_confirm.load(Ordering::SeqCst) > 0 {
                13029
            } else if remote_verify.load(Ordering::SeqCst) > 0 {
                13034
            } else {
                0
            };
            return Ok(observed(&invoice, state, 250000));
        }
        assert_eq!(body["invoice"], *invoice);
        assert_eq!(body["urlId"], ID);
        if url.ends_with(VERIFY) {
            remote_verify.fetch_add(1, Ordering::SeqCst);
            return Ok(receipt(&invoice, 250000));
        }
        assert!(url.ends_with(CONFIRM));
        remote_confirm.fetch_add(1, Ordering::SeqCst);
        Ok(receipt(&invoice, 250000))
    }));
    let (_db, manager) = manager(driver).await;
    assert_eq!(
        manager
            .create("dorsa-one", None, &order())
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
    assert!(
        manager
            .handle_callback("dorsa-one", "invoiceId=wrong&status=success")
            .await
            .is_err()
    );
    let query = format!(
        "invoiceId={}&status=success&referenceNumber=advisory",
        invoice.lock().unwrap()
    );
    let (a, b) = tokio::join!(
        manager.handle_callback("dorsa-one", &query),
        manager.handle_callback("dorsa-one", &query)
    );
    assert!(a.is_ok());
    assert!(b.is_ok());
    assert_eq!(
        manager.lookup("dorsa-one").await.unwrap().unwrap().state,
        PaymentState::Verified
    );
    assert_eq!(verifies.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager
            .fulfill_once("dorsa-one", |_| Box::pin(async {
                panic!("premature fulfillment")
            }))
            .await,
        Err(crate::laravel::PaymentError::NotVerified)
    );
    let (a, b) = tokio::join!(
        manager.settle("dorsa-one", "confirm-once"),
        manager.settle("dorsa-one", "confirm-once")
    );
    assert!(a.is_ok());
    assert!(b.is_ok());
    let final_attempt = manager.settle("dorsa-one", "confirm-once").await.unwrap();
    assert_eq!(final_attempt.outcome, AttemptOutcome::Succeeded);
    assert_eq!(
        manager.lookup("dorsa-one").await.unwrap().unwrap().state,
        PaymentState::Settled
    );
    assert_eq!(confirms.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .fulfill_once("dorsa-one", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert!(
        !manager
            .fulfill_once("dorsa-one", |_| Box::pin(async {
                panic!("duplicate fulfillment")
            }))
            .await
            .unwrap()
    );
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn durable_recovery_rechecks_duplicate_verify_and_never_resends_uncertain_confirm() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::{
            AttemptOutcome,
            reconciliation::{JobKind, Reconciler, ReconciliationConfig, ReviewDecision},
        },
    };
    let invoice = std::sync::Mutex::new(String::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let remote = calls.clone();
    let confirms = Arc::new(AtomicUsize::new(0));
    let remote_confirm = confirms.clone();
    let driver = driver(Arc::new(move |_, url, _, body| {
        if url.ends_with(LOGIN) {
            return Ok(login());
        }
        let body: Value = serde_json::from_slice(body).unwrap();
        let mut invoice = invoice.lock().unwrap();
        if url.ends_with(PURCHASE) {
            *invoice = body["invoice"].as_str().unwrap().to_owned();
            return Ok(created());
        }
        if url.ends_with(SEARCH) {
            assert_eq!(body["invoiceId"], *invoice);
            let status = if remote_confirm.load(Ordering::SeqCst) > 0 {
                13029
            } else if remote.load(Ordering::SeqCst) > 0 {
                13034
            } else {
                0
            };
            return Ok(observed(&invoice, status, 250000));
        }
        assert_eq!(body["invoice"], *invoice);
        if url.ends_with(VERIFY) {
            if remote.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(Failure::Timeout);
            }
            return Ok(code(13428));
        }
        assert!(url.ends_with(CONFIRM));
        remote_confirm.fetch_add(1, Ordering::SeqCst);
        Err(Failure::Timeout)
    }));
    let (_db, manager) = manager(driver).await;
    manager
        .create("dorsa-recovery", None, &order())
        .await
        .unwrap();
    assert!(manager.verify_payment("dorsa-recovery").await.is_err());
    assert_eq!(
        manager
            .lookup("dorsa-recovery")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Unknown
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
    assert_eq!(worker.run_batch().await.unwrap().completed, 1);
    assert_eq!(
        manager
            .lookup("dorsa-recovery")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(manager.settle("dorsa-recovery", "confirm").await.is_err());
    assert_eq!(
        manager
            .settle("dorsa-recovery", "confirm")
            .await
            .unwrap()
            .outcome,
        AttemptOutcome::Unknown
    );
    assert_eq!(
        manager
            .lookup("dorsa-recovery")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Unknown
    );
    assert_eq!(worker.run_batch().await.unwrap().manual_review, 1);
    let review = worker.reviews(None, 10).await.unwrap().pop().unwrap();
    assert_eq!(review.key.kind, JobKind::Financial);
    assert_eq!(confirms.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager
            .fulfill_once("dorsa-recovery", |_| Box::pin(async {
                panic!("unconfirmed fulfillment")
            }))
            .await,
        Err(crate::laravel::PaymentError::NotVerified)
    );
    worker
        .resolve_review(
            &review,
            &ProviderReference::new("operator").unwrap(),
            &ProviderReference::new("authenticated-provider-record").unwrap(),
            ReviewDecision::FinancialApplied(OperationReceipt {
                reference: Some(receipt_ref()),
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        manager
            .lookup("dorsa-recovery")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Settled
    );
    assert!(
        manager
            .fulfill_once("dorsa-recovery", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert_eq!(confirms.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn ambiguous_purchase_recovers_authority_without_creating_again() {
    use crate::{
        PaymentState,
        http::fixture::manager,
        laravel::reconciliation::{JobKind, Reconciler, ReconciliationConfig, ReviewDecision},
    };
    let invoice = std::sync::Mutex::new(String::new());
    let creates = Arc::new(AtomicUsize::new(0));
    let remote = creates.clone();
    let driver = driver(Arc::new(move |_, url, _, bytes| {
        if url.ends_with(LOGIN) {
            return Ok(login());
        }
        let mut invoice = invoice.lock().unwrap();
        let body: Value = serde_json::from_slice(bytes).unwrap();
        if url.ends_with(PURCHASE) {
            remote.fetch_add(1, Ordering::SeqCst);
            *invoice = body["invoice"].as_str().unwrap().to_owned();
            return Err(Failure::Timeout);
        }
        if url.ends_with(SEARCH) {
            assert_eq!(body["invoiceId"], *invoice);
            return Ok(observed(&invoice, 0, 250000));
        }
        assert!(url.ends_with(VERIFY));
        assert_eq!(body["invoice"], *invoice);
        assert_eq!(body["urlId"], ID);
        Ok(receipt(&invoice, 250000))
    }));
    let (_db, manager) = manager(driver).await;
    assert!(
        manager
            .create("dorsa-creation-recovery", None, &order())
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
    assert_eq!(review.key.kind, JobKind::Create);
    worker
        .resolve_review(
            &review,
            &ProviderReference::new("operator").unwrap(),
            &ProviderReference::new("original-provider-invoice").unwrap(),
            ReviewDecision::RecoverAuthority(PaymentId::parse(ID).unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(worker.run_batch().await.unwrap().completed, 1);
    assert_eq!(
        manager
            .lookup("dorsa-creation-recovery")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(
        manager
            .fulfill_once("dorsa-creation-recovery", |_| Box::pin(async {
                panic!("unconfirmed fulfillment")
            }))
            .await,
        Err(crate::laravel::PaymentError::NotVerified)
    );
    assert_eq!(creates.load(Ordering::SeqCst), 1);
}
