//! Vandar IPG REST v3. Verification is one-shot and is never automatically replayed.
use crate::{
    CallbackPayload, CallbackRequest, CreatePayment, DriverError, Failure, GatewayCapabilities,
    GatewayDriver, GatewayError, GatewayFuture, GatewayOperations, GatewayProtocol, InquiryReceipt,
    InquiryStatus, Operation, PaymentId, PaymentSession, ProviderReference, Rejection,
    TransactionRequest, VerificationReceipt, VerifyPayment,
    http::provider::{
        Transport, callback_fields, credential_valid, decode, invalid, reject, unknown,
    },
};
use reqwest::{Method, header::HeaderMap};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

const HOST: &str = "https://ipg.vandar.io";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Environment {
    Sandbox,
    Production,
}

/// Sandbox requires a test key issued by Vandar; it uses the same documented IPG host.
#[derive(Clone)]
pub struct VandarConfig {
    environment: Environment,
    api_key: String,
    timeout: Duration,
}

impl VandarConfig {
    pub fn production(api_key: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Production, api_key)
    }
    pub fn sandbox(api_key: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Sandbox, api_key)
    }
    fn new(environment: Environment, api_key: &str) -> Result<Self, GatewayError> {
        if !credential_valid(api_key) {
            return Err(GatewayError::InvalidConfiguration);
        }
        Ok(Self {
            environment,
            api_key: api_key.to_owned(),
            timeout: Duration::from_secs(15),
        })
    }
    pub const fn environment(&self) -> Environment {
        self.environment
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
pub struct VandarDriver {
    config: VandarConfig,
    transport: Transport,
}

#[derive(Serialize)]
struct Create<'a> {
    api_key: &'a str,
    amount: u64,
    callback_url: &'a str,
    description: &'a str,
    #[serde(rename = "factorNumber", skip_serializing_if = "Option::is_none")]
    factor_number: Option<&'a str>,
}

#[derive(Serialize)]
struct Token<'a> {
    api_key: &'a str,
    token: &'a str,
}

#[derive(Deserialize)]
struct Reply {
    status: u8,
    token: Option<String>,
    amount: Option<String>,
    #[serde(rename = "transId")]
    transaction_id: Option<u64>,
    code: Option<u8>,
    #[serde(default)]
    errors: Vec<String>,
}

impl VandarDriver {
    pub fn new(config: VandarConfig) -> Result<Self, GatewayError> {
        Ok(Self {
            transport: Transport::new(config.timeout)?,
            config,
        })
    }
    async fn post(
        &self,
        path: &str,
        operation: Operation,
        payload: &impl Serialize,
    ) -> Result<Reply, DriverError> {
        let body = serde_json::to_vec(payload).map_err(|_| invalid(operation))?;
        let response = self
            .transport
            .send(
                Method::POST,
                &format!("{HOST}/api/v3/{path}"),
                HeaderMap::new(),
                body,
            )
            .await
            .map_err(|e| unknown(operation, e))?;
        let reply: Reply = decode(&response, operation)?;
        if reply.status == 1 && response.status.as_u16() == 200 && reply.errors.is_empty() {
            return Ok(reply);
        }
        // The API returns human-readable errors, not stable machine codes. A documented
        // creation input/authentication failure is definitive; verification failures
        // may include an already-confirmed payment and must remain uncertain.
        if reply.status == 0
            && !reply.errors.is_empty()
            && operation == Operation::Create
            && matches!(response.status.as_u16(), 400 | 401 | 403 | 422)
        {
            return Err(reject(
                operation,
                Rejection::ProviderCode(i32::from(response.status.as_u16())),
            ));
        }
        Err(unknown(
            operation,
            Failure::ProviderCode(i32::from(reply.status)),
        ))
    }

    async fn observe(
        &self,
        payment: &VerifyPayment,
        operation: Operation,
    ) -> Result<(InquiryStatus, ProviderReference), DriverError> {
        let reply = self
            .post(
                "transaction",
                operation,
                &Token {
                    api_key: &self.config.api_key,
                    token: payment.payment_id().as_str(),
                },
            )
            .await?;
        check_amount(&reply, payment, operation)?;
        let reference = reference(&reply, operation)?;
        let status = match reply.code {
            Some(0) => InquiryStatus::Unknown,
            Some(1) => InquiryStatus::Paid,
            Some(2) => InquiryStatus::Verified,
            Some(3) => InquiryStatus::Expired,
            Some(4) => InquiryStatus::Failed,
            _ => return Err(invalid(operation)),
        };
        Ok((status, reference))
    }
}

fn check_amount(
    reply: &Reply,
    payment: &VerifyPayment,
    operation: Operation,
) -> Result<(), DriverError> {
    let amount = reply
        .amount
        .as_deref()
        .and_then(whole_rials)
        .ok_or_else(|| invalid(operation))?;
    if amount != payment.original_amount().get() {
        return Err(reject(operation, Rejection::AmountMismatch));
    }
    Ok(())
}

fn whole_rials(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || (value.contains('.') && (fraction.is_empty() || !fraction.bytes().all(|b| b == b'0')))
    {
        return None;
    }
    whole.parse().ok()
}

fn reference(reply: &Reply, operation: Operation) -> Result<ProviderReference, DriverError> {
    let id = reply
        .transaction_id
        .filter(|&id| id > 0)
        .ok_or_else(|| invalid(operation))?;
    ProviderReference::new(id.to_string()).map_err(|_| invalid(operation))
}

impl GatewayDriver for VandarDriver {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Rest,
            repeatable_verification: false,
        }
    }
    fn allows_reclaim_after_unsubmitted_verification(&self) -> bool {
        true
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
    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            if request.amount().get() < 1000
                || request.description().chars().count() > 255
                || request.callback_url().as_str().chars().count() >= 255
            {
                return Err(reject(Operation::Create, Rejection::ProviderCode(422)));
            }
            let reply = self
                .post(
                    "send",
                    Operation::Create,
                    &Create {
                        api_key: &self.config.api_key,
                        amount: request.amount().get(),
                        callback_url: request.callback_url().as_str(),
                        description: request.description(),
                        factor_number: request.order_id(),
                    },
                )
                .await?;
            let id = PaymentId::parse(
                reply
                    .token
                    .as_deref()
                    .ok_or_else(|| invalid(Operation::Create))?,
            )
            .map_err(|_| invalid(Operation::Create))?;
            if !id.as_str().bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(invalid(Operation::Create));
            }
            let url = Url::parse(&format!("{HOST}/v3/{}", id.as_str()))
                .map_err(|_| invalid(Operation::Create))?;
            Ok(PaymentSession::new(id, url))
        })
    }
    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            // Vandar's verify body has no amount. Enforce the stored amount before and after the one-shot call.
            let (status, observed_reference) = self
                .observe(request, Operation::Verify)
                .await
                .map_err(|error| match error {
                    DriverError::Core(GatewayError::Indeterminate { cause, .. }) => {
                        GatewayError::VerificationNotDispatched { cause }.into()
                    }
                    other => other,
                })?;
            if status == InquiryStatus::Unknown {
                return Err(GatewayError::VerificationNotDispatched {
                    cause: Failure::ProviderCode(0),
                }
                .into());
            }
            if status != InquiryStatus::Paid {
                return Err(unknown(
                    Operation::Verify,
                    Failure::ProviderCode(match status {
                        InquiryStatus::Verified => 2,
                        InquiryStatus::Expired => 3,
                        InquiryStatus::Failed => 4,
                        _ => 0,
                    }),
                ));
            }
            let reply = self
                .post(
                    "verify",
                    Operation::Verify,
                    &Token {
                        api_key: &self.config.api_key,
                        token: request.payment_id().as_str(),
                    },
                )
                .await?;
            // A mismatch after a financial mutation is indeterminate.
            check_amount(&reply, request, Operation::Verify)
                .map_err(|_| invalid(Operation::Verify))?;
            let confirmed_reference = reference(&reply, Operation::Verify)?;
            if observed_reference != confirmed_reference {
                return Err(invalid(Operation::Verify));
            }
            Ok(VerificationReceipt::Verified(confirmed_reference))
        })
    }
    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async move {
            let (status, reference) = self.observe(&request.payment, Operation::Inquiry).await?;
            Ok(InquiryReceipt {
                status,
                reference: Some(reference),
            })
        })
    }
    fn callback_authority(&self, callback: CallbackRequest<'_>) -> Result<PaymentId, DriverError> {
        if !matches!(callback.payload, CallbackPayload::GetQuery(_)) {
            return Err(DriverError::Callback);
        }
        let (id, _) = callback_fields(callback, "token", "payment_status")?;
        Ok(id)
    }
    fn validate_callback(
        &self,
        callback: CallbackRequest<'_>,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        if !matches!(callback.payload, CallbackPayload::GetQuery(_)) {
            return Err(DriverError::Callback);
        }
        let (id, status) = callback_fields(callback, "token", "payment_status")?;
        if &id != request.payment_id() {
            return Err(DriverError::Callback);
        }
        Ok(status == "OK")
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
