use super::*;
use laravel_database::db::migrations::MigrationsInternals;
use laravel_rust_iran_payment::{
    CallbackPayload, CallbackRequest, FinancialRequest, GatewayOperations, InquiryReceipt,
    InquiryStatus, OperationReceipt, RefundPayment, TransactionRequest,
    laravel::OperationResolution,
};
use serde::Deserialize;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ready,
    Pause,
    Unknown,
    Reject,
}

struct FinancialProbe {
    settle_calls: AtomicUsize,
    refund_calls: AtomicUsize,
    reverse_calls: AtomicUsize,
    started: Notify,
    release: Notify,
    settle: Mode,
    refund: Mode,
}

#[derive(Clone)]
struct FinancialDriver {
    base: Driver,
    probe: Arc<FinancialProbe>,
    partial_refunds: bool,
}

impl FinancialDriver {
    fn new(settle: Mode, refund: Mode, partial_refunds: bool) -> Self {
        Self {
            base: Driver::new(CreateMode::Success, VerifyMode::Success),
            probe: Arc::new(FinancialProbe {
                settle_calls: AtomicUsize::new(0),
                refund_calls: AtomicUsize::new(0),
                reverse_calls: AtomicUsize::new(0),
                started: Notify::new(),
                release: Notify::new(),
                settle,
                refund,
            }),
            partial_refunds,
        }
    }

    async fn result(
        &self,
        mode: Mode,
        operation: Operation,
    ) -> Result<OperationReceipt, DriverError> {
        match mode {
            Mode::Pause => {
                self.probe.started.notify_one();
                self.probe.release.notified().await;
            }
            Mode::Unknown => return Err(timeout(operation)),
            Mode::Reject => return Err(DriverError::Rejected(reference("refused"))),
            Mode::Ready => {}
        }
        Ok(OperationReceipt {
            reference: Some(reference("operation-reference")),
        })
    }
}

#[derive(Deserialize)]
struct JsonCallback {
    authority: String,
    ok: bool,
}

fn signed_callback(callback: CallbackRequest<'_>) -> Result<(PaymentId, bool), DriverError> {
    if !callback
        .header_values("x-fixture-signature")
        .eq([b"offline-test".as_slice()])
    {
        return Err(DriverError::Callback);
    }
    let signal = match callback.payload {
        CallbackPayload::PostJson(raw) => serde_json::from_slice::<JsonCallback>(raw)
            .map(|payload| (payload.authority, payload.ok))
            .map_err(|_| DriverError::Callback)?,
        CallbackPayload::PostForm(_) => {
            let fields = callback.fields().unwrap().collect::<Vec<_>>();
            let mut authorities = fields.iter().filter(|(key, _)| key == "authority");
            let (_, authority) = authorities.next().ok_or(DriverError::Callback)?;
            if authorities.next().is_some() {
                return Err(DriverError::Callback);
            }
            (
                authority.to_string(),
                fields
                    .iter()
                    .any(|(key, value)| key == "ok" && value == "1"),
            )
        }
        _ => return Err(DriverError::Callback),
    };
    Ok((
        PaymentId::parse(&signal.0).map_err(|_| DriverError::Callback)?,
        signal.1,
    ))
}

impl GatewayDriver for FinancialDriver {
    fn capabilities(&self) -> GatewayCapabilities {
        self.base.capabilities()
    }

    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            inquiry: true,
            settle: true,
            settlement_required: true,
            reverse: true,
            refund: true,
            partial_refunds: self.partial_refunds,
            cancel: true,
            ..GatewayOperations::default()
        }
    }

    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        self.base.create(request)
    }

    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        self.base.verify(request)
    }

    fn callback_authority(&self, callback: CallbackRequest<'_>) -> Result<PaymentId, DriverError> {
        signed_callback(callback).map(|(id, _)| id)
    }

    fn validate_callback(
        &self,
        callback: CallbackRequest<'_>,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        if let CallbackPayload::GetQuery(query) = callback.payload {
            return self.base.callback_allows_verification(query, request);
        }
        let (id, should_verify) = signed_callback(callback)?;
        if &id != request.payment_id() {
            return Err(DriverError::Callback);
        }
        Ok(should_verify)
    }

    fn inquiry<'a>(&'a self, _: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async {
            Ok(InquiryReceipt {
                status: InquiryStatus::Verified,
                reference: None,
            })
        })
    }

    fn settle<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            self.probe.settle_calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                request.transaction.payment.original_amount().get(),
                ORDER_AMOUNT
            );
            assert_eq!(
                request.transaction.reference.as_ref().unwrap().as_str(),
                "provider-reference/801"
            );
            self.result(self.probe.settle, Operation::Settle).await
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundPayment) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            self.probe.refund_calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                request.payment.transaction.payment.original_amount().get(),
                ORDER_AMOUNT
            );
            self.result(self.probe.refund, Operation::Refund).await
        })
    }

    fn reverse<'a>(&'a self, _: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            self.probe.reverse_calls.fetch_add(1, Ordering::SeqCst);
            self.result(Mode::Ready, Operation::Reverse).await
        })
    }

    fn cancel<'a>(&'a self, _: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move { self.result(Mode::Ready, Operation::Cancel).await })
    }
}

fn reference(raw: &str) -> ProviderReference {
    ProviderReference::new(raw).unwrap()
}

fn rial(amount: u64) -> Rial {
    Rial::new(amount).unwrap()
}

async fn verified(manager: &PaymentManager, key: &str) {
    manager
        .create(key, None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    assert_eq!(
        manager.verify_payment(key).await.unwrap().state,
        PaymentState::Verified
    );
}

#[tokio::test]
async fn phase71_settlement_policy_survives_mixed_manager_instances() {
    let harness = Harness::new(Driver::new(CreateMode::Success, VerifyMode::Success)).await;
    let earlier = &harness.manager;
    earlier
        .create("provisional", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    verified(earlier, "historical").await;

    let (_app, connection, _) = harness.independent().await;
    let mut registry = GatewayRegistry::default();
    registry
        .register(
            "fixture",
            "provider_account_1",
            FinancialDriver::new(Mode::Ready, Mode::Ready, true),
        )
        .unwrap();
    let stricter = PaymentManager::new(connection, registry, Some("fixture".to_owned())).unwrap();
    assert_eq!(
        stricter.verify_payment("provisional").await.unwrap().state,
        PaymentState::Verified
    );
    assert_eq!(
        earlier
            .fulfill_once("provisional", |_| Box::pin(async {
                panic!("provisional fulfillment")
            }))
            .await,
        Err(PaymentError::NotVerified)
    );
    assert_eq!(
        stricter
            .fulfill_once("historical", |_| Box::pin(async {
                panic!("stricter fulfillment")
            }))
            .await,
        Err(PaymentError::NotVerified)
    );
    assert_eq!(
        earlier
            .fulfill_once("historical", |_| Box::pin(async {
                panic!("unlatched settlement")
            }))
            .await,
        Err(PaymentError::NotVerified)
    );
    assert_eq!(
        stricter
            .settle("provisional", "confirm")
            .await
            .unwrap()
            .outcome,
        AttemptOutcome::Succeeded
    );
    assert!(
        earlier
            .fulfill_once("provisional", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn stricter_policy_is_latched_when_verification_does_not_dispatch() {
    let weak_driver = Driver::new(CreateMode::Success, VerifyMode::Wait);
    let harness = Harness::new(weak_driver.clone()).await;
    let earlier = &harness.manager;
    earlier
        .create("in_flight", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();

    let (_app, connection, _) = harness.independent().await;
    let mut registry = GatewayRegistry::default();
    let strict_driver = FinancialDriver::new(Mode::Ready, Mode::Ready, true);
    registry
        .register("fixture", "provider_account_1", strict_driver.clone())
        .unwrap();
    let stricter = PaymentManager::new(connection, registry, Some("fixture".to_owned())).unwrap();

    let task = tokio::spawn({
        let earlier = earlier.clone();
        async move { earlier.verify_payment("in_flight").await }
    });
    weak_driver.0.verify_started.notified().await;
    let observed = stricter.verify_payment("in_flight").await;
    weak_driver.0.verify_release.notify_one();
    assert_eq!(observed.unwrap().state, PaymentState::Pending);
    assert_eq!(task.await.unwrap().unwrap().state, PaymentState::Verified);
    assert_eq!(strict_driver.base.0.verify_calls.load(Ordering::SeqCst), 0);

    verified(earlier, "verified_before_change").await;
    assert_eq!(
        stricter
            .verify_payment("verified_before_change")
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(strict_driver.base.0.verify_calls.load(Ordering::SeqCst), 0);
    for key in ["in_flight", "verified_before_change"] {
        assert_eq!(
            earlier
                .fulfill_once(key, |_| Box::pin(async { Ok(()) }))
                .await,
            Err(PaymentError::NotVerified),
            "{key} required confirmed settlement",
        );
    }
}

#[tokio::test]
async fn phase71_oversized_callbacks_are_rejected_before_provider_dispatch() {
    let driver = FinancialDriver::new(Mode::Ready, Mode::Ready, true);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    manager
        .create("bounded", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let json = format!(
        r#"{{"authority":"offline-1","ok":true,"padding":"{}"}}"#,
        "x".repeat(65_536)
    );
    let headers: &[(&str, &[u8])] = &[("x-fixture-signature", b"offline-test")];
    let callback = CallbackRequest::new(CallbackPayload::PostJson(json.as_bytes()), headers);
    let blocked = PaymentError::Gateway(DriverError::Callback);
    assert_eq!(
        manager
            .handle_callback_request("bounded", callback)
            .await
            .unwrap_err(),
        blocked
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", callback)
            .await
            .unwrap_err(),
        blocked
    );
    let large_header = [0; 16_384];
    let excessive = [
        ("x-fixture-signature", b"offline-test".as_slice()),
        ("x-extra", large_header.as_slice()),
    ];
    let json = br#"{"authority":"offline-1","ok":true}"#;
    let callback = CallbackRequest::new(CallbackPayload::PostJson(json), &excessive);
    assert_eq!(
        manager
            .handle_callback_request("bounded", callback)
            .await
            .unwrap_err(),
        PaymentError::Gateway(DriverError::Callback)
    );
    assert_eq!(driver.base.0.verify_calls.load(Ordering::SeqCst), 0);

    let normal = CallbackRequest::new(CallbackPayload::PostJson(json), headers);
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", normal)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(driver.base.0.verify_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn registered_driver_validates_and_correlates_form_json_and_get_callbacks() {
    let driver = FinancialDriver::new(Mode::Ready, Mode::Ready, true);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    manager
        .create("form", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let headers: &[(&str, &[u8])] = &[("X-Fixture-Signature", b"offline-test")];
    let form = CallbackRequest::new(
        CallbackPayload::PostForm("authority=offline-1&ok=1&amount=1"),
        headers,
    );
    for payload in [
        CallbackRequest::new(form.payload, &[]),
        CallbackRequest::new(
            CallbackPayload::PostForm("authority=offline-1&authority=wrong&ok=1"),
            headers,
        ),
        CallbackRequest::new(
            CallbackPayload::PostForm("authority=offline-2&ok=1"),
            headers,
        ),
    ] {
        assert!(matches!(
            manager.handle_callback_request("form", payload).await,
            Err(PaymentError::Gateway(DriverError::Callback))
        ));
    }
    assert_eq!(driver.base.0.verify_calls.load(Ordering::SeqCst), 0);
    for _ in 0..2 {
        assert_eq!(
            manager
                .handle_gateway_callback("fixture", form)
                .await
                .unwrap()
                .state,
            PaymentState::Verified
        );
    }
    assert_eq!(driver.base.0.verify_calls.load(Ordering::SeqCst), 1);
    manager
        .create("json", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let json = CallbackRequest::new(
        CallbackPayload::PostJson(br#"{"authority":"offline-2","ok":true,"amount":1}"#),
        headers,
    );
    assert_eq!(
        manager
            .handle_gateway_callback("fixture", json)
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    manager
        .create("get", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    assert_eq!(
        manager
            .handle_callback("get", "Authority=offline-3&Status=OK")
            .await
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert_eq!(driver.base.0.verify_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn sequential_checkouts_keep_old_authorities_and_require_safe_closure() {
    let driver = FinancialDriver::new(Mode::Ready, Mode::Ready, true);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    let (_peer_app, _peer_connection, peer) = harness.independent().await;
    let request = order(ORDER_AMOUNT);
    manager.create("multi", None, &request).await.unwrap();
    assert!(matches!(
        manager
            .start_attempt("multi", "second", None, &request)
            .await,
        Err(PaymentError::InvalidTransition)
    ));
    let cancelled = manager
        .cancel_payment("multi", "cancel-original")
        .await
        .unwrap();
    assert_eq!(cancelled.outcome, AttemptOutcome::Succeeded);
    let (a, b) = tokio::join!(
        manager.start_attempt("multi", "second", None, &request),
        peer.start_attempt("multi", "second", None, &request),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(driver.base.0.create_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        manager
            .intent("multi")
            .await
            .unwrap()
            .unwrap()
            .active_checkout_number,
        2
    );
    let history = manager.checkout_attempts("multi").await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|record| record.state)
            .collect::<Vec<_>>(),
        [PaymentState::Cancelled, PaymentState::Pending]
    );
    assert_eq!(
        history[0].transaction.as_ref().unwrap().authority.as_str(),
        "offline-1"
    );
    assert_eq!(
        history[1].transaction.as_ref().unwrap().authority.as_str(),
        "offline-2"
    );
    let headers: &[(&str, &[u8])] = &[("X-Fixture-Signature", b"offline-test")];
    let stale = CallbackRequest::new(
        CallbackPayload::PostForm("authority=offline-1&ok=1"),
        headers,
    );
    assert!(matches!(
        manager.handle_gateway_callback("fixture", stale).await,
        Err(PaymentError::NotFound)
    ));
    assert!(matches!(
        manager.handle_callback_request("multi", stale).await,
        Err(PaymentError::Gateway(DriverError::Callback))
    ));
    assert!(matches!(
        manager.cancel_payment("multi", "cancel-original").await,
        Err(PaymentError::IdempotencyConflict)
    ));
    assert!(matches!(
        manager
            .start_attempt("multi", "second", None, &order(ORDER_AMOUNT + 1))
            .await,
        Err(PaymentError::IdempotencyConflict)
    ));
    manager
        .cancel_payment("multi", "cancel-second")
        .await
        .unwrap();
    manager
        .start_attempt("multi", "third", Some("alternate"), &request)
        .await
        .unwrap();
    assert!(matches!(
        manager
            .start_attempt("multi", "second", None, &request)
            .await,
        Err(PaymentError::InactiveCheckout)
    ));
    let history = manager.checkout_attempts("multi").await.unwrap();
    assert_eq!(
        history[2].transaction.as_ref().unwrap().account_binding,
        "provider_account_2"
    );
    assert_eq!(
        history[2].transaction.as_ref().unwrap().authority.as_str(),
        "offline-1"
    );
}

#[tokio::test]
async fn concurrent_settlement_and_partial_refunds_are_fenced_and_idempotent() {
    let driver = FinancialDriver::new(Mode::Pause, Mode::Pause, true);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    let (_peer_app, _peer_connection, peer) = harness.independent().await;
    verified(manager, "financial").await;
    assert!(matches!(
        manager
            .fulfill_once("financial", |_| Box::pin(async { Ok(()) }))
            .await,
        Err(PaymentError::NotVerified)
    ));
    let (settlement, ()) = tokio::join!(manager.settle("financial", "settle-1"), async {
        driver.probe.started.notified().await;
        assert_eq!(
            peer.settle("financial", "settle-1").await.unwrap().outcome,
            AttemptOutcome::Started
        );
        assert!(matches!(
            peer.settle("financial", "settle-2").await,
            Err(PaymentError::OperationPending)
        ));
        assert!(matches!(
            manager.refund("financial", "refund-1", rial(10_000)).await,
            Err(PaymentError::OperationPending)
        ));
        assert_eq!(
            manager.verify_payment("financial").await.unwrap().state,
            PaymentState::Unknown
        );
        driver.probe.release.notify_one();
    });
    let settlement = settlement.unwrap();
    assert_eq!(settlement.outcome, AttemptOutcome::Succeeded);
    assert_eq!(
        manager
            .settle("financial", "settle-1")
            .await
            .unwrap()
            .revision,
        settlement.revision
    );
    assert!(matches!(
        manager.settle("financial", "settle-2").await,
        Err(PaymentError::InvalidTransition)
    ));
    assert!(
        manager
            .fulfill_once("financial", |_| Box::pin(async { Ok(()) }))
            .await
            .unwrap()
    );
    assert_eq!(driver.probe.settle_calls.load(Ordering::SeqCst), 1);
    assert_eq!(driver.base.0.verify_calls.load(Ordering::SeqCst), 1);
    let (refund, ()) = tokio::join!(
        manager.refund("financial", "refund-1", rial(11_000)),
        async {
            driver.probe.started.notified().await;
            assert_eq!(
                peer.refund("financial", "refund-1", rial(11_000))
                    .await
                    .unwrap()
                    .outcome,
                AttemptOutcome::Started
            );
            assert!(matches!(
                manager.refund("financial", "refund-1", rial(10_000)).await,
                Err(PaymentError::IdempotencyConflict)
            ));
            assert!(matches!(
                peer.refund("financial", "refund-2", rial(11_000)).await,
                Err(PaymentError::OperationPending)
            ));
            driver.probe.release.notify_one();
        }
    );
    assert_eq!(refund.unwrap().outcome, AttemptOutcome::Succeeded);
    assert_eq!(
        manager.lookup("financial").await.unwrap().unwrap().state,
        PaymentState::PartiallyRefunded
    );
    assert!(matches!(
        manager.refund("financial", "refund-2", rial(9_001)).await,
        Err(PaymentError::RefundExceedsAvailable)
    ));
    driver.probe.release.notify_one();
    manager
        .refund("financial", "refund-2", rial(9_000))
        .await
        .unwrap();
    let current = manager.lookup("financial").await.unwrap().unwrap();
    assert_eq!(current.state, PaymentState::Refunded);
    assert!(current.fulfilled);
    assert!(
        !manager
            .fulfill_once("financial", |_| Box::pin(async { panic!("duplicate") }))
            .await
            .unwrap()
    );
    assert_eq!(
        manager.checkout_attempts("financial").await.unwrap()[0]
            .transaction
            .as_ref()
            .unwrap()
            .refunded_rial,
        ORDER_AMOUNT
    );
    assert_eq!(driver.probe.refund_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn interrupted_and_ambiguous_mutations_are_recovered_without_resending() {
    let driver = FinancialDriver::new(Mode::Pause, Mode::Unknown, true);
    let harness = Harness::new(driver.clone()).await;
    verified(&harness.manager, "recovery").await;
    tokio::select! {
        _ = harness.manager.settle("recovery", "lost-settlement") => panic!("fixture must pause"),
        _ = driver.probe.started.notified() => {}
    }
    let (_restarted, _connection, manager) = harness.independent().await;
    let pending = manager.settle("recovery", "lost-settlement").await.unwrap();
    assert_eq!(pending.outcome, AttemptOutcome::Started);
    assert!(!format!("{pending:?}").contains("lost-settlement"));
    assert_eq!(
        manager.inquiry("recovery").await.unwrap().status,
        InquiryStatus::Verified
    );
    assert_eq!(
        manager.lookup("recovery").await.unwrap().unwrap().state,
        PaymentState::Unknown
    );
    assert!(matches!(
        manager.reverse("recovery", "reverse-too-early").await,
        Err(PaymentError::OperationPending)
    ));
    let applied = manager
        .resolve_operation(
            "recovery",
            pending.revision,
            OperationResolution::Applied {
                evidence: reference("provider-ledger-settlement"),
                receipt: OperationReceipt {
                    reference: Some(reference("settlement-reference")),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        applied.receipt_reference,
        Some(reference("settlement-reference"))
    );
    assert_eq!(
        applied.resolution_reference,
        Some(reference("provider-ledger-settlement"))
    );
    assert_eq!(driver.probe.settle_calls.load(Ordering::SeqCst), 1);
    let amount = rial(5_000);
    assert!(matches!(
        manager.refund("recovery", "ambiguous-refund", amount).await,
        Err(PaymentError::Gateway(DriverError::Core(
            GatewayError::Indeterminate { .. }
        )))
    ));
    let attempt = manager
        .refund("recovery", "ambiguous-refund", amount)
        .await
        .unwrap();
    assert_eq!(attempt.outcome, AttemptOutcome::Unknown);
    let rejected = manager
        .resolve_operation(
            "recovery",
            attempt.revision,
            OperationResolution::NotApplied {
                evidence: reference("ledger-confirms-no-refund"),
            },
        )
        .await
        .unwrap();
    assert_eq!(rejected.outcome, AttemptOutcome::Rejected);
    assert_eq!(rejected.provider_code, Some(reference("request timed out")));
    assert_eq!(
        manager.lookup("recovery").await.unwrap().unwrap().state,
        PaymentState::Settled
    );
    assert!(matches!(
        manager
            .resolve_operation(
                "recovery",
                attempt.revision,
                OperationResolution::Applied {
                    evidence: reference("wrong"),
                    receipt: OperationReceipt::default(),
                }
            )
            .await,
        Err(PaymentError::InvalidTransition)
    ));
    assert_eq!(
        manager
            .refund("recovery", "ambiguous-refund", amount)
            .await
            .unwrap()
            .outcome,
        AttemptOutcome::Rejected
    );
    assert_eq!(driver.probe.refund_calls.load(Ordering::SeqCst), 1);
    assert!(
        manager
            .events("recovery")
            .await
            .unwrap()
            .iter()
            .any(|event| event.kind == EventKind::OperationResolved)
    );
}

#[tokio::test]
async fn partial_refund_and_unsupported_paths_do_not_dispatch() {
    let driver = FinancialDriver::new(Mode::Ready, Mode::Reject, false);
    let harness = Harness::new(driver.clone()).await;
    let manager = &harness.manager;
    verified(manager, "full-only").await;
    manager.settle("full-only", "settle").await.unwrap();
    assert!(matches!(
        manager.refund("full-only", "too-small", rial(1)).await,
        Err(PaymentError::PartialRefundUnsupported)
    ));
    assert_eq!(driver.probe.refund_calls.load(Ordering::SeqCst), 0);
    assert!(matches!(
        manager
            .refund("full-only", "full", rial(ORDER_AMOUNT))
            .await,
        Err(PaymentError::Gateway(DriverError::Rejected(_)))
    ));
    assert_eq!(
        manager.lookup("full-only").await.unwrap().unwrap().state,
        PaymentState::Settled
    );
    manager.reverse("full-only", "reverse").await.unwrap();
    assert_eq!(
        manager.lookup("full-only").await.unwrap().unwrap().state,
        PaymentState::Reversed
    );
    assert!(matches!(
        manager.reverse("full-only", "another").await,
        Err(PaymentError::InvalidTransition)
    ));
    assert_eq!(driver.probe.reverse_calls.load(Ordering::SeqCst), 1);
    manager
        .create("legacy", Some("alternate"), &order(ORDER_AMOUNT))
        .await
        .unwrap();
    assert!(matches!(
        manager.settle("legacy", "never").await,
        Err(PaymentError::Gateway(DriverError::Unsupported(
            Operation::Settle
        )))
    ));
    assert_eq!(manager.attempts("legacy").await.unwrap().len(), 1);
}

#[tokio::test]
async fn uncertain_creation_blocks_replacement_until_confirmed_closed() {
    let harness = Harness::new(Driver::new(CreateMode::Timeout, VerifyMode::Success)).await;
    let manager = &harness.manager;
    let request = order(ORDER_AMOUNT);
    assert!(manager.create("uncertain", None, &request).await.is_err());
    assert!(matches!(
        manager
            .start_attempt("uncertain", "next", Some("alternate"), &request)
            .await,
        Err(PaymentError::InvalidTransition)
    ));
    let history = manager.checkout_attempts("uncertain").await.unwrap();
    assert_eq!(history[0].account_binding, "provider_account_1");
    assert!(history[0].transaction.is_none());
    let proof = reference("signed-terminal-closure");
    assert!(matches!(
        manager
            .confirm_closed("uncertain", 2, PaymentState::Expired, &proof)
            .await,
        Err(PaymentError::InvalidTransition)
    ));
    assert_eq!(
        manager
            .confirm_closed("uncertain", 1, PaymentState::Expired, &proof)
            .await
            .unwrap()
            .state,
        PaymentState::Expired
    );
    assert_eq!(
        manager
            .events("uncertain")
            .await
            .unwrap()
            .last()
            .unwrap()
            .evidence_reference,
        Some(proof)
    );
    assert_eq!(
        manager
            .start_attempt("uncertain", "next", Some("alternate"), &request)
            .await
            .unwrap()
            .state,
        PaymentState::Pending
    );
}

#[tokio::test]
async fn migration_preserves_populated_phase_two_data_and_in_flight_verification() {
    let driver = Driver::new(CreateMode::Success, VerifyMode::Duplicate);
    let harness = Harness::unmigrated(driver).await;
    let registered = harness.app.resolve::<Migrations>().await;
    let phase_two = *registered
        .by_name()
        .into_iter()
        .find(|(name, _)| name.starts_with("2026_12_17_000000"))
        .unwrap()
        .1;
    let migrations = Migrations::__new(1, true, vec![phase_two]);
    let migrator = Migrator {
        connection: harness.connection.clone(),
        migrations: &migrations,
    };
    assert_eq!(migrator.migrate(|_| {}).await.unwrap(), 1);
    for sql in [
        "INSERT INTO iran_payment_transactions (order_key,gateway,account_binding,intent_digest,
            amount_rial,state,authority,redirect_url,reference,revision,fulfilled,created_at,updated_at)
            VALUES ('paid','fixture','provider_account_1','old-digest',20000,'verified',
            'old-paid','https://checkout.invalid/pay','legacy-reference',7,1,100,200)",
        "INSERT INTO iran_payment_transactions (order_key,gateway,account_binding,intent_digest,
            amount_rial,state,authority,revision,verify_until) VALUES
            ('in-progress','fixture','provider_account_1','old-digest',20000,'pending','old-pending',3,1)",
        "INSERT INTO iran_payment_transactions (order_key,gateway,account_binding,intent_digest,
            amount_rial,state) VALUES ('unsent','fixture','provider_account_1','old-digest',20000,'created')",
        "CREATE TABLE app_orders (payment_key TEXT REFERENCES iran_payment_transactions(order_key)
            ON DELETE CASCADE)",
        "INSERT INTO app_orders VALUES ('paid')",
        "INSERT INTO iran_payment_attempts (order_key,revision,operation,outcome,provider_code,started_at,finished_at)
            VALUES ('paid',7,'verify','duplicate','provider-duplicate',110,120),
            ('in-progress',3,'verify','started',NULL,130,NULL)",
        "INSERT INTO iran_payment_events (id,order_key,kind,state,created_at)
            VALUES (17,'paid','fulfilled','verified',200), (18,'in-progress','verification_started','pending',130)",
    ] {
        harness.connection.query(sql).statement().await.unwrap();
    }
    assert_eq!(harness.migrate().await, 3);
    assert_eq!(harness.migrate().await, 0);
    let manager = &harness.manager;
    assert_eq!(
        manager.lookup("unsent").await.unwrap().unwrap().state,
        PaymentState::Created
    );
    assert_eq!(
        harness
            .connection
            .query("SELECT payment_key FROM app_orders")
            .use_write_connection()
            .select()
            .await
            .unwrap()
            .len(),
        1
    );
    let intent = manager.intent("paid").await.unwrap().unwrap();
    assert_eq!(
        (intent.original_amount, intent.created_at, intent.fulfilled),
        (rial(ORDER_AMOUNT), 100, true)
    );
    let checkout = &manager.checkout_attempts("paid").await.unwrap()[0];
    assert_eq!(
        (checkout.number, checkout.created_at, checkout.updated_at),
        (1, 100, 200)
    );
    let transaction = checkout.transaction.as_ref().unwrap();
    assert_eq!(
        transaction.verification_reference,
        Some(reference("legacy-reference"))
    );
    assert_eq!(transaction.authority.as_str(), "old-paid");
    let attempt = &manager.attempts("paid").await.unwrap()[0];
    assert_eq!(
        (attempt.revision, attempt.started_at, attempt.finished_at),
        (7, 110, Some(120))
    );
    assert_eq!(attempt.provider_code, Some(reference("provider-duplicate")));
    assert_eq!(manager.events("paid").await.unwrap()[0].id, 17);
    assert!(
        !manager
            .fulfill_once("paid", |_| Box::pin(async { panic!("already fulfilled") }))
            .await
            .unwrap()
    );
    assert_eq!(
        manager.reconcile("in-progress").await.unwrap().state,
        PaymentState::Verified
    );
    let attempts = manager.attempts("in-progress").await.unwrap();
    assert_eq!(attempts[0].outcome, AttemptOutcome::Unknown);
    assert_eq!(attempts[1].outcome, AttemptOutcome::Duplicate);
    if harness.connection.driver() == laravel::db::Driver::Sqlite {
        assert!(
            harness
                .connection
                .query("PRAGMA foreign_key_check")
                .use_write_connection()
                .select()
                .await
                .unwrap()
                .is_empty()
        );
    }
    let missing_parent = harness
        .connection
        .query("INSERT INTO app_orders VALUES ('missing')")
        .statement()
        .await
        .unwrap_err();
    assert!(laravel::db::is_foreign_key_violation(&missing_parent));
}

#[tokio::test]
async fn pool_loss_after_provider_settlement_leaves_a_durable_claim() {
    let driver = FinancialDriver::new(Mode::Pause, Mode::Ready, true);
    let harness = Harness::new(driver.clone()).await;
    verified(&harness.manager, "pool-closed").await;
    let (_peer_app, _peer_connection, peer) = harness.independent().await;

    let (result, ()) = tokio::join!(
        harness.manager.settle("pool-closed", "original-settlement"),
        async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                driver.probe.started.notified(),
            )
            .await
            .expect("reach the provider fixture");
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                harness.connection.close(),
            )
            .await
            .expect("no database transaction may remain open during the provider call");
            driver.probe.release.notify_one();
        }
    );
    assert!(matches!(result, Err(PaymentError::DatabaseUnavailable)));
    assert_eq!(
        peer.lookup("pool-closed").await.unwrap().unwrap().state,
        PaymentState::Unknown
    );
    let original = peer
        .settle("pool-closed", "original-settlement")
        .await
        .unwrap();
    assert_eq!(original.outcome, AttemptOutcome::Started);
    assert!(matches!(
        peer.settle("pool-closed", "new-settlement").await,
        Err(PaymentError::OperationPending)
    ));
    assert_eq!(driver.probe.settle_calls.load(Ordering::SeqCst), 1);
    peer.resolve_operation(
        "pool-closed",
        original.revision,
        OperationResolution::Applied {
            evidence: reference("authoritative-settlement-record"),
            receipt: OperationReceipt::default(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        peer.lookup("pool-closed").await.unwrap().unwrap().state,
        PaymentState::Settled
    );
}

#[tokio::test]
async fn inquiry_refuses_to_call_the_provider_inside_an_ambient_transaction() {
    let harness = Harness::new(FinancialDriver::new(Mode::Ready, Mode::Ready, true)).await;
    verified(&harness.manager, "nested-inquiry").await;
    let manager = &harness.manager;
    harness
        .connection
        .transaction(async |_| {
            assert!(matches!(
                manager.inquiry("nested-inquiry").await,
                Err(PaymentError::NestedTransaction)
            ));
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn reconciliation_inquiry_rate_and_financial_review() {
    use laravel_rust_iran_payment::laravel::reconciliation::{
        JobKind, Reconciler, ReconciliationConfig, ReviewDecision,
    };
    let driver = FinancialDriver::new(Mode::Unknown, Mode::Ready, true);
    let harness = Harness::new(driver.clone()).await;
    harness
        .manager
        .create("finance42", None, &order(ORDER_AMOUNT))
        .await
        .unwrap();
    let config = ReconciliationConfig {
        enabled: true,
        pending_age_seconds: 0,
        default_rate_seconds: 60,
        ..ReconciliationConfig::default()
    };
    let a = Reconciler::new(harness.manager.clone(), config.clone()).unwrap();
    // Inquiry is observational. Verification needs its own database-clock rate slot.
    let first = a.run_batch().await.unwrap();
    assert_eq!(first.deferred, 1);
    assert_eq!(driver.base.0.verify_calls.load(Ordering::SeqCst), 0);
    if first.deferred == 1 {
        harness
            .connection
            .query("UPDATE iran_payment_reconciliation_rates SET next_at=0")
            .statement()
            .await
            .unwrap();
        harness
            .connection
            .query("UPDATE iran_payment_reconciliation_jobs SET due_at=0")
            .statement()
            .await
            .unwrap();
        assert_eq!(a.run_batch().await.unwrap().completed, 1);
    }
    assert_eq!(
        harness
            .manager
            .lookup("finance42")
            .await
            .unwrap()
            .unwrap()
            .state,
        PaymentState::Verified
    );
    assert!(
        harness
            .manager
            .settle("finance42", "uncertain")
            .await
            .is_err()
    );
    assert_eq!(a.run_batch().await.unwrap().manual_review, 1);
    let review = a.reviews(None, 10).await.unwrap().pop().unwrap();
    assert_eq!(review.key.kind, JobKind::Financial);
    assert_eq!(driver.probe.settle_calls.load(Ordering::SeqCst), 1);
    let (_app, _conn, peer) = harness.independent().await;
    let b = Reconciler::new(peer.clone(), config).unwrap();
    b.resolve_review(
        &review,
        &reference("operator"),
        &reference("provider-ledger"),
        ReviewDecision::FinancialApplied(OperationReceipt::default()),
    )
    .await
    .unwrap();
    assert!(a.resolution(&review.key).await.unwrap().is_some());
    assert_eq!(
        peer.lookup("finance42").await.unwrap().unwrap().state,
        PaymentState::Settled
    );
    assert_eq!(driver.probe.settle_calls.load(Ordering::SeqCst), 1);
}
