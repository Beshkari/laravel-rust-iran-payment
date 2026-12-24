//! PayPing REST v3 merchant API. Test tokens use the same official endpoints.
use crate::{
    CallbackPayload, CallbackRequest, CreatePayment, DriverError, Failure, FinancialRequest,
    GatewayCapabilities, GatewayDriver, GatewayError, GatewayFuture, GatewayOperations,
    GatewayProtocol, InquiryReceipt, InquiryStatus, Operation, OperationReceipt, PaymentId,
    PaymentSession, ProviderReference, Rejection, Rial, Toman, TransactionRequest,
    VerificationReceipt, VerifyPayment,
    http::{
        Response,
        provider::{Transport, credential_valid, decode, invalid, reject, unknown},
    },
};
use reqwest::{
    Method,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

const BASE: &str = "https://api.payping.ir/v3";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Environment {
    Sandbox,
    Production,
}

#[derive(Clone)]
pub struct PayPingConfig {
    environment: Environment,
    token: String,
    timeout: Duration,
    reversal: bool,
}

impl PayPingConfig {
    /// Requires a provider-issued test token. The API does not expose a distinct sandbox URL.
    pub fn sandbox(test_token: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Sandbox, test_token)
    }
    pub fn production(token: &str) -> Result<Self, GatewayError> {
        Self::new(Environment::Production, token)
    }
    fn new(environment: Environment, token: &str) -> Result<Self, GatewayError> {
        if !credential_valid(token) {
            return Err(GatewayError::InvalidConfiguration);
        }
        Ok(Self {
            environment,
            token: token.to_owned(),
            timeout: Duration::from_secs(15),
            reversal: false,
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
    /// Opt in before creating payments that may need the documented full reversal.
    pub fn with_reversal(mut self, enabled: bool) -> Self {
        self.reversal = enabled;
        self
    }
}

#[derive(Clone)]
pub struct PayPingDriver {
    config: PayPingConfig,
    transport: Transport,
    authorization: HeaderValue,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Create<'a> {
    amount: u64,
    return_url: &'a str,
    description: &'a str,
    client_ref_id: &'a str,
    is_reversible: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Created {
    payment_code: String,
    amount: u64,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Verify<'a> {
    payment_ref_id: i64,
    payment_code: &'a str,
    amount: u64,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Reverse<'a> {
    payment_ref_id: i64,
    payment_code: &'a str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Cancel<'a> {
    payment_code: &'a str,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    #[serde(alias = "Amount")]
    amount: u64,
    #[serde(alias = "ClientRefId")]
    client_ref_id: String,
    #[serde(alias = "PaymentRefId")]
    payment_ref_id: i64,
    #[serde(alias = "Code")]
    code: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Problem {
    status: Option<u16>,
    meta_data: Option<ProblemMeta>,
}
#[derive(Deserialize)]
struct ProblemMeta {
    code: i32,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Conflict {
    status: Option<u16>,
    meta_data: ConflictMeta,
}
#[derive(Deserialize)]
struct ConflictMeta {
    code: i32,
    message: Receipt,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    code: String,
    amount: u64,
    client_ref_id: String,
    payment_status: i32,
    tries: Option<Vec<ReportTry>>,
    ref_id: Option<String>,
    version: Option<i32>,
    multiple_type: Option<i32>,
    is_reversible: Option<bool>,
}
#[derive(Deserialize)]
struct ReportTry {
    id: i64,
    status: i32,
}

impl Report {
    fn candidate(&self, op: Operation) -> Result<&ReportTry, DriverError> {
        let mut candidates = self
            .tries
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|entry| matches!(entry.status, 3 | 5 | 7 | 8 | 10));
        let candidate = candidates.next().ok_or_else(|| invalid(op))?;
        if candidate.id <= 0
            || candidates.next().is_some()
            || self
                .ref_id
                .as_deref()
                .is_some_and(|id| !id.is_empty() && id.parse::<i64>() != Ok(candidate.id))
        {
            return Err(invalid(op));
        }
        Ok(candidate)
    }
}

fn toman(amount: Rial, op: Operation) -> Result<u64, DriverError> {
    // The v3 report detail represents the original Rial amount as int32.
    if amount.get() > i32::MAX as u64 {
        return Err(reject(op, Rejection::AmountMismatch));
    }
    Toman::try_from(amount)
        .map(Toman::get)
        .map_err(|_| reject(op, Rejection::AmountMismatch))
}

fn order_id(payment: &VerifyPayment) -> Result<&str, DriverError> {
    payment
        .order_id()
        .ok_or_else(|| GatewayError::InvalidOrderId.into())
}

fn failure(response: &Response, op: Operation) -> DriverError {
    let status = response.status.as_u16();
    let code = serde_json::from_slice::<Problem>(&response.body)
        .ok()
        .filter(|problem| problem.status.is_none_or(|value| value == status))
        .and_then(|problem| problem.meta_data)
        .map(|meta| meta.code);
    if matches!(status, 401 | 403) {
        return reject(
            op,
            Rejection::ProviderCode(code.unwrap_or(i32::from(status))),
        );
    }
    if status == 400 {
        match (op, code) {
            (
                Operation::Create,
                Some(
                    n @ (101 | 102 | 103 | 104 | 105 | 107 | 111 | 112 | 113 | 116 | 117 | 118
                    | 166 | 167 | 168 | 169),
                ),
            ) => return reject(op, Rejection::ProviderCode(n)),
            (Operation::Verify, Some(121)) => return reject(op, Rejection::NotPaid),
            (Operation::Verify, Some(137)) => return reject(op, Rejection::AmountMismatch),
            (Operation::Verify, Some(122)) => return reject(op, Rejection::UnknownPayment),
            (Operation::Cancel, Some(129)) => return reject(op, Rejection::ProviderCode(129)),
            _ => {}
        }
    }
    if matches!(status, 400 | 406) && op == Operation::Reverse && matches!(code, Some(134 | 135)) {
        return reject(
            op,
            Rejection::ProviderCode(code.expect("matched a provider code")),
        );
    }
    unknown(
        op,
        code.map_or(Failure::HttpStatus(status), Failure::ProviderCode),
    )
}

impl PayPingDriver {
    pub fn new(config: PayPingConfig) -> Result<Self, GatewayError> {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", config.token))
            .map_err(|_| GatewayError::InvalidConfiguration)?;
        authorization.set_sensitive(true);
        Ok(Self {
            transport: Transport::new(config.timeout)?,
            config,
            authorization,
        })
    }
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Vec<u8>,
        op: Operation,
    ) -> Result<Response, DriverError> {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, self.authorization.clone());
        self.transport
            .send(method, &format!("{BASE}{path}"), headers, body)
            .await
            .map_err(|cause| unknown(op, cause))
    }
    async fn json(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
        op: Operation,
    ) -> Result<Response, DriverError> {
        self.send(
            method,
            path,
            serde_json::to_vec(body).map_err(|_| invalid(op))?,
            op,
        )
        .await
    }
    async fn report(&self, payment: &VerifyPayment, op: Operation) -> Result<Report, DriverError> {
        let id = order_id(payment)?;
        toman(payment.original_amount(), op)?;
        let response = self
            .send(
                Method::GET,
                &format!("/report/{}", payment.payment_id().as_str()),
                Vec::new(),
                op,
            )
            .await?;
        if response.status.as_u16() != 200 {
            return Err(failure(&response, op));
        }
        let report: Report = decode(&response, op)?;
        if report.code != payment.payment_id().as_str()
            || report.client_ref_id != id
            || report.version.is_some_and(|v| v != 2)
            || report.multiple_type.is_some_and(|kind| kind != 0)
        {
            return Err(invalid(op));
        }
        if report.amount != payment.original_amount().get() {
            return Err(reject(op, Rejection::AmountMismatch));
        }
        Ok(report)
    }
}

fn check_receipt(
    receipt: &Receipt,
    payment: &VerifyPayment,
    reference: i64,
    amount: u64,
    op: Operation,
) -> Result<ProviderReference, DriverError> {
    if receipt.amount != amount
        || receipt.code != payment.payment_id().as_str()
        || receipt.client_ref_id != order_id(payment)?
        || receipt.payment_ref_id != reference
    {
        return Err(invalid(op));
    }
    ProviderReference::new(reference.to_string()).map_err(|_| invalid(op))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallbackData {
    client_ref_id: String,
    payment_code: String,
    payment_ref_id: Option<i64>,
    amount: u64,
}

fn callback(input: CallbackRequest<'_>) -> Result<(PaymentId, CallbackData, bool), DriverError> {
    if !matches!(input.payload, CallbackPayload::PostForm(_)) {
        return Err(DriverError::Callback);
    }
    let mut status = None;
    let mut data = None;
    for (key, value) in input.fields().ok_or(DriverError::Callback)? {
        match key.as_ref() {
            "status" if status.is_none() => {
                status = Some(match value.as_ref() {
                    "1" => true,
                    "0" => false,
                    _ => return Err(DriverError::Callback),
                })
            }
            "data" if data.is_none() && value.len() <= 65536 => {
                data = Some(
                    serde_json::from_str::<CallbackData>(&value)
                        .map_err(|_| DriverError::Callback)?,
                );
            }
            "status" | "data" => return Err(DriverError::Callback),
            _ => {}
        }
    }
    let success = status.ok_or(DriverError::Callback)?;
    let data = data.ok_or(DriverError::Callback)?;
    if data.client_ref_id.is_empty()
        || data.client_ref_id.len() > 50
        || data.amount == 0
        || (success && !data.payment_ref_id.is_some_and(|id| id > 0))
    {
        return Err(DriverError::Callback);
    }
    let id = PaymentId::parse(&data.payment_code).map_err(|_| DriverError::Callback)?;
    Ok((id, data, success))
}

impl GatewayDriver for PayPingDriver {
    fn capabilities(&self) -> GatewayCapabilities {
        GatewayCapabilities {
            protocol: GatewayProtocol::Rest,
            repeatable_verification: true,
        }
    }
    fn operations(&self) -> GatewayOperations {
        GatewayOperations {
            inquiry: true,
            cancel: true,
            reverse: self.config.reversal,
            ..GatewayOperations::default()
        }
    }
    fn uses_managed_order_id(&self) -> bool {
        true
    }

    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            let op = Operation::Create;
            let amount = toman(request.amount(), op)?;
            let id = request.order_id().ok_or(GatewayError::InvalidOrderId)?;
            let response = self
                .json(
                    Method::POST,
                    "/pay",
                    &Create {
                        amount,
                        return_url: request.callback_url().as_str(),
                        description: request.description(),
                        client_ref_id: id,
                        is_reversible: self.config.reversal,
                    },
                    op,
                )
                .await?;
            if response.status.as_u16() != 200 {
                return Err(failure(&response, op));
            }
            let created: Created = decode(&response, op)?;
            if created.amount != amount {
                return Err(invalid(op));
            }
            let id = PaymentId::parse(&created.payment_code).map_err(|_| invalid(op))?;
            let url = Url::parse(&format!("{BASE}/pay/start/{}", id.as_str()))
                .map_err(|_| invalid(op))?;
            Ok(PaymentSession::new(id, url))
        })
    }

    fn verify<'a>(&'a self, payment: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            let op = Operation::Verify;
            let amount = toman(payment.original_amount(), op)?;
            let report = self.report(payment, op).await?;
            match report.payment_status {
                5 | 15 | 25 => {}
                0 | 10 => return Err(reject(op, Rejection::NotPaid)),
                _ => return Err(invalid(op)),
            }
            let reference = report.candidate(op)?.id;
            let response = self
                .json(
                    Method::POST,
                    "/pay/verify",
                    &Verify {
                        payment_ref_id: reference,
                        payment_code: payment.payment_id().as_str(),
                        amount,
                    },
                    op,
                )
                .await?;
            match response.status.as_u16() {
                200 => {
                    let receipt: Receipt = decode(&response, op)?;
                    Ok(VerificationReceipt::Verified(check_receipt(
                        &receipt, payment, reference, amount, op,
                    )?))
                }
                409 => {
                    let conflict: Conflict = decode(&response, op)?;
                    if conflict.meta_data.code != 110 || conflict.status.is_some_and(|s| s != 409) {
                        return Err(failure(&response, op));
                    }
                    Ok(VerificationReceipt::AlreadyVerified(Some(check_receipt(
                        &conflict.meta_data.message,
                        payment,
                        reference,
                        amount,
                        op,
                    )?)))
                }
                _ => Err(failure(&response, op)),
            }
        })
    }

    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async move {
            let op = Operation::Inquiry;
            let report = self.report(&request.payment, op).await?;
            let status = match report.payment_status {
                0 => InquiryStatus::Pending,
                5 => {
                    report.candidate(op)?;
                    InquiryStatus::Paid
                }
                10 => InquiryStatus::Failed,
                15 | 25 => match report.candidate(op)?.status {
                    5 | 8 | 10 => InquiryStatus::Verified,
                    _ => InquiryStatus::Paid,
                },
                30 => InquiryStatus::Reversed,
                _ => InquiryStatus::Unknown,
            };
            Ok(InquiryReceipt {
                status,
                reference: None,
            })
        })
    }

    fn cancel<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            let op = Operation::Cancel;
            let payment = &request.transaction.payment;
            let report = self.report(payment, op).await?;
            if report.payment_status != 0
                || !report
                    .tries
                    .as_ref()
                    .is_some_and(|tries| tries.iter().all(|entry| entry.status == 0))
            {
                return Err(reject(op, Rejection::ProviderCode(129)));
            }
            let response = self
                .json(
                    Method::DELETE,
                    "/pay",
                    &Cancel {
                        payment_code: payment.payment_id().as_str(),
                    },
                    op,
                )
                .await?;
            if response.status.as_u16() != 204 {
                return Err(failure(&response, op));
            }
            Ok(OperationReceipt::default())
        })
    }

    fn reverse<'a>(&'a self, request: &'a FinancialRequest) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            let op = Operation::Reverse;
            if !self.config.reversal {
                return Err(DriverError::Unsupported(op));
            }
            let payment = &request.transaction.payment;
            let amount = toman(payment.original_amount(), op)?;
            let report = self.report(payment, op).await?;
            let candidate = report.candidate(op)?;
            if !matches!(report.payment_status, 15 | 25)
                || !matches!(candidate.status, 5 | 8)
                || report.is_reversible != Some(true)
                || request
                    .transaction
                    .reference
                    .as_ref()
                    .and_then(|r| r.as_str().parse::<i64>().ok())
                    != Some(candidate.id)
            {
                return Err(invalid(op));
            }
            let response = self
                .json(
                    Method::POST,
                    "/pay/reverse",
                    &Reverse {
                        payment_ref_id: candidate.id,
                        payment_code: payment.payment_id().as_str(),
                    },
                    op,
                )
                .await?;
            if response.status.as_u16() != 200 {
                return Err(failure(&response, op));
            }
            let receipt: Receipt = decode(&response, op)?;
            Ok(OperationReceipt {
                reference: Some(check_receipt(&receipt, payment, candidate.id, amount, op)?),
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
        let (id, data, success) = callback(input)?;
        if &id != payment.payment_id()
            || payment.order_id() != Some(data.client_ref_id.as_str())
            || toman(payment.original_amount(), Operation::Verify)
                .map_err(|_| DriverError::Callback)?
                != data.amount
        {
            return Err(DriverError::Callback);
        }
        Ok(success)
    }
}

#[cfg(test)]
mod tests;
