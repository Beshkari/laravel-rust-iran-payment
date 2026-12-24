use laravel_rust_iran_payment::{
    CallbackPayload, CallbackRequest, DriverError, FinancialRequest, GatewayCapabilities,
    GatewayDriver, GatewayOperations, GatewayProtocol, Operation, PaymentId, PaymentState,
    RefundPayment, Rial, TransactionRequest, VerifyPayment,
};

struct ReadOnly;
impl GatewayDriver for ReadOnly {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Soap,
            repeatable_verification: false,
        }
    }

    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            create: false,
            verify: false,
            ..GatewayOperations::default()
        }
    }
}

#[tokio::test]
async fn driver_is_object_safe_and_optional_methods_return_typed_errors() {
    let driver: &dyn GatewayDriver = &ReadOnly;
    let amount = Rial::new(1_000).unwrap();
    let transaction = TransactionRequest {
        payment: VerifyPayment::from_trusted_record(PaymentId::parse("test-auth").unwrap(), amount),
        reference: None,
    };
    let request = FinancialRequest {
        transaction,
        operation_key: "opaque".into(),
    };
    let result = driver.inquiry(&request.transaction).await;
    assert_eq!(result, Err(DriverError::Unsupported(Operation::Inquiry)));
    for (result, operation) in [
        (driver.settle(&request).await, Operation::Settle),
        (driver.reverse(&request).await, Operation::Reverse),
        (driver.cancel(&request).await, Operation::Cancel),
        (
            driver
                .refund(&RefundPayment {
                    payment: request,
                    amount,
                })
                .await,
            Operation::Refund,
        ),
    ] {
        assert!(!driver.operations().supports(operation));
        assert_eq!(result, Err(DriverError::Unsupported(operation)));
    }
}

#[test]
fn callback_keeps_raw_bodies_headers_and_duplicate_fields_without_debug_output() {
    let headers: &[(&str, &[u8])] = &[("X-Example", b"private"), ("x-example", b"second")];
    let payload = CallbackRequest::new(CallbackPayload::PostForm("id=a%2Bb&id=c"), headers);
    assert_eq!(
        payload.fields().unwrap().collect::<Vec<_>>(),
        [("id".into(), "a+b".into()), ("id".into(), "c".into())]
    );
    assert_eq!(
        payload.header_values("x-EXAMPLE").collect::<Vec<_>>(),
        [b"private".as_slice(), b"second".as_slice()]
    );
    assert!(!format!("{payload:?}").contains("private"));
    let payload = CallbackRequest::new(CallbackPayload::PostJson(b"{ \"foo\": 1 }"), &[]);
    assert!(matches!(
        payload.payload,
        CallbackPayload::PostJson(b"{ \"foo\": 1 }")
    ));
    assert!(payload.fields().is_none());
}

#[test]
fn lifecycle_requires_verification_and_keeps_closed_attempts_terminal() {
    use PaymentState::*;
    let states = [
        Created,
        Pending,
        Verified,
        Settled,
        Failed,
        Cancelled,
        Expired,
        Reversed,
        PartiallyRefunded,
        Refunded,
        Unknown,
    ];
    for closed in [Failed, Cancelled, Expired, Reversed, Refunded] {
        assert!(states.iter().all(|&next| !closed.permits(next)));
    }
    for (from, to) in [
        (Created, Unknown),
        (Unknown, Pending),
        (Pending, Verified),
        (Verified, Settled),
        (Pending, Cancelled),
        (Pending, Expired),
        (Unknown, Failed),
        (Settled, Reversed),
        (Settled, PartiallyRefunded),
        (PartiallyRefunded, Refunded),
        (Unknown, Refunded),
    ] {
        assert!(from.permits(to), "{from:?} to {to:?}");
    }
    for (from, to) in [
        (Created, Verified),
        (Pending, Settled),
        (Verified, Pending),
        (Pending, Refunded),
        (PartiallyRefunded, Reversed),
        (Settled, Verified),
        (Failed, Created),
        (Refunded, Settled),
    ] {
        assert!(!from.permits(to), "{from:?} to {to:?}");
    }
    assert_eq!(
        states
            .into_iter()
            .filter(|state| state.allows_new_attempt())
            .collect::<Vec<_>>(),
        [Failed, Cancelled, Expired]
    );
}
