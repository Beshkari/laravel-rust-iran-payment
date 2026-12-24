use crate::{
    CallbackPayload, CallbackRequest, CreatePayment, GatewayError, Operation, PaymentId,
    PaymentSession, Rial, VerifyPayment,
};
use std::{fmt, future::Future, pin::Pin};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatewayProtocol {
    Rest,
    Soap,
    Offline,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GatewayCapabilities {
    pub protocol: GatewayProtocol,
    /// Whether a stored authority can be safely verified again for reconciliation.
    pub repeatable_verification: bool,
}

#[derive(Clone, Eq, PartialEq)]
pub struct ProviderReference(String);

impl ProviderReference {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidProviderReference> {
        let value = value.into();
        if value.is_empty() || value.len() > 160 || value.chars().any(char::is_control) {
            return Err(InvalidProviderReference);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProviderReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProviderReference([redacted])")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerificationReceipt {
    Verified(ProviderReference),
    AlreadyVerified(Option<ProviderReference>),
}

/// External drivers can expose a provider code without putting it in the error message.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum DriverError {
    #[error(transparent)]
    Core(#[from] GatewayError),
    #[error("custom provider rejected the operation")]
    Rejected(ProviderReference),
    #[error("custom provider operation has an uncertain outcome")]
    Unknown(Option<ProviderReference>),
    #[error("invalid or mismatched callback")]
    Callback,
    #[error("gateway does not support {0}")]
    Unsupported(Operation),
}

#[derive(Clone, Copy, Eq, PartialEq)]
#[cfg(feature = "laravel")]
pub(crate) enum DriverOutcome {
    Rejected,
    Unpaid,
    Unknown,
}

#[cfg(feature = "laravel")]
impl DriverError {
    pub(crate) fn outcome(&self) -> DriverOutcome {
        use crate::{Operation, Rejection};
        match self {
            Self::Core(GatewayError::VerificationNotDispatched { .. }) => DriverOutcome::Unpaid,
            Self::Core(GatewayError::Rejected {
                operation: Operation::Verify,
                reason: Rejection::NotPaid,
            }) => DriverOutcome::Unpaid,
            Self::Core(GatewayError::Rejected { .. }) | Self::Rejected(_) => {
                DriverOutcome::Rejected
            }
            _ => DriverOutcome::Unknown,
        }
    }

    pub(crate) fn journal_code(&self) -> Option<String> {
        use crate::Rejection;
        match self {
            Self::Core(GatewayError::VerificationNotDispatched { .. }) => {
                Some("verification_not_dispatched".to_owned())
            }
            Self::Core(GatewayError::Rejected { reason, .. }) => Some(
                match reason {
                    Rejection::AmountMismatch => "amount_mismatch",
                    Rejection::NotPaid => "not_paid",
                    Rejection::UnknownPayment => "unknown_payment",
                    Rejection::ProviderCode(code) => return Some(code.to_string()),
                }
                .to_owned(),
            ),
            Self::Core(GatewayError::Indeterminate {
                cause: crate::Failure::ProviderCode(code),
                ..
            }) => Some(code.to_string()),
            Self::Core(GatewayError::Indeterminate { cause, .. }) => Some(cause.to_string()),
            Self::Rejected(code) | Self::Unknown(Some(code)) => Some(code.as_str().to_owned()),
            _ => None,
        }
    }
}

pub type GatewayFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DriverError>> + Send + 'a>>;

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("invalid provider identifier or reference")]
pub struct InvalidProviderReference;

/// Operation availability for the provider account and environment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GatewayOperations {
    pub create: bool,
    pub verify: bool,
    pub inquiry: bool,
    pub settle: bool,
    pub reverse: bool,
    pub refund: bool,
    pub cancel: bool,
    pub partial_refunds: bool,
    /// Requires confirmed settlement before fulfillment.
    pub settlement_required: bool,
}

impl Default for GatewayOperations {
    fn default() -> Self {
        Self {
            create: true,
            verify: true,
            inquiry: false,
            settle: false,
            reverse: false,
            refund: false,
            cancel: false,
            partial_refunds: false,
            settlement_required: false,
        }
    }
}

impl GatewayOperations {
    pub const fn supports(self, operation: Operation) -> bool {
        match operation {
            Operation::Create => self.create,
            Operation::Verify => self.verify,
            Operation::Inquiry => self.inquiry,
            Operation::Settle => self.settle,
            Operation::Reverse => self.reverse,
            Operation::Refund => self.refund,
            Operation::Cancel => self.cancel,
        }
    }
}

/// Stored authority, original amount and optional verification reference.
#[derive(Clone, Debug)]
pub struct TransactionRequest {
    pub payment: VerifyPayment,
    pub reference: Option<ProviderReference>,
}

/// A durable operation key accompanies the original trusted transaction.
/// The persistent manager supplies a stable account/attempt/operation-scoped
/// key. A driver can map it to the provider's idempotency field when documented.
#[derive(Clone)]
pub struct FinancialRequest {
    pub transaction: TransactionRequest,
    pub operation_key: String,
}

#[derive(Clone)]
pub struct RefundPayment {
    pub payment: FinancialRequest,
    pub amount: Rial,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OperationReceipt {
    pub reference: Option<ProviderReference>,
}

/// Provider observations do not replace trusted-amount verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum InquiryStatus {
    Pending,
    Paid,
    Verified,
    Settled,
    Failed,
    Cancelled,
    Expired,
    Reversed,
    PartiallyRefunded,
    Refunded,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InquiryReceipt {
    pub status: InquiryStatus,
    pub reference: Option<ProviderReference>,
}

fn unsupported<T>(operation: Operation) -> GatewayFuture<'static, T> {
    Box::pin(async move { Err(DriverError::Unsupported(operation)) })
}

/// Framework-independent extension contract. A rejection must describe a definitive
/// no-effect outcome for the specific call. Return Unknown when the provider may have
/// applied it. Drivers must send trusted data and avoid unsafe internal retries.
pub trait GatewayDriver: Send + Sync + 'static {
    fn capabilities(&self) -> GatewayCapabilities;

    fn operations(&self) -> GatewayOperations {
        GatewayOperations::default()
    }

    /// Whether the manager should supply a unique provider order ID for each checkout.
    fn uses_managed_order_id(&self) -> bool {
        false
    }

    /// Opt in to reclaiming a verification only after a recorded, proven non-dispatch.
    /// Drivers must return VerificationNotDispatched exclusively before sending a mutation.
    fn allows_reclaim_after_unsubmitted_verification(&self) -> bool {
        false
    }

    /// Whether a read-only observation warrants server-side verification during recovery.
    fn should_verify_after_inquiry(&self, status: InquiryStatus) -> bool {
        matches!(
            status,
            InquiryStatus::Paid | InquiryStatus::Verified | InquiryStatus::Settled
        )
    }

    fn create<'a>(&'a self, _request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        unsupported(Operation::Create)
    }

    fn verify<'a>(&'a self, _request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        unsupported(Operation::Verify)
    }

    fn inquiry<'a>(
        &'a self,
        _request: &'a TransactionRequest,
    ) -> GatewayFuture<'a, InquiryReceipt> {
        unsupported(Operation::Inquiry)
    }

    fn settle<'a>(&'a self, _request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        unsupported(Operation::Settle)
    }

    fn reverse<'a>(
        &'a self,
        _request: &'a FinancialRequest,
    ) -> GatewayFuture<'a, OperationReceipt> {
        unsupported(Operation::Reverse)
    }

    fn refund<'a>(&'a self, _request: &'a RefundPayment) -> GatewayFuture<'a, OperationReceipt> {
        unsupported(Operation::Refund)
    }

    fn cancel<'a>(&'a self, _request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        unsupported(Operation::Cancel)
    }

    /// Optional authority extraction for routing. The result is only a lookup hint.
    fn callback_authority(&self, _callback: CallbackRequest<'_>) -> Result<PaymentId, DriverError> {
        Err(DriverError::Callback)
    }

    /// Validates and correlates the callback with the stored authority, then returns
    /// whether the manager should ask the provider to verify the original amount.
    fn validate_callback(
        &self,
        callback: CallbackRequest<'_>,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        match callback.payload {
            CallbackPayload::GetQuery(query) => self.callback_allows_verification(query, request),
            _ => Err(DriverError::Callback),
        }
    }

    /// Compatibility hook for Phase 2 GET drivers.
    fn callback_allows_verification(
        &self,
        _raw_query: &str,
        _request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        Err(DriverError::Callback)
    }
}
