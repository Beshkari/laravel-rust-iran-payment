//! Pasargad Electronic Payment's Dorsa merchant REST API.
//!
//! The ordinary purchase workflow separates verification from irreversible
//! confirmation. Both are required by this driver's fulfillment policy.
use crate::{
    CallbackPayload, CallbackRequest, CreatePayment, DriverError, Failure, FinancialRequest,
    GatewayCapabilities, GatewayDriver, GatewayError, GatewayFuture, GatewayOperations,
    GatewayProtocol, InquiryReceipt, InquiryStatus, Operation, OperationReceipt, PaymentId,
    PaymentSession, ProviderReference, Rejection, TransactionRequest, VerificationReceipt,
    VerifyPayment,
    http::provider::{Transport, credential_valid, decode, invalid, reject, unknown},
};
use reqwest::{
    Method,
    header::{AUTHORIZATION, HeaderMap, HeaderValue, REFERER},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;
use url::Url;

const HOST: &str = "https://pep.shaparak.ir";

/// The production base path assigned to a merchant terminal by Pasargad.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DorsaEndpoint {
    Dorsa1,
    Dorsa2,
    Dorsa3,
    NvcService,
}

impl DorsaEndpoint {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dorsa1 => "dorsa1",
            Self::Dorsa2 => "dorsa2",
            Self::Dorsa3 => "dorsa3",
            Self::NvcService => "nvcservice",
        }
    }
}

/// Production terminal credentials. The current merchant guide does not
/// describe an isolated sandbox, and this configuration never selects one.
#[derive(Clone)]
pub struct DorsaConfig {
    endpoint: DorsaEndpoint,
    terminal_number: u64,
    username: String,
    password: String,
    origin: String,
    timeout: Duration,
    reversal: bool,
}

impl DorsaConfig {
    /// Configure an ordinary purchase terminal and its registered HTTPS origin.
    pub fn production(
        endpoint: DorsaEndpoint,
        terminal_number: u64,
        username: &str,
        password: &str,
        merchant_origin: &str,
    ) -> Result<Self, GatewayError> {
        if terminal_number == 0
            || terminal_number > i64::MAX as u64
            || !credential_valid(username)
            || !credential_valid(password)
        {
            return Err(GatewayError::InvalidConfiguration);
        }
        let url = Url::parse(merchant_origin).map_err(|_| GatewayError::InvalidConfiguration)?;
        if url.scheme() != "https"
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
            || url.path() != "/"
        {
            return Err(GatewayError::InvalidConfiguration);
        }
        Ok(Self {
            endpoint,
            terminal_number,
            username: username.to_owned(),
            password: password.to_owned(),
            origin: url.origin().ascii_serialization(),
            timeout: Duration::from_secs(15),
            reversal: false,
        })
    }

    pub const fn endpoint(&self) -> DorsaEndpoint {
        self.endpoint
    }

    pub const fn terminal_number(&self) -> u64 {
        self.terminal_number
    }

    /// Enable reversal only when the merchant contract grants a nonzero reversal window.
    pub fn with_reversal(mut self, enabled: bool) -> Self {
        self.reversal = enabled;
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
pub struct DorsaDriver {
    config: DorsaConfig,
    transport: Transport,
    referer: HeaderValue,
    base: String,
}

#[derive(Serialize)]
struct Login<'a> {
    username: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginReply {
    result_code: i32,
    token: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Purchase<'a> {
    invoice: &'a str,
    invoice_date: String,
    amount: u64,
    callback_api: &'a str,
    service_code: &'static str,
    service_type: &'static str,
    terminal_number: u64,
    description: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Created {
    url_id: String,
    url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Search<'a> {
    invoice_id: &'a str,
    check_verify: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Verify<'a> {
    invoice: &'a str,
    url_id: &'a str,
    check_verify: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Finalize<'a> {
    invoice: &'a str,
    url_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    invoice: String,
    reference_number: String,
    amount: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    status: i32,
    invoice: String,
    url: String,
    amount: u64,
    reference_number: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    result_code: i32,
    data: Option<Box<serde_json::value::RawValue>>,
}

impl Envelope {
    fn data<T: DeserializeOwned>(self, op: Operation) -> Result<T, DriverError> {
        // Decoding through Value would silently collapse duplicate fields before
        // the typed financial receipt is checked.
        let data = self.data.ok_or_else(|| invalid(op))?;
        serde_json::from_str(data.get()).map_err(|_| invalid(op))
    }
}

fn order_id(payment: &VerifyPayment) -> Result<&str, DriverError> {
    payment
        .order_id()
        .ok_or_else(|| GatewayError::InvalidOrderId.into())
}

fn reference(value: &str, op: Operation) -> Result<ProviderReference, DriverError> {
    if value == "0" || value.chars().any(char::is_whitespace) {
        return Err(invalid(op));
    }
    ProviderReference::new(value).map_err(|_| invalid(op))
}

impl Observation {
    fn reference(&self, op: Operation) -> Result<ProviderReference, DriverError> {
        reference(
            self.reference_number
                .as_deref()
                .ok_or_else(|| invalid(op))?,
            op,
        )
    }
}

fn provider_error(op: Operation, code: i32) -> DriverError {
    let definitive = match op {
        Operation::Create => matches!(
            code,
            13000
                | 13001
                | 13002
                | 13004
                | 13008
                | 13010
                | 13028
                | 13055
                | 13068
                | 13099
                | 13300
                | 13301
                | 13302
                | 13303
                | 13305
                | 13314
                | 13343
                | 13346
                | 13347
                | 13350
                | 13351
                | 13352
                | 13353
                | 13354
                | 13402
        ),
        Operation::Verify => {
            if matches!(code, 13025 | 13045) {
                return reject(op, Rejection::NotPaid);
            }
            if code == 13016 {
                return reject(op, Rejection::UnknownPayment);
            }
            false
        }
        Operation::Reverse => matches!(code, 13029 | 13076),
        _ => false,
    };
    if definitive || code == 401 {
        reject(op, Rejection::ProviderCode(code))
    } else {
        unknown(op, Failure::ProviderCode(code))
    }
}

impl DorsaDriver {
    pub fn new(config: DorsaConfig) -> Result<Self, GatewayError> {
        let referer = HeaderValue::from_str(&config.origin)
            .map_err(|_| GatewayError::InvalidConfiguration)?;
        let base = format!("{}/{}", HOST, config.endpoint.as_str());
        Ok(Self {
            transport: Transport::new(config.timeout)?,
            config,
            referer,
            base,
        })
    }

    async fn post(
        &self,
        path: &str,
        authorization: Option<&HeaderValue>,
        body: &impl Serialize,
        op: Operation,
    ) -> Result<crate::http::Response, DriverError> {
        let mut headers = HeaderMap::new();
        headers.insert(REFERER, self.referer.clone());
        if let Some(authorization) = authorization {
            headers.insert(AUTHORIZATION, authorization.clone());
        }
        let response = self
            .transport
            .send(
                Method::POST,
                &format!("{}{path}", self.base),
                headers,
                serde_json::to_vec(body).map_err(|_| invalid(op))?,
            )
            .await
            .map_err(|cause| unknown(op, cause))?;
        // Credentials rejected by the server are an explicit no-effect response.
        if matches!(response.status.as_u16(), 401 | 403) {
            return Err(reject(
                op,
                Rejection::ProviderCode(i32::from(response.status.as_u16())),
            ));
        }
        Ok(response)
    }

    async fn authenticate(&self, op: Operation) -> Result<HeaderValue, DriverError> {
        let response = self
            .post(
                "/token/getToken",
                None,
                &Login {
                    username: &self.config.username,
                    password: &self.config.password,
                },
                op,
            )
            .await?;
        let reply: LoginReply = decode(&response, op)?;
        if reply.result_code != 0 {
            return Err(reject(op, Rejection::ProviderCode(reply.result_code)));
        }
        if response.status.as_u16() != 200 {
            return Err(invalid(op));
        }
        let token = reply.token.ok_or_else(|| invalid(op))?;
        if token.is_empty() || token.len() > 8192 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid(op));
        }
        let mut header =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid(op))?;
        header.set_sensitive(true);
        Ok(header)
    }

    async fn call(
        &self,
        path: &str,
        authorization: &HeaderValue,
        body: &impl Serialize,
        op: Operation,
    ) -> Result<Envelope, DriverError> {
        let response = self.post(path, Some(authorization), body, op).await?;
        let reply: Envelope = decode(&response, op)?;
        if reply.result_code == 0 && response.status.as_u16() != 200 {
            return Err(invalid(op));
        }
        Ok(reply)
    }

    async fn observe(
        &self,
        payment: &VerifyPayment,
        authorization: &HeaderValue,
        op: Operation,
    ) -> Result<Observation, DriverError> {
        let invoice = order_id(payment)?;
        let reply = self
            .call(
                "/api/payment/payment-inquiry",
                authorization,
                &Search {
                    invoice_id: invoice,
                    check_verify: true,
                },
                op,
            )
            .await?;
        if reply.result_code != 0 {
            return Err(unknown(op, Failure::ProviderCode(reply.result_code)));
        }
        let observation: Observation = reply.data(op)?;
        // The inquiry must authenticate the same invoice AND the original urlId.
        if observation.invoice != invoice || observation.url != payment.payment_id().as_str() {
            return Err(invalid(op));
        }
        if observation.amount != payment.original_amount().get() {
            return Err(reject(op, Rejection::AmountMismatch));
        }
        Ok(observation)
    }

    async fn financial_preflight(
        &self,
        request: &FinancialRequest,
        authorization: &HeaderValue,
        op: Operation,
    ) -> Result<(Observation, ProviderReference), DriverError> {
        let observation = self
            .observe(&request.transaction.payment, authorization, op)
            .await?;
        let observed_reference = observation.reference(op)?;
        if request.transaction.reference.as_ref() != Some(&observed_reference) {
            return Err(invalid(op));
        }
        Ok((observation, observed_reference))
    }

    async fn check_after(
        &self,
        payment: &VerifyPayment,
        authorization: &HeaderValue,
        statuses: &[i32],
        expected: &ProviderReference,
        op: Operation,
    ) -> Result<(), DriverError> {
        // After a mutation/duplicate response, a failed read cannot establish
        // that the financial operation had no effect.
        let observation = self
            .observe(payment, authorization, op)
            .await
            .map_err(|_| invalid(op))?;
        if !statuses.contains(&observation.status) || &observation.reference(op)? != expected {
            return Err(invalid(op));
        }
        Ok(())
    }
}

fn check_receipt(
    receipt: Receipt,
    payment: &VerifyPayment,
    expected: &ProviderReference,
    op: Operation,
) -> Result<ProviderReference, DriverError> {
    let provider_reference = reference(&receipt.reference_number, op)?;
    if receipt.invoice != order_id(payment)?
        || receipt.amount != payment.original_amount().get()
        || &provider_reference != expected
    {
        return Err(invalid(op));
    }
    Ok(provider_reference)
}

fn callback(input: CallbackRequest<'_>) -> Result<(PaymentId, bool), DriverError> {
    if !matches!(input.payload, CallbackPayload::GetQuery(_)) {
        return Err(DriverError::Callback);
    }
    let mut invoice = None;
    let mut status = None;
    let mut bank_reference_seen = false;
    let mut track_id_seen = false;
    for (key, value) in input.fields().ok_or(DriverError::Callback)? {
        match key.as_ref() {
            "invoiceId" if invoice.is_none() && value.len() <= 50 => {
                invoice = Some(PaymentId::parse(&value).map_err(|_| DriverError::Callback)?);
            }
            "status" if status.is_none() => {
                status = Some(match value.as_ref() {
                    "success" | "unknown" => true,
                    "failed" | "cancel" | "expire" => false,
                    _ => return Err(DriverError::Callback),
                });
            }
            // These callback-only references are deliberately excluded from verification.
            "referenceNumber" if !bank_reference_seen => bank_reference_seen = true,
            "trackId" if !track_id_seen => track_id_seen = true,
            "invoiceId" | "status" | "referenceNumber" | "trackId" => {
                return Err(DriverError::Callback);
            }
            _ => {}
        }
    }
    Ok((
        invoice.ok_or(DriverError::Callback)?,
        status.ok_or(DriverError::Callback)?,
    ))
}

fn inquiry_status(status: i32) -> InquiryStatus {
    match status {
        0 => InquiryStatus::Paid,
        13025 => InquiryStatus::Failed,
        13029 => InquiryStatus::Settled,
        13033 => InquiryStatus::Reversed,
        13034 => InquiryStatus::Verified,
        _ => InquiryStatus::Unknown,
    }
}

impl GatewayDriver for DorsaDriver {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Rest,
            repeatable_verification: true,
        }
    }

    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            inquiry: true,
            settle: true,
            reverse: self.config.reversal,
            settlement_required: true,
            ..GatewayOperations::default()
        }
    }

    fn uses_managed_order_id(&self) -> bool {
        true
    }

    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            let op = Operation::Create;
            let invoice = request.order_id().ok_or(GatewayError::InvalidOrderId)?;
            if request.amount().get() > i64::MAX as u64 {
                return Err(reject(op, Rejection::AmountMismatch));
            }
            if request.callback_url().origin().ascii_serialization() != self.config.origin {
                return Err(GatewayError::InvalidCallbackUrl.into());
            }
            let authorization = self.authenticate(op).await?;
            let reply = self
                .call(
                    "/api/payment/purchase",
                    &authorization,
                    &Purchase {
                        invoice,
                        // The provider accepts any invoice date format; use ISO UTC date.
                        invoice_date: time::OffsetDateTime::now_utc().date().to_string(),
                        amount: request.amount().get(),
                        callback_api: request.callback_url().as_str(),
                        service_code: "8",
                        service_type: "PURCHASE",
                        terminal_number: self.config.terminal_number,
                        description: request.description(),
                    },
                    op,
                )
                .await?;
            if reply.result_code != 0 {
                return Err(provider_error(op, reply.result_code));
            }
            let created: Created = reply.data(op)?;
            let id = PaymentId::parse(&created.url_id).map_err(|_| invalid(op))?;
            let expected =
                Url::parse(&format!("{}/{}", self.base, id.as_str())).map_err(|_| invalid(op))?;
            let actual = Url::parse(&created.url).map_err(|_| invalid(op))?;
            if actual != expected {
                return Err(invalid(op));
            }
            Ok(PaymentSession::new(id, expected))
        })
    }

    fn validate_callback(
        &self,
        input: CallbackRequest<'_>,
        payment: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        let (invoice, signal) = callback(input)?;
        if payment.order_id() != Some(invoice.as_str()) {
            return Err(DriverError::Callback);
        }
        Ok(signal)
    }

    fn callback_allows_verification(
        &self,
        query: &str,
        payment: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        self.validate_callback(CallbackRequest::get(query), payment)
    }

    // Dorsa returns a merchant invoice, not urlId, in the GET callback. The
    // order-scoped handle_callback or handle_callback_request APIs are required.

    fn verify<'a>(&'a self, payment: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            let op = Operation::Verify;
            let authorization = self.authenticate(op).await?;
            let observed = self.observe(payment, &authorization, op).await?;
            match observed.status {
                0 | 13029 | 13034 => {}
                13025 => return Err(reject(op, Rejection::NotPaid)),
                _ => return Err(unknown(op, Failure::ProviderCode(observed.status))),
            }
            let expected = observed.reference(op)?;
            let reply = self
                .call(
                    "/api/payment/verify-payment",
                    &authorization,
                    &Verify {
                        invoice: order_id(payment)?,
                        url_id: payment.payment_id().as_str(),
                        check_verify: true,
                    },
                    op,
                )
                .await?;
            match reply.result_code {
                0 => Ok(VerificationReceipt::Verified(check_receipt(
                    reply.data(op)?,
                    payment,
                    &expected,
                    op,
                )?)),
                13428 | 13029 => {
                    self.check_after(payment, &authorization, &[13034, 13029], &expected, op)
                        .await?;
                    Ok(VerificationReceipt::AlreadyVerified(Some(expected)))
                }
                code => Err(provider_error(op, code)),
            }
        })
    }

    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async move {
            let op = Operation::Inquiry;
            let authorization = self.authenticate(op).await?;
            let observed = self.observe(&request.payment, &authorization, op).await?;
            let status = inquiry_status(observed.status);
            let reference = if matches!(
                status,
                InquiryStatus::Paid
                    | InquiryStatus::Verified
                    | InquiryStatus::Settled
                    | InquiryStatus::Reversed
            ) {
                Some(observed.reference(op)?)
            } else {
                None
            };
            if request.reference.is_some() && reference.is_some() && request.reference != reference
            {
                return Err(invalid(op));
            }
            Ok(InquiryReceipt { status, reference })
        })
    }

    fn settle<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            let op = Operation::Settle;
            let payment = &request.transaction.payment;
            let authorization = self.authenticate(op).await?;
            let (observed, expected) = self
                .financial_preflight(request, &authorization, op)
                .await?;
            if !matches!(observed.status, 13034 | 13029) {
                return Err(unknown(op, Failure::ProviderCode(observed.status)));
            }
            let reply = self
                .call(
                    "/api/payment/confirm-transactions",
                    &authorization,
                    &Finalize {
                        invoice: order_id(payment)?,
                        url_id: payment.payment_id().as_str(),
                    },
                    op,
                )
                .await?;
            let reference = match reply.result_code {
                0 => check_receipt(reply.data(op)?, payment, &expected, op)?,
                13029 => {
                    self.check_after(payment, &authorization, &[13029], &expected, op)
                        .await?;
                    expected
                }
                code => return Err(provider_error(op, code)),
            };
            Ok(OperationReceipt {
                reference: Some(reference),
            })
        })
    }

    fn reverse<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            let op = Operation::Reverse;
            if !self.config.reversal {
                return Err(DriverError::Unsupported(op));
            }
            let payment = &request.transaction.payment;
            let authorization = self.authenticate(op).await?;
            let (observed, expected) = self
                .financial_preflight(request, &authorization, op)
                .await?;
            // The API reference requires verification before reversal; the
            // irreversible confirmed state never permits another disposition.
            if observed.status == 13029 {
                return Err(reject(op, Rejection::ProviderCode(13029)));
            }
            if observed.status != 13034 {
                return Err(unknown(op, Failure::ProviderCode(observed.status)));
            }
            let reply = self
                .call(
                    "/api/payment/reverse-transactions",
                    &authorization,
                    &Finalize {
                        invoice: order_id(payment)?,
                        url_id: payment.payment_id().as_str(),
                    },
                    op,
                )
                .await?;
            if reply.result_code != 0 {
                return Err(provider_error(op, reply.result_code));
            }
            self.check_after(payment, &authorization, &[13033], &expected, op)
                .await?;
            Ok(OperationReceipt {
                reference: Some(expected),
            })
        })
    }
}

#[cfg(test)]
mod tests;
