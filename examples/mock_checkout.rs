use laravel_rust_iran_payment::{
    CreatePayment, PaymentGateway, Rial, Toman, Verification, VerifyPayment, mock::MockGateway,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let gateway = MockGateway::default();
    let amount = Rial::try_from(Toman::new(25_000)?)?;
    let request = CreatePayment::new(
        amount,
        "Example order",
        "https://shop.example/payment/return",
    )?;
    let session = gateway.create(&request).await?;

    let stored = VerifyPayment::from_trusted_record(session.payment_id().clone(), amount);
    gateway.mark_paid(session.payment_id())?;
    assert!(matches!(
        gateway.verify(&stored).await?,
        Verification::Verified { .. }
    ));
    assert!(matches!(
        gateway.verify(&stored).await?,
        Verification::AlreadyVerified { .. }
    ));
    println!("Offline checkout verified");
    Ok(())
}
