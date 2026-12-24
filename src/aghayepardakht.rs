//! AghayePardakht v2 merchant payment API. The provider accepts whole tomans.
use crate::{
    CallbackRequest, CreatePayment, DriverError, Failure, GatewayCapabilities, GatewayDriver,
    GatewayError, GatewayFuture, GatewayOperations, GatewayProtocol, InquiryReceipt, InquiryStatus,
    Operation, PaymentId, PaymentSession, ProviderReference, Rejection, Toman, TransactionRequest,
    VerificationReceipt, VerifyPayment,
    http::provider::{
        Transport, callback_fields, credential_valid, decode, invalid, reject, unknown,
    },
};
use reqwest::{Method, header::HeaderMap};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

const HOST: &str = "https://panel.aqayepardakht.ir";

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
struct InquiryCredentials {
    account: String,
    code: String,
}

#[derive(Clone)]
pub struct AghayePardakhtConfig {
    environment: Environment,
    pin: String,
    callback: CallbackMethod,
    timeout: Duration,
    inquiry: Option<InquiryCredentials>,
}

impl AghayePardakhtConfig {
    pub fn sandbox() -> Self {
        Self::new(Environment::Sandbox, "sandbox")
    }

    pub fn production(pin: &str) -> Result<Self, GatewayError> {
        if !credential_valid(pin) || pin.eq_ignore_ascii_case("sandbox") {
            return Err(GatewayError::InvalidConfiguration);
        }
        Ok(Self::new(Environment::Production, pin))
    }

    fn new(environment: Environment, pin: &str) -> Self {
        Self {
            environment,
            pin: pin.to_owned(),
            callback: CallbackMethod::Post,
            timeout: Duration::from_secs(15),
            inquiry: None,
        }
    }

    pub const fn environment(&self) -> Environment {
        self.environment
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

    /// The separate production account API requires a user account number and encryption key.
    pub fn with_inquiry_credentials(
        mut self,
        account: &str,
        code: &str,
    ) -> Result<Self, GatewayError> {
        if self.environment != Environment::Production
            || !credential_valid(account)
            || !credential_valid(code)
        {
            return Err(GatewayError::InvalidConfiguration);
        }
        self.inquiry = Some(InquiryCredentials {
            account: account.to_owned(),
            code: code.to_owned(),
        });
        Ok(self)
    }
}

#[derive(Clone)]
pub struct AghayePardakhtDriver {
    config: AghayePardakhtConfig,
    transport: Transport,
}

#[derive(Serialize)]
struct Create<'a> {
    pin: &'a str,
    amount: u64,
    callback: &'a str,
    callback_method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    invoice_id: Option<&'a str>,
    description: &'a str,
}
#[derive(Serialize)]
struct Verify<'a> {
    pin: &'a str,
    amount: u64,
    transid: &'a str,
}
#[derive(Serialize)]
struct Inquiry<'a> {
    account: &'a str,
    code: &'a str,
    transid: &'a str,
}

#[derive(Deserialize)]
struct Reply {
    status: String,
    code: Option<WireCode>,
    transid: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireCode {
    Integer(i32),
    Text(String),
}
impl WireCode {
    fn number(&self) -> Option<i32> {
        match self {
            Self::Integer(code) => Some(*code),
            Self::Text(code) => code.parse().ok(),
        }
    }
}

impl AghayePardakhtDriver {
    pub fn new(config: AghayePardakhtConfig) -> Result<Self, GatewayError> {
        Ok(Self {
            transport: Transport::new(config.timeout)?,
            config,
        })
    }
    async fn post(
        &self,
        path: &str,
        op: Operation,
        payload: &impl Serialize,
    ) -> Result<Reply, DriverError> {
        let body = serde_json::to_vec(payload).map_err(|_| invalid(op))?;
        let response = self
            .transport
            .send(
                Method::POST,
                &format!("{HOST}/api/v2/{path}"),
                HeaderMap::new(),
                body,
            )
            .await
            .map_err(|e| unknown(op, e))?;
        let reply: Reply = decode(&response, op)?;
        let code = reply.code.as_ref().and_then(WireCode::number);
        if response.status.as_u16() == 200
            && reply.status == "success"
            && ((op == Operation::Create && reply.code.is_none()) || code == Some(1))
        {
            return Ok(reply);
        }
        if response.status.as_u16() == 422
            && reply.status == "error"
            && reply.transid.is_none()
            && let Some(code) = code
        {
            if op == Operation::Verify && code == 0 {
                return Err(reject(op, Rejection::NotPaid));
            }
            if op == Operation::Verify && code == -10 {
                return Err(reject(op, Rejection::AmountMismatch));
            }
            let definitive = match op {
                Operation::Create => matches!(code,-6..=-1 | -17..=-11),
                Operation::Verify => matches!(code, -11..=-1),
                Operation::Inquiry => matches!(code, -7..=-1),
                _ => false,
            };
            if definitive {
                return Err(reject(op, Rejection::ProviderCode(code)));
            }
            return Err(unknown(op, Failure::ProviderCode(code)));
        }
        Err(invalid(op))
    }
}

fn tomans(amount: crate::Rial, operation: Operation) -> Result<u64, DriverError> {
    let value = Toman::try_from(amount)
        .map_err(|_| reject(operation, Rejection::AmountMismatch))?
        .get();
    if !(1_000..=400_000_000).contains(&value) {
        return Err(reject(operation, Rejection::ProviderCode(-5)));
    }
    Ok(value)
}

fn callback(callback: CallbackRequest<'_>) -> Result<(PaymentId, bool), DriverError> {
    let (id, status) = callback_fields(callback, "transid", "status")?;
    let success = match status.as_str() {
        "1" => true,
        "0" => false,
        _ => return Err(DriverError::Callback),
    };
    Ok((id, success))
}

impl GatewayDriver for AghayePardakhtDriver {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Rest,
            repeatable_verification: false,
        }
    }
    fn uses_managed_order_id(&self) -> bool {
        true
    }
    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            inquiry: self.config.inquiry.is_some(),
            ..GatewayOperations::default()
        }
    }
    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            let op = Operation::Create;
            let response = self
                .post(
                    "create",
                    op,
                    &Create {
                        pin: &self.config.pin,
                        amount: tomans(request.amount(), op)?,
                        callback: request.callback_url().as_str(),
                        callback_method: match self.config.callback {
                            CallbackMethod::Get => "GET",
                            CallbackMethod::Post => "POST",
                        },
                        invoice_id: request.order_id(),
                        description: request.description(),
                    },
                )
                .await?;
            let id = PaymentId::parse(response.transid.as_deref().ok_or_else(|| invalid(op))?)
                .map_err(|_| invalid(op))?;
            let prefix = match self.config.environment {
                Environment::Sandbox => "startpay/sandbox",
                Environment::Production => "startpay",
            };
            let url =
                Url::parse(&format!("{HOST}/{prefix}/{}", id.as_str())).map_err(|_| invalid(op))?;
            Ok(PaymentSession::new(id, url))
        })
    }
    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            let op = Operation::Verify;
            let reply = self
                .post(
                    "verify",
                    op,
                    &Verify {
                        pin: &self.config.pin,
                        amount: tomans(request.original_amount(), op)?,
                        transid: request.payment_id().as_str(),
                    },
                )
                .await?;
            if reply
                .transid
                .as_deref()
                .is_some_and(|id| id != request.payment_id().as_str())
            {
                return Err(invalid(op));
            }
            // Success confirms this submitted transid and original amount. The verify response
            // does not return a bank tracking number, so preserve the gateway's transaction ID.
            let reference =
                ProviderReference::new(request.payment_id().as_str()).map_err(|_| invalid(op))?;
            Ok(VerificationReceipt::Verified(reference))
        })
    }
    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async move {
            let op = Operation::Inquiry;
            let credentials = self
                .config
                .inquiry
                .as_ref()
                .ok_or(DriverError::Unsupported(op))?;
            let reply = self
                .post(
                    "transinquiry",
                    op,
                    &Inquiry {
                        account: &credentials.account,
                        code: &credentials.code,
                        transid: request.payment.payment_id().as_str(),
                    },
                )
                .await?;
            if reply
                .transid
                .as_deref()
                .is_some_and(|id| id != request.payment.payment_id().as_str())
            {
                return Err(invalid(op));
            }
            // This API reports success without an amount, verification state or bank reference.
            Ok(InquiryReceipt {
                status: InquiryStatus::Paid,
                reference: None,
            })
        })
    }
    fn callback_authority(&self, input: CallbackRequest<'_>) -> Result<PaymentId, DriverError> {
        callback(input).map(|(id, _)| id)
    }
    fn validate_callback(
        &self,
        input: CallbackRequest<'_>,
        request: &VerifyPayment,
    ) -> Result<bool, DriverError> {
        let (id, success) = callback(input)?;
        if &id != request.payment_id() {
            return Err(DriverError::Callback);
        }
        Ok(success)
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
