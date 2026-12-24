//! Zarinpal v4 payment creation, verification, inquiry and production reversal.
use crate::{
    CallbackPayload, CallbackRequest, CreatePayment, DriverError, Failure, FinancialRequest,
    GatewayCapabilities, GatewayDriver, GatewayError, GatewayFuture, GatewayOperations,
    GatewayProtocol, InquiryReceipt, InquiryStatus, Operation, OperationReceipt, PaymentGateway,
    PaymentId, PaymentSession, ProviderReference, ReferenceId, Rejection, TransactionRequest,
    Verification, VerificationReceipt, VerifyPayment,
};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use std::{future::Future, num::NonZeroU64, time::Duration};
use thiserror::Error;
use url::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Environment {
    Sandbox,
    Production,
}

impl Environment {
    const fn host(self) -> &'static str {
        match self {
            Self::Sandbox => "https://sandbox.zarinpal.com",
            Self::Production => "https://payment.zarinpal.com",
        }
    }

    fn accepts(self, id: &PaymentId) -> bool {
        let prefix = match self {
            Self::Sandbox => b'S',
            Self::Production => b'A',
        };
        let id = id.as_str().as_bytes();
        id.len() == 36 && id[0] == prefix && id.iter().all(u8::is_ascii_alphanumeric)
    }
}

/// Merchant and environment configuration. Contains sensitive credentials.
#[derive(Clone)]
pub struct ZarinpalConfig {
    environment: Environment,
    merchant_id: String,
}

impl ZarinpalConfig {
    pub fn sandbox(merchant_id: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Sandbox, merchant_id)
    }

    pub fn production(merchant_id: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Production, merchant_id)
    }

    fn new(environment: Environment, merchant_id: &str) -> Result<Self, GatewayError> {
        if merchant_id.len() != 36
            || !merchant_id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            return Err(GatewayError::InvalidMerchantId);
        }

        Ok(Self {
            environment,
            merchant_id: merchant_id.to_owned(),
        })
    }

    pub const fn environment(&self) -> Environment {
        self.environment
    }
}

impl std::fmt::Debug for ZarinpalConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZarinpalConfig")
            .field("environment", &self.environment)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct Zarinpal {
    config: ZarinpalConfig,
    transport: HttpTransport,
}

impl Zarinpal {
    pub fn new(config: ZarinpalConfig) -> Result<Self, GatewayError> {
        let client = crate::http::client(Duration::from_secs(15))?;
        Ok(Self {
            config,
            transport: HttpTransport {
                client,
                #[cfg(all(test, feature = "laravel"))]
                fixture: None,
            },
        })
    }
}

impl PaymentGateway for Zarinpal {
    async fn create(&self, request: &CreatePayment) -> Result<PaymentSession, GatewayError> {
        create(&self.config, &self.transport, request).await
    }

    async fn verify(&self, request: &VerifyPayment) -> Result<Verification, GatewayError> {
        verify(&self.config, &self.transport, request).await
    }
}

/// Object-safe driver adapter for the Zarinpal payment API.
#[derive(Clone)]
pub struct ZarinpalDriver(Zarinpal);

impl ZarinpalDriver {
    #[cfg(all(test, feature = "laravel"))]
    pub(crate) fn from_fixture(gateway: Zarinpal) -> Self {
        Self(gateway)
    }

    pub fn new(config: ZarinpalConfig) -> Result<Self, GatewayError> {
        Ok(Self(Zarinpal::new(config)?))
    }

    fn reference(value: ReferenceId) -> Result<ProviderReference, DriverError> {
        ProviderReference::new(value.get().to_string()).map_err(|_| DriverError::Unknown(None))
    }
}

impl GatewayDriver for ZarinpalDriver {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Rest,
            repeatable_verification: true,
        }
    }

    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            inquiry: true,
            reverse: self.0.config.environment == Environment::Production,
            ..GatewayOperations::default()
        }
    }

    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move { Ok(self.0.create(request).await?) })
    }

    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            Ok(match self.0.verify(request).await? {
                Verification::Verified { reference } => {
                    VerificationReceipt::Verified(Self::reference(reference)?)
                }
                Verification::AlreadyVerified { reference } => {
                    VerificationReceipt::AlreadyVerified(
                        reference.map(Self::reference).transpose()?,
                    )
                }
            })
        })
    }

    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(
            async move { Ok(inquiry(&self.0.config, &self.0.transport, &request.payment).await?) },
        )
    }

    fn reverse<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            if !self.operations().reverse {
                return Err(DriverError::Unsupported(Operation::Reverse));
            }
            Ok(reverse(
                &self.0.config,
                &self.0.transport,
                &request.transaction.payment,
            )
            .await?)
        })
    }

    fn callback_authority(&self, callback: CallbackRequest<'_>) -> Result<PaymentId, DriverError> {
        let CallbackPayload::GetQuery(query) = callback.payload else {
            return Err(DriverError::Callback);
        };
        let callback = Callback::parse(query).map_err(|_| DriverError::Callback)?;
        if !self.0.config.environment.accepts(&callback.authority) {
            return Err(DriverError::Callback);
        }
        Ok(callback.authority)
    }

    fn callback_allows_verification(
        &self,
        raw_query: &str,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        Callback::parse(raw_query)
            .and_then(|callback| callback.should_verify(request))
            .map_err(|_| DriverError::Callback)
    }
}

#[derive(Serialize)]
struct WireCreate<'a> {
    merchant_id: &'a str,
    amount: u64,
    currency: &'static str,
    description: &'a str,
    callback_url: &'a str,
}

#[derive(Serialize)]
struct WireVerify<'a> {
    merchant_id: &'a str,
    amount: u64,
    authority: &'a str,
}

async fn create(
    config: &ZarinpalConfig,
    transport: &impl Transport,
    request: &CreatePayment,
) -> Result<PaymentSession, GatewayError> {
    let operation = Operation::Create;
    let payload = WireCreate {
        merchant_id: &config.merchant_id,
        amount: request.amount().get(),
        currency: "IRR",
        description: request.description(),
        callback_url: request.callback_url().as_str(),
    };
    let reply = send(config, transport, operation, &payload).await?;
    if reply.code != 100 {
        return Err(indeterminate(operation, Failure::InvalidResponse));
    }
    let id = reply
        .authority
        .as_deref()
        .and_then(|id| PaymentId::parse(id).ok())
        .filter(|id| config.environment.accepts(id))
        .ok_or(indeterminate(operation, Failure::InvalidResponse))?;
    let redirect = Url::parse(&format!(
        "{}/pg/StartPay/{}",
        config.environment.host(),
        id.as_str()
    ))
    .map_err(|_| indeterminate(operation, Failure::InvalidResponse))?;
    Ok(PaymentSession::new(id, redirect))
}

async fn verify(
    config: &ZarinpalConfig,
    transport: &impl Transport,
    request: &VerifyPayment,
) -> Result<Verification, GatewayError> {
    if !config.environment.accepts(request.payment_id()) {
        return Err(GatewayError::WrongEnvironment);
    }
    let operation = Operation::Verify;
    let payload = WireVerify {
        merchant_id: &config.merchant_id,
        amount: request.original_amount().get(),
        authority: request.payment_id().as_str(),
    };
    let reply = send(config, transport, operation, &payload).await?;
    if reply
        .authority
        .as_deref()
        .is_some_and(|authority| authority != request.payment_id().as_str())
    {
        return Err(indeterminate(operation, Failure::InvalidResponse));
    }
    let reference = reply.ref_id.and_then(NonZeroU64::new).map(ReferenceId::new);
    match (reply.code, reference) {
        (100, Some(reference)) => Ok(Verification::Verified { reference }),
        (101, reference) if reply.ref_id != Some(0) => {
            Ok(Verification::AlreadyVerified { reference })
        }
        _ => Err(indeterminate(operation, Failure::InvalidResponse)),
    }
}

#[derive(Serialize)]
struct WireAuthority<'a> {
    merchant_id: &'a str,
    authority: &'a str,
}

async fn authority_operation(
    config: &ZarinpalConfig,
    transport: &impl Transport,
    operation: Operation,
    request: &VerifyPayment,
) -> Result<GatewayData, GatewayError> {
    if !config.environment.accepts(request.payment_id()) {
        return Err(GatewayError::WrongEnvironment);
    }
    send(
        config,
        transport,
        operation,
        &WireAuthority {
            merchant_id: &config.merchant_id,
            authority: request.payment_id().as_str(),
        },
    )
    .await
}

async fn inquiry(
    config: &ZarinpalConfig,
    transport: &impl Transport,
    request: &VerifyPayment,
) -> Result<InquiryReceipt, GatewayError> {
    let reply = authority_operation(config, transport, Operation::Inquiry, request).await?;
    let status = match (reply.code, reply.status.as_deref()) {
        (100, Some("IN_BANK")) => InquiryStatus::Pending,
        (100, Some("PAID")) => InquiryStatus::Paid,
        (100, Some("VERIFIED")) => InquiryStatus::Verified,
        (100, Some("FAILED")) => InquiryStatus::Failed,
        (100, Some("REVERSED")) => InquiryStatus::Reversed,
        _ => return Err(indeterminate(Operation::Inquiry, Failure::InvalidResponse)),
    };
    Ok(InquiryReceipt {
        status,
        reference: None,
    })
}

async fn reverse(
    config: &ZarinpalConfig,
    transport: &impl Transport,
    request: &VerifyPayment,
) -> Result<OperationReceipt, GatewayError> {
    let reply = authority_operation(config, transport, Operation::Reverse, request).await?;
    if (reply.code, reply.message.as_deref()) != (100, Some("Reversed")) {
        return Err(indeterminate(Operation::Reverse, Failure::InvalidResponse));
    }
    Ok(OperationReceipt::default())
}

fn indeterminate(operation: Operation, cause: Failure) -> GatewayError {
    GatewayError::Indeterminate { operation, cause }
}

#[derive(Deserialize)]
struct GatewayData {
    code: i32,
    authority: Option<String>,
    ref_id: Option<u64>,
    status: Option<String>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct ErrorData {
    code: i32,
    authority: Option<String>,
    ref_id: Option<u64>,
}

impl ErrorData {
    fn rejection_code(&self) -> Option<i32> {
        (self.code < 0 && self.authority.is_none() && self.ref_id.is_none()).then_some(self.code)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Field<T> {
    Object(T),
    Empty([(); 0]),
    EmptyObject(EmptyObject),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyObject {}

#[derive(Deserialize)]
struct InquiryValidation {
    errors: InquiryValidationErrors,
}

#[derive(Deserialize)]
struct InquiryValidationErrors {
    authority: [String; 2],
}

#[derive(Deserialize)]
struct Envelope {
    data: Field<GatewayData>,
    errors: Field<ErrorData>,
}

struct Response {
    status: StatusCode,
    body: Vec<u8>,
}

trait Transport: Sync {
    fn post(
        &self,
        endpoint: &str,
        body: &(impl Serialize + Sync),
    ) -> impl Future<Output = Result<Response, Failure>> + Send;
}

#[derive(Clone)]
struct HttpTransport {
    client: Client,
    #[cfg(all(test, feature = "laravel"))]
    fixture: Option<Fixture>,
}

#[cfg(all(test, feature = "laravel"))]
type Fixture =
    std::sync::Arc<dyn Fn(&str, serde_json::Value) -> Result<Response, Failure> + Send + Sync>;

impl Transport for HttpTransport {
    async fn post(
        &self,
        endpoint: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<Response, Failure> {
        #[cfg(all(test, feature = "laravel"))]
        if let Some(fixture) = &self.fixture {
            let body = serde_json::to_value(body).map_err(|_| Failure::InvalidResponse)?;
            return fixture(endpoint, body);
        }
        let reply = crate::http::read(
            self.client
                .post(endpoint)
                .header(reqwest::header::ACCEPT, "application/json")
                .json(body),
        )
        .await?;
        Ok(Response {
            status: reply.status,
            body: reply.body,
        })
    }
}

async fn send(
    config: &ZarinpalConfig,
    transport: &impl Transport,
    operation: Operation,
    body: &(impl Serialize + Sync),
) -> Result<GatewayData, GatewayError> {
    let method = match operation {
        Operation::Create => "request",
        Operation::Verify => "verify",
        Operation::Inquiry => "inquiry",
        Operation::Reverse => "reverse",
        _ => unreachable!("only documented Zarinpal operations call the transport"),
    };
    let endpoint = format!("{}/pg/v4/payment/{method}.json", config.environment.host());
    let response = transport
        .post(&endpoint, body)
        .await
        .map_err(|cause| indeterminate(operation, cause))?;
    decode(response, operation)
}

fn decode(response: Response, operation: Operation) -> Result<GatewayData, GatewayError> {
    let status = response.status;
    if !(status == StatusCode::OK || status.is_client_error())
        || matches!(status.as_u16(), 408 | 429)
    {
        return Err(indeterminate(
            operation,
            Failure::HttpStatus(status.as_u16()),
        ));
    }

    let invalid = indeterminate(operation, Failure::InvalidResponse);
    let response: Envelope = serde_json::from_slice(&response.body).map_err(|_| {
        if operation == Operation::Inquiry
            && serde_json::from_slice::<InquiryValidation>(&response.body)
                .is_ok_and(|validation| validation.errors.authority[1] == "-54")
        {
            return GatewayError::Rejected {
                operation,
                reason: Rejection::UnknownPayment,
            };
        }
        if status.is_success() {
            invalid
        } else {
            indeterminate(operation, Failure::HttpStatus(status.as_u16()))
        }
    })?;
    let code = match (response.data, response.errors) {
        (Field::Object(data), Field::Empty([]))
            if data.code < 0
                && data.authority.is_none()
                && data.ref_id.is_none()
                && data.status.is_none() =>
        {
            data.code
        }
        (Field::Object(data), Field::Empty([])) if data.code >= 0 && status == StatusCode::OK => {
            return Ok(data);
        }
        (Field::Empty([]), Field::Object(error)) => error.rejection_code().ok_or(invalid)?,
        (Field::EmptyObject(_), Field::Object(error)) if operation == Operation::Reverse => {
            error.rejection_code().ok_or(invalid)?
        }
        _ => return Err(invalid),
    };
    let reason = match (operation, code) {
        (_, -52) => return Err(indeterminate(operation, Failure::ProviderInternal)),
        (Operation::Create, -19..=-13 | -11..=-9 | -41 | -40) => Rejection::ProviderCode(code),
        (Operation::Create, _) => {
            return Err(indeterminate(operation, Failure::ProviderCode(code)));
        }
        (Operation::Verify, -50) => Rejection::AmountMismatch,
        (Operation::Verify, -51) => Rejection::NotPaid,
        (Operation::Verify, -54 | -55) | (Operation::Inquiry, -54) => Rejection::UnknownPayment,
        (Operation::Reverse, -60 | -62 | -63) => Rejection::ProviderCode(code),
        (Operation::Reverse, _) => {
            return Err(indeterminate(operation, Failure::ProviderCode(code)));
        }
        _ => Rejection::ProviderCode(code),
    };
    Err(GatewayError::Rejected { operation, reason })
}

/// A browser-return hint. It carries no proof of payment.
#[derive(Debug)]
pub struct Callback {
    authority: PaymentId,
    returned_ok: bool,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum CallbackError {
    #[error("callback is missing or repeats a required field, or contains an invalid value")]
    Invalid,
    #[error("callback authority does not match the stored payment")]
    AuthorityMismatch,
}

impl Callback {
    /// Parses the raw query string without its leading question mark.
    pub fn parse(query: &str) -> Result<Self, CallbackError> {
        if query.len() > crate::callback::MAX_CALLBACK_BYTES {
            return Err(CallbackError::Invalid);
        }
        let mut authority = None;
        let mut status = None;
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "Authority" if authority.is_none() => {
                    authority = Some(PaymentId::parse(&value).map_err(|_| CallbackError::Invalid)?);
                }
                "Status" if status.is_none() => {
                    status = Some(match value.as_ref() {
                        "OK" => true,
                        "NOK" => false,
                        _ => return Err(CallbackError::Invalid),
                    });
                }
                "Authority" | "Status" => return Err(CallbackError::Invalid),
                _ => {}
            }
        }
        Ok(Self {
            authority: authority.ok_or(CallbackError::Invalid)?,
            returned_ok: status.ok_or(CallbackError::Invalid)?,
        })
    }

    /// May prompt verification only after matching the application's trusted record.
    pub fn should_verify(&self, request: &VerifyPayment) -> Result<bool, CallbackError> {
        if &self.authority != request.payment_id() {
            return Err(CallbackError::AuthorityMismatch);
        }
        Ok(self.returned_ok)
    }
}

#[cfg(test)]
mod tests;
