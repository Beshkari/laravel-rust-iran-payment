//! Deterministic in-memory gateway for offline application tests.
use crate::{
    CreatePayment, GatewayError, Operation, PaymentGateway, PaymentId, PaymentSession, ReferenceId,
    Rejection, Rial, Verification, VerifyPayment,
};
use std::{collections::BTreeMap, num::NonZeroU64, sync::Mutex};
use url::Url;

#[derive(Default)]
pub struct MockGateway {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    sequence: u64,
    payments: BTreeMap<PaymentId, Payment>,
}

struct Payment {
    sequence: NonZeroU64,
    amount: Rial,
    status: Status,
}

enum Status {
    Pending,
    Paid,
    Verified,
}

impl MockGateway {
    /// Simulates checkout completion without networking.
    pub fn mark_paid(&self, id: &PaymentId) -> Result<(), GatewayError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| GatewayError::MockUnavailable)?;
        let payment = state
            .payments
            .get_mut(id)
            .ok_or(rejected(Rejection::UnknownPayment))?;
        if matches!(payment.status, Status::Pending) {
            payment.status = Status::Paid;
        }
        Ok(())
    }
}

impl PaymentGateway for MockGateway {
    async fn create(&self, request: &CreatePayment) -> Result<PaymentSession, GatewayError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| GatewayError::MockUnavailable)?;
        let sequence = state
            .sequence
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(GatewayError::MockUnavailable)?;
        let id = PaymentId::parse(&format!("mock-{sequence}"))?;
        let url = Url::parse(&format!("https://checkout.invalid/{}", id.as_str()))
            .map_err(|_| GatewayError::MockUnavailable)?;
        state.payments.insert(
            id.clone(),
            Payment {
                sequence,
                amount: request.amount(),
                status: Status::Pending,
            },
        );
        state.sequence = sequence.get();
        Ok(PaymentSession::new(id, url))
    }

    async fn verify(&self, request: &VerifyPayment) -> Result<Verification, GatewayError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| GatewayError::MockUnavailable)?;
        let payment = state
            .payments
            .get_mut(request.payment_id())
            .ok_or(rejected(Rejection::UnknownPayment))?;
        if payment.amount != request.original_amount() {
            return Err(rejected(Rejection::AmountMismatch));
        }
        let reference = ReferenceId::new(payment.sequence);
        match payment.status {
            Status::Pending => Err(rejected(Rejection::NotPaid)),
            Status::Paid => {
                payment.status = Status::Verified;
                Ok(Verification::Verified { reference })
            }
            Status::Verified => Ok(Verification::AlreadyVerified {
                reference: Some(reference),
            }),
        }
    }
}

fn rejected(reason: Rejection) -> GatewayError {
    GatewayError::Rejected {
        operation: Operation::Verify,
        reason,
    }
}
