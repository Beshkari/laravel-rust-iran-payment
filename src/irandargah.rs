//! IranDargah REST v2. Original amounts and authorities are validated against the
//! authenticated verification response, including repeat verification.
use crate::{
    CallbackRequest, CreatePayment, DriverError, Failure, FinancialRequest, GatewayCapabilities,
    GatewayDriver, GatewayError, GatewayFuture, GatewayOperations, GatewayProtocol, InquiryReceipt,
    InquiryStatus, Operation, OperationReceipt, PaymentId, PaymentSession, ProviderReference,
    Rejection, TransactionRequest, VerificationReceipt, VerifyPayment,
    http::{
        Response,
        provider::{
            Transport, callback_fields, credential_valid, decode, invalid, reject, unknown,
        },
    },
};
use reqwest::{
    Method,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use ring::{
    digest, hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Environment {
    Sandbox,
    Production,
}

impl Environment {
    fn host(self) -> &'static str {
        match self {
            Self::Sandbox => "https://sandbox.irandargah.com",
            Self::Production => "https://ipg.irandargah.com",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CallbackMethod {
    Get,
    #[default]
    Post,
}

#[derive(Clone)]
pub struct IranDargahConfig {
    environment: Environment,
    token: String,
    secret: Option<String>,
    callback: CallbackMethod,
    timeout: Duration,
}

impl IranDargahConfig {
    pub fn production(token: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Production, token)
    }
    pub fn sandbox(token: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Sandbox, token)
    }
    fn new(environment: Environment, token: &str) -> Result<Self, GatewayError> {
        let prefix = match environment {
            Environment::Sandbox => "idg_test_",
            Environment::Production => "idg_live_",
        };
        if !credential_valid(token) || !token.starts_with(prefix) || token.len() == prefix.len() {
            return Err(GatewayError::InvalidConfiguration);
        }
        Ok(Self {
            environment,
            token: token.to_owned(),
            secret: None,
            callback: CallbackMethod::Post,
            timeout: Duration::from_secs(15),
        })
    }
    pub const fn environment(&self) -> Environment {
        self.environment
    }
    /// Enable required HMAC v2 request signing and authenticated response validation.
    pub fn with_signing_secret(mut self, secret: &str) -> Result<Self, GatewayError> {
        if !credential_valid(secret) {
            return Err(GatewayError::InvalidConfiguration);
        }
        self.secret = Some(secret.to_owned());
        Ok(self)
    }
    pub fn with_callback_method(mut self, callback: CallbackMethod) -> Self {
        self.callback = callback;
        self
    }
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, GatewayError> {
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(GatewayError::InvalidConfiguration);
        }
        self.timeout = timeout;
        Ok(self)
    }
}

#[derive(Clone)]
pub struct IranDargahDriver {
    config: IranDargahConfig,
    transport: Transport,
}

#[derive(Serialize)]
struct Create<'a> {
    amount: u64,
    order_id: &'a str,
    callback_url: &'a str,
    description: &'a str,
    action: &'static str,
    direct_verify: bool,
}
#[derive(Serialize)]
struct Verify<'a> {
    authority: &'a str,
    amount: u64,
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    status_code: i32,
    data: Option<T>,
    error: Option<ErrorCode>,
}
#[derive(Deserialize)]
struct ErrorCode {
    code: i32,
}
#[derive(Deserialize)]
struct Created {
    transaction: CreatedTransaction,
}
#[derive(Deserialize)]
struct CreatedTransaction {
    authority: String,
    gateway_url: String,
}
#[derive(Deserialize)]
struct Verified {
    verification: VerifiedTransaction,
}
#[derive(Deserialize)]
struct VerifiedTransaction {
    authority: String,
    amount: u64,
    ref_id: String,
}
#[derive(Deserialize)]
struct Observed {
    transaction: ObservedTransaction,
}
#[derive(Deserialize)]
struct ObservedTransaction {
    authority: String,
    amount: Option<u64>,
    ref_id: Option<String>,
    status: String,
}
#[derive(Deserialize)]
struct SandboxCancellation {
    success: bool,
    status: i32,
    data: Option<SandboxCancelled>,
}
#[derive(Deserialize)]
struct SandboxCancelled {
    authority: String,
}

impl IranDargahDriver {
    pub fn new(config: IranDargahConfig) -> Result<Self, GatewayError> {
        Ok(Self {
            transport: Transport::new(config.timeout)?,
            config,
        })
    }
    async fn send(
        &self,
        method: Method,
        path: &str,
        operation: Operation,
        body: Vec<u8>,
        idempotency: Option<&str>,
    ) -> Result<Response, DriverError> {
        let mut headers = HeaderMap::new();
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", self.config.token))
            .map_err(|_| invalid(operation))?;
        bearer.set_sensitive(true);
        headers.insert(AUTHORIZATION, bearer);
        if let Some(key) = idempotency {
            headers.insert(
                "idempotency-key",
                HeaderValue::from_str(key).map_err(|_| invalid(operation))?,
            );
        }
        if let Some(secret) = &self.config.secret {
            let time = unix_time().ok_or_else(|| invalid(operation))?.to_string();
            let mut nonce = [0; 16];
            SystemRandom::new()
                .fill(&mut nonce)
                .map_err(|_| invalid(operation))?;
            let nonce = hex(&nonce);
            let canonical = format!(
                "IRDG-HMAC-SHA256-V2\n{method}\n{path}\n\n{time}\n{nonce}\n{}",
                hex(digest::digest(&digest::SHA256, &body).as_ref())
            );
            let signature = hex(hmac::sign(
                &hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
                canonical.as_bytes(),
            )
            .as_ref());
            headers.insert("x-signature-version", HeaderValue::from_static("2"));
            for (name, value) in [
                ("x-timestamp", time),
                ("x-nonce", nonce),
                ("x-signature", signature),
            ] {
                let mut value = HeaderValue::from_str(&value).map_err(|_| invalid(operation))?;
                value.set_sensitive(true);
                headers.insert(name, value);
            }
        }
        let response = self
            .transport
            .send(
                method,
                &format!("{}{path}", self.config.environment.host()),
                headers,
                body,
            )
            .await
            .map_err(|err| unknown(operation, err))?;
        if let Some(secret) = &self.config.secret {
            verify_signature(&response, secret).ok_or_else(|| invalid(operation))?;
        }
        Ok(response)
    }

    async fn observe(&self, request: &VerifyPayment) -> Result<InquiryReceipt, DriverError> {
        let op = Operation::Inquiry;
        let response = self
            .send(
                Method::GET,
                &format!("/v2/payments/{}", request.payment_id().as_str()),
                op,
                vec![],
                None,
            )
            .await?;
        let envelope: Envelope<Observed> = decode_envelope(&response, op)?;
        if response.status.as_u16() != 200 {
            return Err(provider_error(&response, &envelope, op));
        }
        let transaction = envelope.data.ok_or_else(|| invalid(op))?.transaction;
        if transaction.authority != request.payment_id().as_str() {
            return Err(invalid(op));
        }
        if transaction.amount != Some(request.original_amount().get()) {
            return Err(reject(op, Rejection::AmountMismatch));
        }
        let status = match (
            envelope.success,
            envelope.status_code,
            transaction.status.as_str(),
        ) {
            (true, 200, "completed") => InquiryStatus::Verified,
            (false, 100, "pending") => InquiryStatus::Pending,
            (false, 400, "failed") => InquiryStatus::Failed,
            (false, 408, "timeout") => InquiryStatus::Expired,
            (false, 409, "cancelled") => InquiryStatus::Cancelled,
            _ if transaction.status == "unknown" && !envelope.success => InquiryStatus::Unknown,
            _ => return Err(invalid(op)),
        };
        let reference = transaction
            .ref_id
            .map(ProviderReference::new)
            .transpose()
            .map_err(|_| invalid(op))?;
        Ok(InquiryReceipt { status, reference })
    }
}

fn unix_time() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|time| time.as_secs())
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn verify_signature(response: &Response, secret: &str) -> Option<()> {
    let get = |name| {
        let mut values = response.headers.get_all(name).iter();
        let value = values.next()?.to_str().ok()?;
        if values.next().is_some() {
            return None;
        }
        Some(value)
    };
    let timestamp = get("x-response-timestamp")?;
    if unix_time()?.abs_diff(timestamp.parse().ok()?) > 300 {
        return None;
    }
    let signature = get("x-response-signature")?;
    if signature.len() != 64 || !signature.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut decoded = [0; 32];
    for (index, byte) in decoded.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&signature[index * 2..index * 2 + 2], 16).ok()?;
    }
    let mut body = response.body.clone();
    body.push(b':');
    body.extend_from_slice(timestamp.as_bytes());
    hmac::verify(
        &hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
        &body,
        &decoded,
    )
    .ok()
}

fn provider_error<T>(response: &Response, envelope: &Envelope<T>, op: Operation) -> DriverError {
    let Some(error) = &envelope.error else {
        return invalid(op);
    };
    if envelope.success || error.code != envelope.status_code || envelope.data.is_some() {
        return invalid(op);
    }
    let http = response.status.as_u16();
    let authenticated_rejection = matches!(
        (http, error.code),
        (401, -50 | -51) | (403, -52 | -53 | 403 | 451 | 452)
    );
    let definitive = authenticated_rejection
        || match op {
            Operation::Create => matches!(
                (http, error.code),
                (422, -2) | (400, -2 | -10 | -62..=-55 | -102) | (403, -99)
            ),
            Operation::Verify => matches!((http, error.code), (400, -19 | -33) | (422, -2)),
            Operation::Cancel => matches!((http, error.code), (400, 400) | (409, 409) | (404, 404)),
            Operation::Inquiry => matches!((http, error.code), (404, 404)),
            _ => false,
        };
    if definitive {
        reject(op, Rejection::ProviderCode(error.code))
    } else {
        unknown(op, Failure::ProviderCode(error.code))
    }
}

fn decode_envelope<T: serde::de::DeserializeOwned>(
    response: &Response,
    op: Operation,
) -> Result<Envelope<T>, DriverError> {
    if response.status.is_server_error() || matches!(response.status.as_u16(), 408 | 429) {
        if let Ok(envelope) = serde_json::from_slice::<Envelope<T>>(&response.body)
            && !envelope.success
            && envelope.data.is_none()
            && envelope
                .error
                .as_ref()
                .is_some_and(|error| error.code == envelope.status_code)
        {
            return Err(unknown(op, Failure::ProviderCode(envelope.status_code)));
        }
        return Err(unknown(op, Failure::HttpStatus(response.status.as_u16())));
    }
    decode(response, op)
}

fn success<T>(response: &Response, op: Operation) -> Result<T, DriverError>
where
    T: serde::de::DeserializeOwned,
{
    let envelope: Envelope<T> = decode_envelope(response, op)?;
    if (response.status.as_u16() == 200
        || (op == Operation::Create && response.status.as_u16() == 201))
        && envelope.success
        && (envelope.status_code == 200 || (op == Operation::Create && envelope.status_code == 100))
        && envelope.error.is_none()
    {
        envelope.data.ok_or_else(|| invalid(op))
    } else {
        Err(provider_error(response, &envelope, op))
    }
}

impl GatewayDriver for IranDargahDriver {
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
            cancel: true,
            ..GatewayOperations::default()
        }
    }
    fn should_verify_after_inquiry(&self, status: InquiryStatus) -> bool {
        matches!(status, InquiryStatus::Pending | InquiryStatus::Verified)
    }
    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            let op = Operation::Create;
            let order_id = request
                .order_id()
                .ok_or_else(|| reject(op, Rejection::ProviderCode(-2)))?;
            let maximum = if self.config.environment == Environment::Sandbox {
                10_000_000
            } else {
                4_000_000_000
            };
            if !(100_000..=maximum).contains(&request.amount().get())
                || request.description().chars().count() > 255
                || request.description().contains(['<', '>'])
                || request.callback_url().as_str().chars().count() > 500
            {
                return Err(reject(op, Rejection::ProviderCode(-2)));
            }
            let body = serde_json::to_vec(&Create {
                amount: request.amount().get(),
                order_id,
                callback_url: request.callback_url().as_str(),
                description: request.description(),
                action: match self.config.callback {
                    CallbackMethod::Get => "GET",
                    CallbackMethod::Post => "POST",
                },
                direct_verify: false,
            })
            .map_err(|_| invalid(op))?;
            // The documented payment endpoint accepts a unique string in Idempotency-Key.
            let key = hex(digest::digest(&digest::SHA256, order_id.as_bytes()).as_ref());
            let response = self
                .send(Method::POST, "/v2/payments", op, body, Some(&key))
                .await?;
            let data: Created = success(&response, op)?;
            let id = PaymentId::parse(&data.transaction.authority).map_err(|_| invalid(op))?;
            let url = Url::parse(&data.transaction.gateway_url).map_err(|_| invalid(op))?;
            let expected = format!(
                "{}/startpay/{}",
                self.config.environment.host(),
                id.as_str()
            );
            if url.as_str() != expected {
                return Err(invalid(op));
            }
            Ok(PaymentSession::new(id, url))
        })
    }
    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            let op = Operation::Verify;
            let body = serde_json::to_vec(&Verify {
                authority: request.payment_id().as_str(),
                amount: request.original_amount().get(),
            })
            .map_err(|_| invalid(op))?;
            let response = self
                .send(Method::POST, "/v2/verifications", op, body, None)
                .await?;
            let data: Verified = success(&response, op)?;
            if data.verification.authority != request.payment_id().as_str()
                || data.verification.amount != request.original_amount().get()
            {
                return Err(invalid(op));
            }
            let reference =
                ProviderReference::new(data.verification.ref_id).map_err(|_| invalid(op))?;
            Ok(VerificationReceipt::Verified(reference))
        })
    }
    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async move { self.observe(&request.payment).await })
    }
    fn cancel<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            let op = Operation::Cancel;
            let payment = &request.transaction.payment;
            // Bind the cancellation to the original amount before changing remote state.
            let previous = self.observe(payment).await.map_err(|_| invalid(op))?;
            if previous.status != InquiryStatus::Pending {
                return Err(reject(op, Rejection::ProviderCode(409)));
            }
            let path = format!("/v2/payments/{}/cancel", payment.payment_id().as_str());
            match self.config.environment {
                Environment::Production => {
                    let response = self
                        .send(Method::POST, &path, op, b"{\"force\":false}".to_vec(), None)
                        .await?;
                    let data: Observed = success(&response, op)?;
                    let tx = data.transaction;
                    if tx.authority != payment.payment_id().as_str()
                        || tx.status != "completed"
                        || tx.amount.is_some()
                        || tx.ref_id.is_some()
                    {
                        return Err(invalid(op));
                    }
                }
                Environment::Sandbox => {
                    let response = self.send(Method::PUT, &path, op, vec![], None).await?;
                    let data: SandboxCancellation = decode(&response, op)?;
                    if response.status.as_u16() != 200
                        || !data.success
                        || data.status != 200
                        || data
                            .data
                            .as_ref()
                            .is_none_or(|tx| tx.authority != payment.payment_id().as_str())
                    {
                        return Err(unknown(op, Failure::ProviderCode(data.status)));
                    }
                }
            }
            // The cancellation response is an operation receipt, so confirm the resulting status.
            let confirmed = self.observe(payment).await.map_err(|_| invalid(op))?;
            if confirmed.status != InquiryStatus::Cancelled {
                return Err(invalid(op));
            }
            Ok(OperationReceipt::default())
        })
    }
    fn callback_authority(&self, callback: CallbackRequest<'_>) -> Result<PaymentId, DriverError> {
        let (id, status) = callback_fields(callback, "authority", "status_code")?;
        status.parse::<i32>().map_err(|_| DriverError::Callback)?;
        Ok(id)
    }
    fn validate_callback(
        &self,
        callback: CallbackRequest<'_>,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        let (id, status) = callback_fields(callback, "authority", "status_code")?;
        if &id != request.payment_id() {
            return Err(DriverError::Callback);
        }
        Ok(matches!(
            status.parse::<i32>().map_err(|_| DriverError::Callback)?,
            100 | 201
        ))
    }
    fn callback_allows_verification(
        &self,
        query: &str,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        self.validate_callback(CallbackRequest::get(query), request)
    }
}

#[cfg(test)]
mod tests;
