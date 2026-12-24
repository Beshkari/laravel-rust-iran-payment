use laravel_rust_iran_payment::{
    CreatePayment, GatewayError, Operation, PaymentGateway, PaymentStatus, Rejection, Rial, Toman,
    VerifyPayment, mock::MockGateway,
};

#[tokio::test]
async fn mock_verifies_original_amount_and_only_marks_once() {
    let gateway = MockGateway::default();
    let amount = Rial::try_from(Toman::new(1_000).unwrap()).unwrap();
    let order = CreatePayment::new(amount, "Test order", "https://shop.example/callback").unwrap();
    let session = gateway.create(&order).await.unwrap();
    assert_eq!(session.payment_id().as_str(), "mock-1");
    assert_eq!(session.status(), PaymentStatus::AwaitingPayment);
    let retry = gateway.create(&order).await.unwrap();
    assert_ne!(session.payment_id(), retry.payment_id());

    let stored = VerifyPayment::from_trusted_record(session.payment_id().clone(), amount);
    let wrong =
        VerifyPayment::from_trusted_record(session.payment_id().clone(), Rial::new(1).unwrap());
    assert_eq!(
        gateway.verify(&stored).await,
        Err(rejected(Rejection::NotPaid))
    );
    gateway.mark_paid(session.payment_id()).unwrap();
    assert_eq!(
        gateway.verify(&wrong).await,
        Err(rejected(Rejection::AmountMismatch))
    );
    assert_eq!(
        gateway.verify(&stored).await.unwrap().status(),
        PaymentStatus::Verified
    );
    gateway.mark_paid(session.payment_id()).unwrap();
    assert_eq!(
        gateway.verify(&stored).await.unwrap().status(),
        PaymentStatus::AlreadyVerified
    );
}

#[test]
fn invalid_callbacks_and_descriptions_are_rejected_without_leaking_input() {
    let amount = Rial::new(1).unwrap();
    for url in [
        "http://merchant.example/cb",
        "https://user:secret@merchant.example/cb",
        "https://merchant.example/cb#fragment",
        "/cb",
        "file:///tmp/cb",
    ] {
        assert_eq!(
            CreatePayment::new(amount, "Private order", url).unwrap_err(),
            GatewayError::InvalidCallbackUrl
        );
    }
    assert_eq!(
        CreatePayment::new(amount, "  ", "https://shop.example").unwrap_err(),
        GatewayError::InvalidDescription
    );
    let payment = CreatePayment::new(
        amount,
        "Private description",
        "https://shop.example/?secret=42",
    )
    .unwrap();
    assert_eq!(format!("{payment:?}"), "CreatePayment([redacted])");
}

fn rejected(reason: Rejection) -> GatewayError {
    GatewayError::Rejected {
        operation: Operation::Verify,
        reason,
    }
}
