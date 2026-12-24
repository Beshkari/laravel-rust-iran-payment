use super::gateway::valid_name;
use super::persistence::{Completion, Store};
use super::{
    AttemptOutcome, CheckoutAttempt, DriverError, GatewayRegistry, PaymentAttempt, PaymentEvent,
    PaymentIntent, PaymentState, PaymentTransaction, VerificationReceipt,
};
use crate::driver::DriverOutcome;
use crate::{
    CallbackRequest, CreatePayment, GatewayOperations, Operation, PaymentId, ProviderReference,
    VerifyPayment,
};
use laravel::db::{Connection, Transaction};
use sha2::{Digest, Sha256};
use std::{future::Future, pin::Pin};
use thiserror::Error;
use url::Url;

#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum PaymentError {
    #[error("invalid payment configuration")]
    InvalidConfiguration,
    #[error("gateway name is already registered")]
    DuplicateGateway,
    #[error("gateway is not configured")]
    GatewayNotConfigured,
    #[error("gateway binding differs from the original account")]
    GatewayBindingChanged,
    #[error("invalid provider identifier or reference")]
    InvalidReference,
    #[error("invalid order key")]
    InvalidOrderKey,
    #[error("invalid checkout or operation key")]
    InvalidOperationKey,
    #[error("checkout is no longer active")]
    InactiveCheckout,
    #[error("a financial or verification operation requires completion or recovery")]
    OperationPending,
    #[error("refund exceeds the remaining amount")]
    RefundExceedsAvailable,
    #[error("gateway does not support partial refunds")]
    PartialRefundUnsupported,
    #[error("amount is outside the database integer range")]
    AmountOutOfRange,
    #[error("order key already has a different payment intent")]
    IdempotencyConflict,
    #[error("payment transaction is not found")]
    NotFound,
    #[error("payment state transition is invalid")]
    InvalidTransition,
    #[error("payment creation needs a trusted provider authority before reconciliation")]
    RecoveryRequired,
    #[error("this gateway does not declare repeatable verification")]
    ReconciliationUnsupported,
    #[error("the payment is not redirectable")]
    NotRedirectable,
    #[error("the payment is not verified")]
    NotVerified,
    #[error("payment fulfillment was rolled back")]
    FulfillmentFailed,
    #[error("payment storage failed")]
    Storage,
    #[error("payment database connection is unavailable")]
    DatabaseUnavailable,
    #[error("payment database transaction conflicted with another operation")]
    DatabaseConflict,
    #[error("payment data conflicts with a database constraint")]
    DatabaseConstraint,
    #[error("payment storage requires SQLite or an enabled PostgreSQL backend")]
    UnsupportedDatabase,
    #[error("payment lifecycle cannot run inside a transaction on its connection")]
    NestedTransaction,
    #[error("reconciliation is disabled or its configuration is invalid")]
    ReconciliationDisabled,
    #[error("reconciliation claim is stale")]
    StaleReconciliation,
    #[error(transparent)]
    Gateway(#[from] DriverError),
}

impl From<crate::InvalidProviderReference> for PaymentError {
    fn from(_: crate::InvalidProviderReference) -> Self {
        Self::InvalidReference
    }
}

pub type FulfillmentFuture<'a> = Pin<Box<dyn Future<Output = laravel::Result<()>> + Send + 'a>>;

/// Orchestrates durable writes and one network operation at a time for an order.
#[derive(Clone)]
pub struct PaymentManager {
    pub(super) store: Store,
    registry: GatewayRegistry,
    default_gateway: Option<String>,
}

impl PaymentManager {
    pub fn new(
        connection: Connection,
        registry: GatewayRegistry,
        default_gateway: Option<String>,
    ) -> Result<Self, PaymentError> {
        if let Some(name) = &default_gateway {
            registry.get(name)?;
        }
        Ok(Self {
            store: Store::new(connection)?,
            registry,
            default_gateway,
        })
    }

    pub const fn gateways(&self) -> &GatewayRegistry {
        &self.registry
    }

    /// The order key is the application's globally unique checkout idempotency key.
    /// A replay must preserve the amount, description, callback and explicit gateway.
    pub async fn prepare(
        &self,
        order_key: &str,
        gateway: Option<&str>,
        request: &CreatePayment,
    ) -> Result<PaymentTransaction, PaymentError> {
        validate_key(order_key)?;
        let amount =
            i64::try_from(request.amount().get()).map_err(|_| PaymentError::AmountOutOfRange)?;
        let digest = intent_digest(request);
        let existing = self.store.lookup(order_key).await?;
        let name = gateway
            .or(existing.as_ref().map(|order| order.gateway.as_str()))
            .or(self.default_gateway.as_deref())
            .ok_or(PaymentError::GatewayNotConfigured)?;
        if !valid_name(name) {
            return Err(PaymentError::GatewayNotConfigured);
        }
        let order = if let Some(order) = existing.as_ref() {
            order.clone()
        } else {
            let entry = self.registry.get(name)?;
            self.store
                .reserve(
                    order_key,
                    name,
                    &entry.account_binding,
                    amount,
                    &digest,
                    entry.driver.operations().settlement_required,
                )
                .await?
        };
        if order.gateway != name
            || order.amount != request.amount()
            || order.intent_digest != digest
        {
            return Err(PaymentError::IdempotencyConflict);
        }
        Ok(order)
    }

    /// Reserves the intent if needed and claims its single creation attempt.
    pub async fn create(
        &self,
        order_key: &str,
        gateway: Option<&str>,
        request: &CreatePayment,
    ) -> Result<PaymentTransaction, PaymentError> {
        let order = self.prepare(order_key, gateway, request).await?;
        if order.attempt_no != 1 && order.state == PaymentState::Created {
            return Ok(order);
        }
        self.send_create(order, request).await
    }

    /// Starts a new keyed checkout after a definitively closed attempt.
    /// The original intent, amount and creation parameters remain immutable.
    pub async fn start_attempt(
        &self,
        order_key: &str,
        checkout_key: &str,
        gateway: Option<&str>,
        request: &CreatePayment,
    ) -> Result<PaymentTransaction, PaymentError> {
        validate_key(checkout_key).map_err(|_| PaymentError::InvalidOperationKey)?;
        if checkout_key == "@initial" {
            return Err(PaymentError::InvalidOperationKey);
        }
        let order = self.required(order_key).await?;
        if order.amount != request.amount() || order.intent_digest != intent_digest(request) {
            return Err(PaymentError::IdempotencyConflict);
        }
        let name = gateway.unwrap_or(&order.gateway);
        let entry = self.registry.get(name)?;
        require_operation(entry, Operation::Create)?;
        let current = self
            .store
            .reserve_checkout(&order, checkout_key, name, entry)
            .await?;
        self.send_create(current, request).await
    }

    pub async fn intent(&self, order_key: &str) -> Result<Option<PaymentIntent>, PaymentError> {
        Ok(self.lookup(order_key).await?.map(PaymentIntent::from))
    }

    pub async fn checkout_attempts(
        &self,
        order_key: &str,
    ) -> Result<Vec<CheckoutAttempt>, PaymentError> {
        self.store.checkouts(&self.required(order_key).await?).await
    }

    async fn send_create(
        &self,
        order: PaymentTransaction,
        request: &CreatePayment,
    ) -> Result<PaymentTransaction, PaymentError> {
        if order.state != PaymentState::Created {
            if order.state == PaymentState::Pending {
                self.gateway_for(&order)?;
            }
            return Ok(order);
        }
        let entry = self.gateway_for(&order)?;
        let operations = require_operation(entry, Operation::Create)?;
        let Some(claim) = self
            .store
            .claim_guarded(
                &order,
                Operation::Create,
                false,
                false,
                operations.settlement_required,
                None,
            )
            .await?
        else {
            return self.current_checkout(&order).await;
        };
        let provider_request = if entry.driver.uses_managed_order_id() {
            request
                .clone()
                .with_order_id(&managed_order_id(&order))
                .map_err(DriverError::from)?
        } else {
            request.clone()
        };
        let result = entry.driver.create(&provider_request).await;
        let completion = match result {
            Ok(session) if valid_redirect(session.redirect_url()) => Completion {
                authority: Some(session.payment_id().clone()),
                redirect: Some(session.redirect_url().clone()),
                ..complete(PaymentState::Pending, AttemptOutcome::Succeeded)
            },
            Ok(_) => {
                return self
                    .finish_error(&claim, Operation::Create, DriverError::Unknown(None))
                    .await;
            }
            Err(error) => return self.finish_error(&claim, Operation::Create, error).await,
        };
        self.finish(&claim, &completion).await
    }

    pub async fn lookup(
        &self,
        order_key: &str,
    ) -> Result<Option<PaymentTransaction>, PaymentError> {
        validate_key(order_key)?;
        self.store.lookup(order_key).await
    }

    pub async fn redirect(&self, order_key: &str) -> Result<Url, PaymentError> {
        let payment = self.required(order_key).await?;
        self.gateway_for(&payment)?;
        if payment.state != PaymentState::Pending {
            return Err(PaymentError::NotRedirectable);
        }
        payment
            .redirect_url
            .filter(valid_redirect)
            .ok_or(PaymentError::NotRedirectable)
    }

    pub async fn handle_callback(
        &self,
        order_key: &str,
        raw_query: &str,
    ) -> Result<PaymentTransaction, PaymentError> {
        self.handle_callback_request(order_key, CallbackRequest::get(raw_query))
            .await
    }

    pub async fn handle_callback_request(
        &self,
        order_key: &str,
        callback: CallbackRequest<'_>,
    ) -> Result<PaymentTransaction, PaymentError> {
        if !callback.is_within_limits() {
            return Err(DriverError::Callback.into());
        }
        self.verify_callback(self.required(order_key).await?, callback)
            .await
    }

    /// Routes using the configured provider and callback authority. Retired
    /// authorities cannot route to a newer attempt on the same intent.
    pub async fn handle_gateway_callback(
        &self,
        gateway: &str,
        callback: CallbackRequest<'_>,
    ) -> Result<PaymentTransaction, PaymentError> {
        if !callback.is_within_limits() {
            return Err(DriverError::Callback.into());
        }
        let entry = self.registry.get(gateway)?;
        let authority = entry.driver.callback_authority(callback)?;
        let order = self
            .store
            .by_authority(gateway, &entry.account_binding, &authority)
            .await?;
        self.verify_callback(order, callback).await
    }

    async fn verify_callback(
        &self,
        order: PaymentTransaction,
        callback: CallbackRequest<'_>,
    ) -> Result<PaymentTransaction, PaymentError> {
        let entry = self.gateway_for(&order)?;
        let request = trusted_request(&order, entry.driver.uses_managed_order_id())?;
        let signal = entry.driver.validate_callback(callback, &request)?;
        if !signal {
            return Ok(order);
        }
        self.verify(order).await
    }

    /// Starts server-side verification with the trusted amount and normal replay controls.
    pub async fn verify_payment(
        &self,
        order_key: &str,
    ) -> Result<PaymentTransaction, PaymentError> {
        self.verify(self.required(order_key).await?).await
    }

    /// Verify a stored authority without trusting a callback. Never starts another payment.
    pub async fn reconcile(&self, order_key: &str) -> Result<PaymentTransaction, PaymentError> {
        let order = self.required(order_key).await?;
        if matches!(order.state, PaymentState::Pending | PaymentState::Unknown) {
            let entry = self.gateway_for(&order)?;
            trusted_request(&order, entry.driver.uses_managed_order_id())?;
            if !entry.driver.capabilities().repeatable_verification {
                return Err(PaymentError::ReconciliationUnsupported);
            }
        }
        self.verify(order).await
    }

    /// Operator-only recovery. Supply the original authority from a trusted provider record.
    /// An authority recovered here still requires server-side verification.
    pub async fn recover_authority(
        &self,
        order_key: &str,
        authority: &PaymentId,
    ) -> Result<PaymentTransaction, PaymentError> {
        let order = self.required(order_key).await?;
        self.gateway_for(&order)?;
        self.store.recover_authority(&order, authority).await
    }

    /// Records a provider-confirmed final closure. Use only after authoritative
    /// evidence proves this attempt cannot be charged and its sender cannot still submit.
    pub async fn confirm_closed(
        &self,
        order_key: &str,
        checkout_number: i64,
        state: PaymentState,
        evidence: &ProviderReference,
    ) -> Result<PaymentTransaction, PaymentError> {
        let order = self.required(order_key).await?;
        self.gateway_for(&order)?;
        self.store
            .confirm_closed(&order, checkout_number, state, evidence)
            .await
    }

    /// Only closes an order that has never been sent to a provider.
    pub async fn cancel(&self, order_key: &str) -> Result<PaymentTransaction, PaymentError> {
        self.store
            .close(&self.required(order_key).await?, PaymentState::Cancelled)
            .await
    }

    /// Only closes an order that has never been sent to a provider.
    pub async fn expire(&self, order_key: &str) -> Result<PaymentTransaction, PaymentError> {
        self.store
            .close(&self.required(order_key).await?, PaymentState::Expired)
            .await
    }

    pub async fn attempts(&self, order_key: &str) -> Result<Vec<PaymentAttempt>, PaymentError> {
        validate_key(order_key)?;
        self.store.attempts(order_key).await
    }

    pub async fn events(&self, order_key: &str) -> Result<Vec<PaymentEvent>, PaymentError> {
        validate_key(order_key)?;
        self.store.events(order_key).await
    }

    /// Runs fulfillment writes on the same SQL transaction as the once-only marker.
    /// Use the supplied transaction for local writes or a transactional outbox.
    pub async fn fulfill_once<F>(&self, order_key: &str, work: F) -> Result<bool, PaymentError>
    where
        F: for<'a> FnOnce(&'a mut Transaction<'static>) -> FulfillmentFuture<'a> + Send,
    {
        validate_key(order_key)?;
        self.store
            .fulfill_once(order_key, &self.registry, work)
            .await
    }

    pub(super) async fn required(&self, key: &str) -> Result<PaymentTransaction, PaymentError> {
        self.lookup(key).await?.ok_or(PaymentError::NotFound)
    }

    pub(super) fn gateway_for(
        &self,
        order: &PaymentTransaction,
    ) -> Result<&super::gateway::Entry, PaymentError> {
        let entry = self.registry.get(&order.gateway)?;
        if entry.account_binding != order.account_binding {
            return Err(PaymentError::GatewayBindingChanged);
        }
        Ok(entry)
    }

    async fn current_checkout(
        &self,
        expected: &PaymentTransaction,
    ) -> Result<PaymentTransaction, PaymentError> {
        let order = self.required(&expected.order_key).await?;
        if order.attempt_no != expected.attempt_no {
            return Err(PaymentError::InactiveCheckout);
        }
        Ok(order)
    }

    async fn verify(&self, order: PaymentTransaction) -> Result<PaymentTransaction, PaymentError> {
        if matches!(order.state, PaymentState::Pending | PaymentState::Unknown) {
            return self.verify_guarded(order, None).await;
        }
        if order.state == PaymentState::Verified
            && !order.fulfilled
            && !order.settlement_required
            && self
                .gateway_for(&order)
                .is_ok_and(|entry| entry.driver.operations().settlement_required)
        {
            return self.store.latch_existing_settlement(&order).await;
        }
        Ok(order)
    }

    pub(super) async fn verify_guarded(
        &self,
        order: PaymentTransaction,
        job: Option<&super::reconciliation::Job>,
    ) -> Result<PaymentTransaction, PaymentError> {
        let entry = self.gateway_for(&order)?;
        let operations = require_operation(entry, Operation::Verify)?;
        trusted_request(&order, entry.driver.uses_managed_order_id())?;
        let Some(claim) = self
            .store
            .claim_guarded(
                &order,
                Operation::Verify,
                entry.driver.capabilities().repeatable_verification,
                entry.driver.allows_reclaim_after_unsubmitted_verification(),
                operations.settlement_required,
                job,
            )
            .await?
        else {
            return self.current_checkout(&order).await;
        };
        let completion = match entry
            .driver
            .verify(&trusted_request(
                &claim,
                entry.driver.uses_managed_order_id(),
            )?)
            .await
        {
            Ok(VerificationReceipt::Verified(reference)) => Completion {
                reference: Some(reference),
                ..complete(PaymentState::Verified, AttemptOutcome::Succeeded)
            },
            Ok(VerificationReceipt::AlreadyVerified(reference)) => Completion {
                reference,
                ..complete(PaymentState::Verified, AttemptOutcome::Duplicate)
            },
            Err(error) => return self.finish_error(&claim, Operation::Verify, error).await,
        };
        self.finish(&claim, &completion).await
    }

    async fn finish(
        &self,
        order: &PaymentTransaction,
        completion: &Completion,
    ) -> Result<PaymentTransaction, PaymentError> {
        if let Some(current) = self.store.finish(order, completion).await? {
            return Ok(current);
        }
        self.current_checkout(order).await
    }

    async fn finish_error(
        &self,
        order: &PaymentTransaction,
        operation: Operation,
        error: DriverError,
    ) -> Result<PaymentTransaction, PaymentError> {
        let (state, outcome) = match (operation, error.outcome()) {
            (Operation::Create, DriverOutcome::Rejected)
                if rejection_matches(operation, &error) =>
            {
                (PaymentState::Failed, AttemptOutcome::Rejected)
            }
            (Operation::Verify, DriverOutcome::Unpaid) => (order.state, AttemptOutcome::Rejected),
            (Operation::Verify, DriverOutcome::Rejected)
                if rejection_matches(operation, &error) =>
            {
                (PaymentState::Unknown, AttemptOutcome::Rejected)
            }
            _ => (PaymentState::Unknown, AttemptOutcome::Unknown),
        };
        let completion = Completion {
            provider_code: error.journal_code(),
            ..complete(state, outcome)
        };
        if self.store.finish(order, &completion).await?.is_none() {
            return self.current_checkout(order).await;
        }
        Err(PaymentError::Gateway(error))
    }
}

fn complete(state: PaymentState, outcome: AttemptOutcome) -> Completion {
    Completion {
        state,
        outcome,
        authority: None,
        redirect: None,
        reference: None,
        provider_code: None,
    }
}

pub(super) fn validate_key(key: &str) -> Result<(), PaymentError> {
    if key.is_empty() || key.len() > 160 || key.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(PaymentError::InvalidOrderKey);
    }
    Ok(())
}

/// Keep the same deterministic provider identifier for the exact checkout used in creation.
fn managed_order_id(order: &PaymentTransaction) -> String {
    let mut digest = Sha256::new();
    digest.update(b"iran-payment-checkout-v1");
    digest.update((order.order_key.len() as u64).to_be_bytes());
    digest.update(order.order_key.as_bytes());
    digest.update(order.attempt_no.to_be_bytes());
    digest.update(order.account_binding.as_bytes());
    let id: String = digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    id[..48].to_owned()
}

pub(super) fn trusted_request(
    order: &PaymentTransaction,
    managed: bool,
) -> Result<VerifyPayment, PaymentError> {
    let authority = order
        .authority
        .clone()
        .ok_or(PaymentError::RecoveryRequired)?;
    let payment = VerifyPayment::from_trusted_record(authority, order.amount);
    if managed {
        return Ok(payment
            .with_order_id(&managed_order_id(order))
            .map_err(DriverError::from)?);
    }
    Ok(payment)
}

fn valid_redirect(url: &Url) -> bool {
    url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
}

fn intent_digest(request: &CreatePayment) -> String {
    let mut digest = Sha256::new();
    digest.update((request.description().len() as u64).to_be_bytes());
    digest.update(request.description().as_bytes());
    digest.update(request.callback_url().as_str().as_bytes());
    if let Some(id) = request.order_id() {
        digest.update([0]);
        digest.update(id.as_bytes());
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn require_operation(
    entry: &super::gateway::Entry,
    operation: Operation,
) -> Result<GatewayOperations, PaymentError> {
    let capabilities = entry.driver.operations();
    if !capabilities.supports(operation) {
        return Err(DriverError::Unsupported(operation).into());
    }
    Ok(capabilities)
}

fn rejection_matches(operation: Operation, error: &DriverError) -> bool {
    !matches!(error, DriverError::Core(crate::GatewayError::Rejected { operation: other, .. })
        if *other != operation)
}
