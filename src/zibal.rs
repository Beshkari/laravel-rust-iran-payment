//! Zibal standard IPG v1 with optional corporate-account refunds.
use crate::{
    CallbackPayload, CallbackRequest, CreatePayment, DriverError, Failure, GatewayCapabilities,
    GatewayDriver, GatewayError, GatewayFuture, GatewayOperations, GatewayProtocol, InquiryReceipt,
    InquiryStatus, Operation, OperationReceipt, PaymentId, PaymentSession, ProviderReference,
    RefundPayment, Rejection, TransactionRequest, VerificationReceipt, VerifyPayment,
    http::provider::{
        Transport, callback_fields, credential_valid, decode, invalid, reject, unknown,
    },
};
use reqwest::{
    Method,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

const HOST: &str = "https://gateway.zibal.ir";
const PLATFORM: &str = "https://api.zibal.ir";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Environment {
    Sandbox,
    Production,
}

#[derive(Clone)]
struct RefundConfig {
    account: String,
    token: String,
}

#[derive(Clone)]
pub struct ZibalConfig {
    environment: Environment,
    merchant: String,
    timeout: Duration,
    refund: Option<RefundConfig>,
}

impl ZibalConfig {
    pub fn sandbox() -> Self {
        Self::new(Environment::Sandbox, "zibal")
    }
    pub fn production(merchant: &str) -> Result<Self, GatewayError> {
        if !credential_valid(merchant) || merchant.eq_ignore_ascii_case("zibal") {
            return Err(GatewayError::InvalidConfiguration);
        }
        Ok(Self::new(Environment::Production, merchant))
    }
    fn new(environment: Environment, merchant: &str) -> Self {
        Self {
            environment,
            merchant: merchant.to_owned(),
            timeout: Duration::from_secs(15),
            refund: None,
        }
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
    /// Enable direct refunds through a production corporate banking account.
    pub fn with_refunds(mut self, account_id: &str, token: &str) -> Result<Self, GatewayError> {
        if self.environment != Environment::Production
            || !credential_valid(account_id)
            || !credential_valid(token)
        {
            return Err(GatewayError::InvalidConfiguration);
        }
        self.refund = Some(RefundConfig {
            account: account_id.to_owned(),
            token: token.to_owned(),
        });
        Ok(self)
    }
}

#[derive(Clone)]
pub struct ZibalDriver {
    config: ZibalConfig,
    transport: Transport,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Create<'a> {
    merchant: &'a str,
    amount: u64,
    callback_url: &'a str,
    description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Track<'a> {
    merchant: &'a str,
    track_id: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    result: i32,
    track_id: Option<u64>,
    amount: Option<u64>,
    status: Option<i32>,
    ref_number: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Refund<'a> {
    track_id: u64,
    account_id: &'a str,
    amount: u64,
    try_reverse: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RefundLookup {
    refund_id: u64,
}
#[derive(Deserialize)]
struct PlatformReply<T> {
    result: i32,
    data: Option<T>,
    status: Option<bool>,
}
#[derive(Deserialize)]
struct RefundData {
    reversed: bool,
    remaining: u64,
    split: Vec<RefundSplit>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefundSplit {
    amount: u64,
    refund_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefundDetail {
    refund_id: String,
    amount: u64,
    status: i32,
    transaction_detail: RefundTransaction,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefundTransaction {
    track_id: u64,
    amount: u64,
}

impl ZibalDriver {
    pub fn new(config: ZibalConfig) -> Result<Self, GatewayError> {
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
                &format!("{HOST}/v1/{path}"),
                HeaderMap::new(),
                serde_json::to_vec(body).map_err(|_| invalid(op))?,
            )
            .await
            .map_err(|e| unknown(op, e))?;
        let reply: Reply = decode(&response, op)?;
        if response.status.as_u16() == 200
            && (reply.result == 100 || (op == Operation::Verify && reply.result == 201))
        {
            return Ok(reply);
        }
        if response.status.as_u16() == 200
            || matches!(response.status.as_u16(), 400 | 401 | 403 | 422)
        {
            let code = reply.result;
            if op == Operation::Verify && code == 202 {
                return Err(reject(op, Rejection::NotPaid));
            }
            let definitive = match op {
                Operation::Create => matches!(code, 102..=118 | 140 | 141),
                Operation::Verify | Operation::Inquiry | Operation::Refund => {
                    matches!(code, 102..=104 | 115 | 203)
                }
                _ => false,
            };
            if definitive {
                return Err(reject(op, Rejection::ProviderCode(code)));
            }
        }
        Err(unknown(op, Failure::ProviderCode(reply.result)))
    }

    async fn observe(
        &self,
        request: &VerifyPayment,
        op: Operation,
    ) -> Result<(InquiryReceipt, i32), DriverError> {
        let number = track(request.payment_id(), op)?;
        let reply = self
            .post(
                "inquiry",
                op,
                &Track {
                    merchant: &self.config.merchant,
                    track_id: number,
                },
            )
            .await?;
        if reply.result != 100 || reply.track_id.is_some_and(|id| id != number) {
            return Err(invalid(op));
        }
        check_amount(&reply, request, op)?;
        let code = reply.status.ok_or_else(|| invalid(op))?;
        let status = match code {
            -1 => InquiryStatus::Pending,
            1 => InquiryStatus::Verified,
            2 => InquiryStatus::Paid,
            3 => InquiryStatus::Cancelled,
            4..=12 | 21 => InquiryStatus::Failed,
            15 => InquiryStatus::Unknown,
            18 => InquiryStatus::Reversed,
            -2 | 16 => InquiryStatus::Unknown,
            _ => return Err(invalid(op)),
        };
        // Status 15 can describe a partial refund. It does not disclose the refunded balance.
        let reference = if matches!(code, 1 | 15 | 18) || (code == 2 && reply.ref_number.is_some())
        {
            Some(reference(&reply, op)?)
        } else {
            None
        };
        Ok((InquiryReceipt { status, reference }, code))
    }

    async fn platform<T: serde::de::DeserializeOwned>(
        &self,
        config: &RefundConfig,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, DriverError> {
        let op = Operation::Refund;
        let mut token =
            HeaderValue::from_str(&format!("Bearer {}", config.token)).map_err(|_| invalid(op))?;
        token.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, token);
        let response = self
            .transport
            .send(
                Method::POST,
                &format!("{PLATFORM}/v1/account/refund{path}"),
                headers,
                serde_json::to_vec(body).map_err(|_| invalid(op))?,
            )
            .await
            .map_err(|e| unknown(op, e))?;
        let reply: PlatformReply<T> = decode(&response, op)?;
        if response.status.as_u16() == 200 && reply.result == 1 && reply.status != Some(false) {
            return reply.data.ok_or_else(|| invalid(op));
        }
        // Platform failures may be returned after an asynchronous refund has registered.
        Err(unknown(op, Failure::ProviderCode(reply.result)))
    }
}

fn positive_number(value: &str) -> Option<u64> {
    let n = value.parse::<u64>().ok()?;
    (n > 0 && n <= i64::MAX as u64 && n.to_string() == value).then_some(n)
}
fn track(id: &PaymentId, op: Operation) -> Result<u64, DriverError> {
    positive_number(id.as_str()).ok_or_else(|| reject(op, Rejection::UnknownPayment))
}
fn check_amount(reply: &Reply, request: &VerifyPayment, op: Operation) -> Result<(), DriverError> {
    match reply.amount {
        Some(amount) if amount == request.original_amount().get() => Ok(()),
        Some(_) => Err(reject(op, Rejection::AmountMismatch)),
        None => Err(invalid(op)),
    }
}
fn reference(reply: &Reply, op: Operation) -> Result<ProviderReference, DriverError> {
    let value = reply
        .ref_number
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid(op))?;
    ProviderReference::new(value.to_string()).map_err(|_| invalid(op))
}
fn callback(input: CallbackRequest<'_>) -> Result<(PaymentId, bool), DriverError> {
    if !matches!(input.payload, CallbackPayload::GetQuery(_)) {
        return Err(DriverError::Callback);
    }
    let (id, success) = callback_fields(input, "trackId", "success")?;
    if positive_number(id.as_str()).is_none() {
        return Err(DriverError::Callback);
    }
    Ok((
        id,
        match success.as_str() {
            "1" => true,
            "0" => false,
            _ => return Err(DriverError::Callback),
        },
    ))
}

impl GatewayDriver for ZibalDriver {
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
            refund: self.config.refund.is_some(),
            partial_refunds: self.config.refund.is_some(),
            ..GatewayOperations::default()
        }
    }
    fn create<'a>(&'a self, request: &'a CreatePayment) -> GatewayFuture<'a, PaymentSession> {
        Box::pin(async move {
            let op = Operation::Create;
            if !(1_000..=4_000_000_000).contains(&request.amount().get()) {
                return Err(reject(op, Rejection::AmountMismatch));
            }
            if request.callback_url().as_str().chars().count() > 5000 {
                return Err(reject(op, Rejection::ProviderCode(117)));
            }
            let reply = self
                .post(
                    "request",
                    op,
                    &Create {
                        merchant: &self.config.merchant,
                        amount: request.amount().get(),
                        callback_url: request.callback_url().as_str(),
                        description: request.description(),
                        order_id: request.order_id(),
                    },
                )
                .await?;
            let number = reply
                .track_id
                .filter(|n| *n > 0 && *n <= i64::MAX as u64)
                .ok_or_else(|| invalid(op))?;
            let id = PaymentId::parse(&number.to_string()).map_err(|_| invalid(op))?;
            let url = Url::parse(&format!("{HOST}/start/{number}")).map_err(|_| invalid(op))?;
            Ok(PaymentSession::new(id, url))
        })
    }
    fn verify<'a>(&'a self, request: &'a VerifyPayment) -> GatewayFuture<'a, VerificationReceipt> {
        Box::pin(async move {
            let op = Operation::Verify;
            let number = track(request.payment_id(), op)?;
            let (previous, _) = self.observe(request, op).await?;
            match previous.status {
                InquiryStatus::Pending | InquiryStatus::Failed | InquiryStatus::Cancelled => {
                    return Err(reject(op, Rejection::NotPaid));
                }
                InquiryStatus::Paid | InquiryStatus::Verified => {}
                _ => return Err(invalid(op)),
            }
            let reply = self
                .post(
                    "verify",
                    op,
                    &Track {
                        merchant: &self.config.merchant,
                        track_id: number,
                    },
                )
                .await?;
            if reply.result == 201 {
                // A duplicate result does not necessarily carry amount or bank reference.
                // Obtain both from the authenticated inquiry for the same trackId.
                if reply.track_id.is_some_and(|id| id != number)
                    || reply
                        .amount
                        .is_some_and(|a| a != request.original_amount().get())
                    || reply.status.is_some_and(|status| status != 1)
                {
                    return Err(invalid(op));
                }
                let (current, _) = self.observe(request, op).await.map_err(|_| invalid(op))?;
                if reply.ref_number.is_some()
                    && reference(&reply, op).ok().as_ref() != current.reference.as_ref()
                {
                    return Err(invalid(op));
                }
                if current.status != InquiryStatus::Verified
                    || previous
                        .reference
                        .as_ref()
                        .is_some_and(|r| current.reference.as_ref() != Some(r))
                {
                    return Err(invalid(op));
                }
                return Ok(VerificationReceipt::AlreadyVerified(current.reference));
            }
            check_amount(&reply, request, op).map_err(|_| invalid(op))?;
            let confirmed = reference(&reply, op)?;
            if reply.status != Some(1)
                || previous.reference.as_ref().is_some_and(|r| r != &confirmed)
                || reply.track_id.is_some_and(|id| id != number)
            {
                return Err(invalid(op));
            }
            Ok(VerificationReceipt::Verified(confirmed))
        })
    }
    fn inquiry<'a>(&'a self, request: &'a TransactionRequest) -> GatewayFuture<'a, InquiryReceipt> {
        Box::pin(async move {
            self.observe(&request.payment, Operation::Inquiry)
                .await
                .map(|(receipt, _)| receipt)
        })
    }
    fn refund<'a>(&'a self, request: &'a RefundPayment) -> GatewayFuture<'a, OperationReceipt> {
        Box::pin(async move {
            let op = Operation::Refund;
            let config = self
                .config
                .refund
                .as_ref()
                .ok_or(DriverError::Unsupported(op))?;
            let transaction = &request.payment.transaction;
            let payment = &transaction.payment;
            let number = track(payment.payment_id(), op)?;
            if request.amount > payment.original_amount() {
                return Err(reject(op, Rejection::AmountMismatch));
            }
            let (previous, code) = self.observe(payment, op).await?;
            if !matches!(code, 1 | 15)
                || transaction
                    .reference
                    .as_ref()
                    .is_some_and(|r| previous.reference.as_ref() != Some(r))
            {
                return Err(invalid(op));
            }
            let data: RefundData = self
                .platform(
                    config,
                    "",
                    &Refund {
                        track_id: number,
                        account_id: &config.account,
                        amount: request.amount.get(),
                        try_reverse: false,
                    },
                )
                .await?;
            // Registration alone is asynchronous. Confirm each exact refund id and amount before
            // reporting success; a pending or mismatched split leaves the durable claim uncertain.
            let mut ids = Vec::new();
            let mut sum = 0u64;
            if data.reversed
                || data.split.is_empty()
                || data.split.len() > 8
                || data.remaining > payment.original_amount().get()
            {
                return Err(invalid(op));
            }
            for split in &data.split {
                let id = positive_number(&split.refund_id).ok_or_else(|| invalid(op))?;
                if ids.contains(&id) || split.amount == 0 {
                    return Err(invalid(op));
                }
                sum = sum.checked_add(split.amount).ok_or_else(|| invalid(op))?;
                ids.push(id);
            }
            if sum != request.amount.get() {
                return Err(invalid(op));
            }
            let journal = ProviderReference::new(
                ids.iter().map(u64::to_string).collect::<Vec<_>>().join(","),
            )
            .map_err(|_| invalid(op))?;
            for (id, split) in ids.into_iter().zip(&data.split) {
                let details: Vec<RefundDetail> = self
                    .platform(config, "/inquiry", &RefundLookup { refund_id: id })
                    .await
                    .map_err(|_| DriverError::Unknown(Some(journal.clone())))?;
                if details.len() != 1
                    || details[0].refund_id != split.refund_id
                    || details[0].amount != split.amount
                    || details[0].transaction_detail.track_id != number
                    || details[0].transaction_detail.amount != payment.original_amount().get()
                    || details[0].status != 2
                {
                    return Err(DriverError::Unknown(Some(journal)));
                }
            }
            Ok(OperationReceipt {
                reference: Some(journal),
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
