use crate::{GatewayError, Rial};
use std::{fmt, future::Future, num::NonZeroU64};
use url::Url;

/// An opaque identifier assigned by the gateway.
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PaymentId(String);

impl PaymentId {
    pub fn parse(value: &str) -> Result<Self, GatewayError> {
        if value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(GatewayError::InvalidPaymentId);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PaymentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PaymentId([redacted])")
    }
}

/// A reference number returned by completed verification.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ReferenceId(NonZeroU64);

impl ReferenceId {
    pub const fn new(value: NonZeroU64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Debug for ReferenceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReferenceId([redacted])")
    }
}

#[derive(Clone)]
pub struct CreatePayment {
    amount: Rial,
    description: String,
    callback_url: Url,
    order_id: Option<String>,
}

impl CreatePayment {
    pub fn new(
        amount: Rial,
        description: impl Into<String>,
        callback_url: &str,
    ) -> Result<Self, GatewayError> {
        let description = description.into();
        if description.trim().is_empty() || description.chars().take(501).count() > 500 {
            return Err(GatewayError::InvalidDescription);
        }
        let callback_url =
            Url::parse(callback_url).map_err(|_| GatewayError::InvalidCallbackUrl)?;
        if callback_url.scheme() != "https"
            || !callback_url.has_host()
            || callback_url.fragment().is_some()
            || !callback_url.username().is_empty()
            || callback_url.password().is_some()
        {
            return Err(GatewayError::InvalidCallbackUrl);
        }
        Ok(Self {
            amount,
            description,
            callback_url,
            order_id: None,
        })
    }

    /// Optional provider order identifier, unique to this checkout.
    pub fn with_order_id(mut self, value: &str) -> Result<Self, GatewayError> {
        validate_order_id(value)?;
        self.order_id = Some(value.to_owned());
        Ok(self)
    }

    pub fn order_id(&self) -> Option<&str> {
        self.order_id.as_deref()
    }

    pub const fn amount(&self) -> Rial {
        self.amount
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub const fn callback_url(&self) -> &Url {
        &self.callback_url
    }
}

fn validate_order_id(value: &str) -> Result<(), GatewayError> {
    if value.is_empty()
        || value.len() > 50
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(GatewayError::InvalidOrderId);
    }
    Ok(())
}

/// Construct from an application-owned order created before redirecting the buyer.
#[derive(Clone)]
pub struct VerifyPayment {
    payment_id: PaymentId,
    original_amount: Rial,
    order_id: Option<String>,
}

impl VerifyPayment {
    pub const fn from_trusted_record(payment_id: PaymentId, original_amount: Rial) -> Self {
        Self {
            payment_id,
            original_amount,
            order_id: None,
        }
    }

    /// The original merchant order ID from trusted server storage, never callback data.
    pub fn with_order_id(mut self, value: &str) -> Result<Self, GatewayError> {
        validate_order_id(value)?;
        self.order_id = Some(value.to_owned());
        Ok(self)
    }

    pub fn order_id(&self) -> Option<&str> {
        self.order_id.as_deref()
    }

    pub const fn payment_id(&self) -> &PaymentId {
        &self.payment_id
    }

    pub const fn original_amount(&self) -> Rial {
        self.original_amount
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaymentStatus {
    AwaitingPayment,
    Verified,
    AlreadyVerified,
}

#[derive(Clone)]
pub struct PaymentSession {
    payment_id: PaymentId,
    redirect_url: Url,
}

impl PaymentSession {
    pub const fn new(payment_id: PaymentId, redirect_url: Url) -> Self {
        Self {
            payment_id,
            redirect_url,
        }
    }

    pub const fn payment_id(&self) -> &PaymentId {
        &self.payment_id
    }

    pub const fn redirect_url(&self) -> &Url {
        &self.redirect_url
    }

    pub const fn status(&self) -> PaymentStatus {
        PaymentStatus::AwaitingPayment
    }
}

/// A server-side verification outcome. Applications must still deduplicate fulfillment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verification {
    Verified { reference: ReferenceId },
    AlreadyVerified { reference: Option<ReferenceId> },
}

impl Verification {
    pub const fn status(self) -> PaymentStatus {
        match self {
            Self::Verified { .. } => PaymentStatus::Verified,
            Self::AlreadyVerified { .. } => PaymentStatus::AlreadyVerified,
        }
    }
}

/// Futures can run on multithreaded executors. The core does not select an executor.
///
/// Dropping a future after sending a request does not undo a remote operation.
pub trait PaymentGateway: Send + Sync {
    fn create(
        &self,
        request: &CreatePayment,
    ) -> impl Future<Output = Result<PaymentSession, GatewayError>> + Send;
    fn verify(
        &self,
        request: &VerifyPayment,
    ) -> impl Future<Output = Result<Verification, GatewayError>> + Send;
}

impl fmt::Debug for CreatePayment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CreatePayment([redacted])")
    }
}

impl fmt::Debug for VerifyPayment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VerifyPayment([redacted])")
    }
}

impl fmt::Debug for PaymentSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PaymentSession([redacted])")
    }
}
