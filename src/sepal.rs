//! Sepal's current REST v1 merchant payment contract with a distinct sandbox path.
use crate::{
    CallbackRequest, CreatePayment, DriverError, Failure, GatewayCapabilities, GatewayDriver,
    GatewayError, GatewayFuture, GatewayOperations, GatewayProtocol, InquiryReceipt, InquiryStatus,
    Operation, PaymentId, PaymentSession, ProviderReference, Rejection, TransactionRequest,
    VerificationReceipt, VerifyPayment,
    http::provider::{Transport, credential_valid, decode, invalid, reject, unknown},
};
use reqwest::{Method, header::HeaderMap};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

const PRODUCTION: &str = "https://payment.sepal.ir/api/v1";
const SANDBOX: &str = "https://payment.sepal.ir/api/v1/sandbox";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Environment {
    Sandbox,
    Production,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CallbackMethod {
    Get,
    #[default]
    Post,
}

#[derive(Clone)]
pub struct SepalConfig {
    environment: Environment,
    api_key: String,
    callback: CallbackMethod,
    timeout: Duration,
}

impl SepalConfig {
    pub fn sandbox(api_key: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Sandbox, api_key)
    }
    pub fn production(api_key: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Production, api_key)
    }
    fn new(environment: Environment, api_key: &str) -> Result<Self, GatewayError> {
        if !credential_valid(api_key) {
            return Err(GatewayError::InvalidConfiguration);
        }
        Ok(Self {
            environment,
            api_key: api_key.to_owned(),
            callback: CallbackMethod::Post,
            timeout: Duration::from_secs(15),
        })
    }
    pub const fn environment(&self) -> Environment {
        self.environment
    }
    pub fn with_callback_method(mut self, method: CallbackMethod) -> Self {
        self.callback = method;
        self
    }
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, GatewayError> {
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(GatewayError::InvalidConfiguration);
        }
        self.timeout = timeout;
        Ok(self)
    }
    fn base(&self) -> &'static str {
        match self.environment {
            Environment::Sandbox => SANDBOX,
            Environment::Production => PRODUCTION,
        }
    }
}

#[derive(Clone)]
pub struct SepalDriver {
    config: SepalConfig,
    transport: Transport,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Create<'a> {
    api_key: &'a str,
    amount: u64,
    callback_url: &'a str,
    invoice_number: &'a str,
    callback_method: &'static str,
    description: &'a str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Verify<'a> {
    api_key: &'a str,
    payment_number: &'a str,
    invoice_number: &'a str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Inquiry<'a> {
    api_key: &'a str,
    invoice_number: &'a str,
    page: u32,
    limit: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    status: bool,
    payment_number: Option<String>,
    reference_number: Option<String>,
    amount: Option<u64>,
    already_verified: Option<bool>,
    items: Option<Vec<Observed>>,
    page: Option<u32>,
    total_pages: Option<u32>,
}

#[derive(Deserialize)]
struct Observed {
    payment_number: String,
    invoice_number: String,
    amount: u64,
    state: WireState,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum WireState {
    Number(i32),
    Text(String),
}
impl WireState {
    fn number(&self) -> Option<i32> {
        match self {
            Self::Number(n) => Some(*n),
            Self::Text(n) => n.parse().ok(),
        }
    }
}

impl SepalDriver {
    pub fn new(config: SepalConfig) -> Result<Self, GatewayError> {
        Ok(Self {
            transport: Transport::new(config.timeout)?,
            config,
        })
    }
    async fn post(
        &self,
        path: &str,
        op: Operation,
        body: &impl Serialize,
    ) -> Result<Reply, DriverError> {
        let response = self
            .transport
            .send(
                Method::POST,
                &format!("{}/payment/{path}/", self.config.base()),
                HeaderMap::new(),
                serde_json::to_vec(body).map_err(|_| invalid(op))?,
            )
            .await
            .map_err(|e| unknown(op, e))?;
        let reply: Reply = decode(&response, op)?;
        if response.status.as_u16() == 200 && reply.status {
            return Ok(reply);
        }
        // The current documentation describes a status/message envelope. No stable
        // machine-code field is guaranteed, so do not journal or parse message text.
        if response.status.as_u16() == 400
            && !reply.status
            && reply.payment_number.is_none()
            && matches!(op, Operation::Create | Operation::Inquiry)
        {
            return Err(reject(op, Rejection::ProviderCode(400)));
        }
        Err(unknown(op, Failure::HttpStatus(response.status.as_u16())))
    }

    async fn observe(&self, payment: &VerifyPayment, op: Operation) -> Result<i32, DriverError> {
        let invoice = payment.order_id().ok_or(GatewayError::InvalidOrderId)?;
        let reply = self
            .post(
                "inquiry",
                op,
                &Inquiry {
                    api_key: &self.config.api_key,
                    invoice_number: invoice,
                    page: 1,
                    limit: 20,
                },
            )
            .await?;
        // A managed invoice is unique per checkout. A truncated, ambiguous or mismatched
        // result cannot prove either the amount or transaction identity.
        if reply.page != Some(1) || reply.total_pages != Some(1) {
            return Err(invalid(op));
        }
        let mut items = reply.items.ok_or_else(|| invalid(op))?.into_iter();
        let item = items.next().ok_or_else(|| invalid(op))?;
        if items.next().is_some()
            || item.payment_number != payment.payment_id().as_str()
            || item.invoice_number != invoice
        {
            return Err(invalid(op));
        }
        if item.amount != payment.original_amount().get() {
            return Err(reject(op, Rejection::AmountMismatch));
        }
        item.state.number().ok_or_else(|| invalid(op))
    }
}

fn payment_id(value: &str) -> Result<PaymentId, GatewayError> {
    if value.is_empty()
        || !value.bytes().all(|b| b.is_ascii_digit())
        || value.bytes().all(|b| b == b'0')
    {
        return Err(GatewayError::InvalidPaymentId);
    }
    PaymentId::parse(value)
}

fn callback(
    input: CallbackRequest<'_>,
) -> Result<(PaymentId, String, bool, Option<u64>), DriverError> {
    let mut id = None;
    let mut invoice = None;
    let mut status = None;
    let mut amount = None;
    for (key, value) in input.fields().ok_or(DriverError::Callback)? {
        match key.as_ref() {
            "paymentNumber" if id.is_none() => {
                id = Some(payment_id(&value).map_err(|_| DriverError::Callback)?)
            }
            "invoiceNumber" if invoice.is_none() && !value.is_empty() && value.len() <= 50 => {
                invoice = Some(value.into_owned())
            }
            "status" if status.is_none() => {
                status = Some(match value.as_ref() {
                    "1" => true,
                    "0" => false,
                    _ => return Err(DriverError::Callback),
                })
            }
            "amount" if amount.is_none() => {
                amount = Some(value.parse().map_err(|_| DriverError::Callback)?)
            }
            "paymentNumber" | "invoiceNumber" | "status" | "amount" => {
                return Err(DriverError::Callback);
            }
            _ => {}
        }
    }
    Ok((
        id.ok_or(DriverError::Callback)?,
        invoice.ok_or(DriverError::Callback)?,
        status.ok_or(DriverError::Callback)?,
        amount,
    ))
}

fn status(code: i32) -> InquiryStatus {
    match code {
        1 => InquiryStatus::Verified,
        2 | 12 | 13 => InquiryStatus::Pending,
        3 => InquiryStatus::Failed,
        4 => InquiryStatus::Cancelled,
        7 => InquiryStatus::Reversed,
        9 => InquiryStatus::Expired,
        _ => InquiryStatus::Unknown,
    }
}

impl GatewayDriver for SepalDriver {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Rest,
            repeatable_verification: true,
        }
    }
    fn uses_managed_order_id(&self) -> bool {
        true
    }
    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            inquiry: true,
            ..GatewayOperations::default()
        }
    }
    fn should_verify_after_inquiry(&self, status: InquiryStatus) -> bool {
        // A bank-return or uncertain verification can be resolved by the documented
        // idempotent verify operation. The fresh preflight gates actual dispatch.
        matches!(
            status,
            InquiryStatus::Verified | InquiryStatus::Pending | InquiryStatus::Unknown
        )
    }
    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            let op = Operation::Create;
            if request.amount().get() < 100_000 {
                return Err(reject(op, Rejection::AmountMismatch));
            }
            let invoice = request.order_id().ok_or(GatewayError::InvalidOrderId)?;
            let reply = self
                .post(
                    "request",
                    op,
                    &Create {
                        api_key: &self.config.api_key,
                        amount: request.amount().get(),
                        callback_url: request.callback_url().as_str(),
                        invoice_number: invoice,
                        callback_method: match self.config.callback {
                            CallbackMethod::Get => "get",
                            CallbackMethod::Post => "post",
                        },
                        description: request.description(),
                    },
                )
                .await?;
            let id = payment_id(reply.payment_number.as_deref().ok_or_else(|| invalid(op))?)
                .map_err(|_| invalid(op))?;
            let url = Url::parse(&format!("{}/payment/{}/", self.config.base(), id.as_str()))
                .map_err(|_| invalid(op))?;
            Ok(PaymentSession::new(id, url))
        })
    }
    fn verify<'a>(&'a self, payment: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            let op = Operation::Verify;
            let invoice = payment.order_id().ok_or(GatewayError::InvalidOrderId)?;
            let state = self.observe(payment, op).await?;
            match state {
                1 | 5 | 8 | 10 | 13 => {}
                2 | 3 | 4 | 9 | 12 => return Err(reject(op, Rejection::NotPaid)),
                _ => return Err(invalid(op)),
            }
            let reply = self
                .post(
                    "verify",
                    op,
                    &Verify {
                        api_key: &self.config.api_key,
                        payment_number: payment.payment_id().as_str(),
                        invoice_number: invoice,
                    },
                )
                .await?;
            if reply
                .payment_number
                .as_deref()
                .is_some_and(|id| id != payment.payment_id().as_str())
            {
                return Err(invalid(op));
            }
            match reply.amount {
                Some(amount) if amount == payment.original_amount().get() => {}
                Some(_) => return Err(invalid(op)),
                None => {
                    // Some successful replies omit the amount. Require fresh authenticated
                    // corroboration of the exact invoice, authority, amount and final state.
                    if self.observe(payment, op).await.map_err(|_| invalid(op))? != 1 {
                        return Err(invalid(op));
                    }
                }
            }
            let reference = match reply.reference_number {
                Some(value)
                    if !value.trim().is_empty() && !value.chars().any(char::is_whitespace) =>
                {
                    value
                }
                Some(_) => return Err(invalid(op)),
                None => payment.payment_id().as_str().to_owned(),
            };
            let reference = ProviderReference::new(reference).map_err(|_| invalid(op))?;
            if reply.already_verified == Some(true) {
                Ok(VerificationReceipt::AlreadyVerified(Some(reference)))
            } else {
                Ok(VerificationReceipt::Verified(reference))
            }
        })
    }
    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async move {
            let code = self.observe(&request.payment, Operation::Inquiry).await?;
            Ok(InquiryReceipt {
                status: status(code),
                reference: None,
            })
        })
    }
    fn callback_authority(&self, input: CallbackRequest<'_>) -> Result<PaymentId, DriverError> {
        callback(input).map(|v| v.0)
    }
    fn validate_callback(
        &self,
        input: CallbackRequest<'_>,
        payment: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        let (id, invoice, success, amount) = callback(input)?;
        if &id != payment.payment_id()
            || payment.order_id() != Some(invoice.as_str())
            || amount.is_some_and(|n| n != payment.original_amount().get())
        {
            return Err(DriverError::Callback);
        }
        Ok(success)
    }
    fn callback_allows_verification(
        &self,
        query: &str,
        payment: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        self.validate_callback(CallbackRequest::get(query), payment)
    }
}

#[cfg(test)]
mod tests;
