use super::{
    PaymentError, ProviderReference,
    database::{database_error, epoch, lock_order, supports},
};
use crate::{Operation, PaymentId, PaymentState, Rial};
use laravel::db::{Connection, Row, Transaction, query};
use std::fmt;
use url::Url;

macro_rules! stored_enum {
    ($name:ident { $($variant:ident => $stored:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub(super) fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $stored),+ }
            }

            pub(super) fn read(value: &str) -> Result<Self, PaymentError> {
                match value { $($stored => Ok(Self::$variant)),+, _ => Err(PaymentError::Storage) }
            }
        }
    };
}

impl PaymentState {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Pending => "pending",
            Self::Verified => "verified",
            Self::Settled => "settled",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
            Self::Reversed => "reversed",
            Self::PartiallyRefunded => "partially_refunded",
            Self::Refunded => "refunded",
            Self::Unknown => "unknown",
        }
    }

    pub(super) fn read(value: &str) -> Result<Self, PaymentError> {
        match value {
            "created" => Ok(Self::Created),
            "pending" => Ok(Self::Pending),
            "verified" => Ok(Self::Verified),
            "settled" => Ok(Self::Settled),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "expired" => Ok(Self::Expired),
            "reversed" => Ok(Self::Reversed),
            "partially_refunded" => Ok(Self::PartiallyRefunded),
            "refunded" => Ok(Self::Refunded),
            "unknown" => Ok(Self::Unknown),
            _ => Err(PaymentError::Storage),
        }
    }
}

stored_enum!(AttemptOutcome {
    Started => "started", Succeeded => "succeeded", Duplicate => "duplicate",
    Rejected => "rejected", Unknown => "unknown",
});

stored_enum!(EventKind {
    Created => "created", CreationStarted => "creation_started", VerificationStarted => "verification_started",
    AttemptExpired => "attempt_expired", AttemptFinished => "attempt_finished", Closed => "closed", Fulfilled => "fulfilled",
    CreationRecovered => "creation_recovered",
    CheckoutStarted => "checkout_started", OperationStarted => "operation_started",
    OperationFinished => "operation_finished", OperationResolved => "operation_resolved",
    ClosureConfirmed => "closure_confirmed",

});

#[derive(Clone)]
pub struct PaymentTransaction {
    pub order_key: String,
    pub gateway: String,
    pub amount: Rial,
    pub state: PaymentState,
    pub authority: Option<PaymentId>,
    pub redirect_url: Option<Url>,
    pub reference: Option<ProviderReference>,
    pub fulfilled: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub(crate) account_binding: String,
    pub(crate) intent_digest: String,
    pub(super) revision: i64,
    pub(super) attempt_no: i64,
    pub(super) attempt_key: String,
    pub(super) refunded_rial: u64,
    pub(super) settlement_required: bool,
}

impl fmt::Debug for PaymentTransaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaymentTransaction")
            .field("state", &self.state)
            .field("fulfilled", &self.fulfilled)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct PaymentAttempt {
    pub revision: i64,
    pub operation: Operation,
    pub outcome: AttemptOutcome,
    pub provider_code: Option<ProviderReference>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub checkout_number: i64,
    pub operation_key: Option<String>,
    pub refund_amount: Option<Rial>,
    pub receipt_reference: Option<ProviderReference>,
    pub state_before_operation: Option<PaymentState>,
    pub resolution_reference: Option<ProviderReference>,
}

impl fmt::Debug for PaymentAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaymentAttempt")
            .field("revision", &self.revision)
            .field("checkout_number", &self.checkout_number)
            .field("operation", &self.operation)
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct PaymentEvent {
    pub id: i64,
    pub kind: EventKind,
    pub state: PaymentState,
    pub created_at: i64,
    pub checkout_number: i64,
    pub operation_revision: Option<i64>,
    pub evidence_reference: Option<ProviderReference>,
}

#[derive(Clone)]
pub(crate) struct Store(pub(super) Connection);

pub(crate) struct Completion {
    pub(crate) state: PaymentState,
    pub(crate) outcome: AttemptOutcome,
    pub(crate) authority: Option<PaymentId>,
    pub(crate) redirect: Option<Url>,
    pub(crate) reference: Option<ProviderReference>,
    pub(crate) provider_code: Option<String>,
}

impl Store {
    pub(crate) fn new(connection: Connection) -> Result<Self, PaymentError> {
        if !supports(connection.driver()) {
            return Err(PaymentError::UnsupportedDatabase);
        }
        Ok(Self(connection))
    }

    pub(super) async fn begin(&self) -> Result<Transaction<'static>, PaymentError> {
        let tx = self.0.begin().await.map_err(database_error)?;
        if tx.level() != 1 {
            tx.rollback().await.map_err(database_error)?;
            return Err(PaymentError::NestedTransaction);
        }
        Ok(tx)
    }

    pub(crate) async fn lookup(
        &self,
        key: &str,
    ) -> Result<Option<PaymentTransaction>, PaymentError> {
        query!(
            self.0,
            "SELECT * FROM iran_payment_transactions WHERE order_key = {key}"
        )
        .use_write_connection()
        .select_one()
        .await
        .map_err(database_error)?
        .map(read_order)
        .transpose()
    }

    pub(super) async fn read_for_inquiry(
        &self,
        key: &str,
    ) -> Result<PaymentTransaction, PaymentError> {
        let mut tx = self.begin().await?;
        let current = read_locked(&mut tx, key).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(current)
    }

    pub(crate) async fn reserve(
        &self,
        key: &str,
        gateway: &str,
        binding: &str,
        amount: i64,
        digest: &str,
        settlement_required: bool,
    ) -> Result<PaymentTransaction, PaymentError> {
        let mut tx = self.begin().await?;
        let needs_settlement = i64::from(settlement_required);
        let inserted = query!(tx, "INSERT INTO iran_payment_transactions
          (order_key, gateway, account_binding, amount_rial, intent_digest, settlement_required, state)
          VALUES ({key}, {gateway}, {binding}, {amount}, {digest}, {needs_settlement}, 'created') ON CONFLICT(order_key) DO NOTHING")
            .update()
            .await
            .map_err(database_error)?;
        // The SQLite adapter counts writes performed by checkout history triggers.
        if inserted != 0 {
            event(&mut tx, key, EventKind::Created, PaymentState::Created).await?;
        }
        let order = read_locked(&mut tx, key).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(order)
    }

    pub(super) async fn claim_guarded(
        &self,
        expected: &PaymentTransaction,
        operation: Operation,
        repeatable: bool,
        allow_unsubmitted: bool,
        settlement_required: bool,
        job: Option<&super::reconciliation::Job>,
    ) -> Result<Option<PaymentTransaction>, PaymentError> {
        let mut tx = self.begin().await?;
        let key = expected.order_key.as_str();
        // A separate statement acquires the order lock before the lease clock and
        // predicates are read. This matters when PostgreSQL would wait on a concurrent writer.
        let current = lock_order(&mut tx, key).await?;
        let now = epoch(&mut tx).await?;
        if let Some(job) = job {
            super::reconciliation::fence(&mut tx, job, now).await?;
            if current.revision != expected.revision || current.attempt_no != expected.attempt_no {
                return Err(PaymentError::StaleReconciliation);
            }
        }
        if current.attempt_no != expected.attempt_no
            || current.gateway != expected.gateway
            || current.account_binding != expected.account_binding
        {
            return Err(PaymentError::InactiveCheckout);
        }
        // A competing verifier may already own the lease. The stricter policy
        // still needs to survive the no-dispatch return for this checkout.
        Self::latch_settlement(&mut tx, &current, settlement_required).await?;
        let (claim, kind) = match operation {
            Operation::Create => (
                query!(tx, "UPDATE iran_payment_transactions
                    SET state = 'unknown', revision = revision + 1, updated_at = {now}
                    WHERE order_key = {key} AND attempt_no = {expected.attempt_no} AND state = 'created'"),
                EventKind::CreationStarted,
            ),
            Operation::Verify => {
                let authority = expected.authority.as_ref().map(PaymentId::as_str);
                let verify_until = now + 60;
                (
                    query!(tx, "UPDATE iran_payment_transactions SET revision = revision + 1,
                        verify_until = {verify_until}, updated_at = {now}
                        WHERE order_key = {key} AND attempt_no = {expected.attempt_no} AND authority = {authority}
                        AND state IN ('pending','unknown') AND lifecycle_state IS NULL
                        AND NOT EXISTS (SELECT 1 FROM iran_payment_financial_operations a
                            WHERE a.order_key = iran_payment_transactions.order_key
                            AND a.attempt_no = iran_payment_transactions.attempt_no
                            AND a.outcome IN ('started','unknown'))
                        AND (verify_until IS NULL OR verify_until <= {now})
                        AND ({repeatable} OR NOT EXISTS (SELECT 1 FROM iran_payment_attempts
                            WHERE order_key = iran_payment_transactions.order_key
                            AND attempt_no = iran_payment_transactions.attempt_no AND operation = 'verify'
                            AND NOT ({allow_unsubmitted} AND outcome = 'rejected'
                              AND COALESCE(provider_code, '') = 'verification_not_dispatched')))"),
                    EventKind::VerificationStarted,
                )
            }
            _ => return Err(PaymentError::InvalidTransition),
        };
        if claim.update().await.map_err(database_error)? == 0 {
            tx.commit().await.map_err(database_error)?;
            return Ok(None);
        }
        let order = read_locked(&mut tx, key).await?;
        if operation == Operation::Verify {
            let expired = query!(tx, "UPDATE iran_payment_attempts SET outcome = 'unknown',
                provider_code = 'verification_lease_expired', finished_at = {now}
                WHERE order_key = {key} AND attempt_no = {order.attempt_no} AND operation = 'verify' AND outcome = 'started'")
                .update()
                .await
                .map_err(database_error)?;
            if expired != 0 {
                event(&mut tx, key, EventKind::AttemptExpired, order.state).await?;
            }
        }
        let operation_name = operation_name(operation);
        query!(tx, "INSERT INTO iran_payment_attempts (order_key, revision, operation, attempt_no, outcome)
            VALUES ({key}, {order.revision}, {operation_name}, {order.attempt_no}, 'started')")
        .statement()
        .await
        .map_err(database_error)?;
        event(&mut tx, key, kind, order.state).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(Some(order))
    }

    pub(crate) async fn finish(
        &self,
        order: &PaymentTransaction,
        completion: &Completion,
    ) -> Result<Option<PaymentTransaction>, PaymentError> {
        let key = order.order_key.as_str();
        if !order.state.permits(completion.state) {
            return Err(PaymentError::InvalidTransition);
        }
        let mut tx = self.begin().await?;
        let now = epoch(&mut tx).await?;
        let next_state = completion.state.as_str();
        let authority = completion.authority.as_ref().map(PaymentId::as_str);
        let redirect = completion.redirect.as_ref().map(Url::as_str);
        let reference = completion.reference.as_ref().map(ProviderReference::as_str);
        let current_state = order.state.as_str();
        let changed = query!(tx, "UPDATE iran_payment_transactions SET state = {next_state},
            authority = COALESCE({authority}, authority), redirect_url = COALESCE({redirect}, redirect_url),
            reference = COALESCE({reference}, reference), updated_at = {now}, verify_until = NULL
            WHERE order_key = {key} AND revision = {order.revision} AND state = {current_state}
            AND EXISTS (SELECT 1 FROM iran_payment_attempts
                WHERE order_key = {key} AND revision = {order.revision} AND outcome = 'started')")
            .update()
            .await
            .map_err(database_error)?;
        if changed == 0 {
            tx.commit().await.map_err(database_error)?;
            return Ok(None);
        }
        let outcome = completion.outcome.as_str();
        let provider_code = completion.provider_code.as_deref();
        query!(tx, "UPDATE iran_payment_attempts SET outcome = {outcome}, provider_code = {provider_code}, finished_at = {now}
            WHERE order_key = {key} AND revision = {order.revision}").statement().await.map_err(database_error)?;
        event(&mut tx, key, EventKind::AttemptFinished, completion.state).await?;
        let current = read_locked(&mut tx, key).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(Some(current))
    }

    pub(crate) async fn recover_authority(
        &self,
        order: &PaymentTransaction,
        authority: &PaymentId,
    ) -> Result<PaymentTransaction, PaymentError> {
        let mut tx = self.begin().await?;
        let result = Self::recover_authority_in(&mut tx, order, authority).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(result)
    }

    pub(super) async fn recover_authority_in(
        tx: &mut Transaction<'_>,
        order: &PaymentTransaction,
        authority: &PaymentId,
    ) -> Result<PaymentTransaction, PaymentError> {
        let key = order.order_key.as_str();
        let now = epoch(tx).await?;
        let authority_value = authority.as_str();
        let changed = query!(tx, "UPDATE iran_payment_transactions
            SET authority = {authority_value}, updated_at = {now}, revision = revision + 1 WHERE order_key = {key}
            AND attempt_no = {order.attempt_no} AND revision = {order.revision} AND state = 'unknown' AND authority IS NULL")
            .update()
            .await
            .map_err(database_error)?;
        if changed == 0 {
            return Err(PaymentError::InvalidTransition);
        }
        // Fence the original creator so a late reply cannot overwrite the recovered authority.
        query!(tx, "UPDATE iran_payment_attempts SET outcome = 'unknown',
            provider_code = 'authority_recovered', finished_at = {now}
            WHERE order_key = {key} AND revision = {order.revision} AND operation = 'create' AND outcome = 'started'")
        .update()
        .await
        .map_err(database_error)?;
        event(tx, key, EventKind::CreationRecovered, PaymentState::Unknown).await?;
        let order = read_locked(tx, key).await?;
        Ok(order)
    }

    pub(crate) async fn close(
        &self,
        order: &PaymentTransaction,
        state: PaymentState,
    ) -> Result<PaymentTransaction, PaymentError> {
        let key = order.order_key.as_str();
        if !matches!(state, PaymentState::Cancelled | PaymentState::Expired) {
            return Err(PaymentError::InvalidTransition);
        }
        let mut tx = self.begin().await?;
        let now = epoch(&mut tx).await?;
        let next_state = state.as_str();
        let changed = query!(
            tx,
            "UPDATE iran_payment_transactions SET state = {next_state}, updated_at = {now}
            WHERE order_key = {key} AND attempt_no = {order.attempt_no} AND state = 'created'"
        )
        .update()
        .await
        .map_err(database_error)?;
        if changed == 0 {
            return Err(PaymentError::InvalidTransition);
        }
        event(&mut tx, key, EventKind::Closed, state).await?;
        let order = read_locked(&mut tx, key).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(order)
    }

    pub(super) async fn latch_existing_settlement(
        &self,
        expected: &PaymentTransaction,
    ) -> Result<PaymentTransaction, PaymentError> {
        let mut tx = self.begin().await?;
        let key = expected.order_key.as_str();
        let current = lock_order(&mut tx, key).await?;
        if current.attempt_no != expected.attempt_no
            || current.gateway != expected.gateway
            || current.account_binding != expected.account_binding
        {
            return Err(PaymentError::InactiveCheckout);
        }
        Self::latch_settlement(&mut tx, &current, true).await?;
        let order = read_locked(&mut tx, key).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(order)
    }

    /// Once the same checkout needs settlement, keep that requirement even if
    /// another manager instance advertises a weaker configuration.
    pub(super) async fn latch_settlement(
        tx: &mut Transaction<'_>,
        order: &PaymentTransaction,
        required: bool,
    ) -> Result<(), PaymentError> {
        if required
            && !order.settlement_required
            && !order.fulfilled
            && matches!(
                order.state,
                PaymentState::Created
                    | PaymentState::Pending
                    | PaymentState::Unknown
                    | PaymentState::Verified
            )
        {
            let key = order.order_key.as_str();
            query!(tx, "UPDATE iran_payment_transactions SET settlement_required = 1 WHERE order_key = {key}")
                .update()
                .await
                .map_err(database_error)?;
        }
        Ok(())
    }

    pub(crate) async fn fulfill_once<F>(
        &self,
        key: &str,
        registry: &super::GatewayRegistry,
        work: F,
    ) -> Result<bool, PaymentError>
    where
        F: for<'a> FnOnce(&'a mut Transaction<'static>) -> super::FulfillmentFuture<'a> + Send,
    {
        let mut tx = self.begin().await?;
        let current = lock_order(&mut tx, key).await?;
        if current.fulfilled {
            tx.commit().await.map_err(database_error)?;
            return Ok(false);
        }
        let required = registry.get(&current.gateway).is_ok_and(|entry| {
            entry.account_binding == current.account_binding
                && entry.driver.operations().settlement_required
        });
        Self::latch_settlement(&mut tx, &current, required).await?;
        let now = epoch(&mut tx).await?;
        let changed = query!(
            tx,
            "UPDATE iran_payment_transactions SET fulfilled = 1, updated_at = {now}
            WHERE order_key = {key} AND fulfilled = 0
              AND (lifecycle_state = 'settled' OR
                (COALESCE(lifecycle_state,state) = 'verified' AND settlement_required = 0))"
        )
        .update()
        .await
        .map_err(database_error)?;
        if changed == 0 {
            // Commit any newly observed requirement so other instances see it.
            tx.commit().await.map_err(database_error)?;
            return Err(PaymentError::NotVerified);
        }
        if work(&mut tx).await.is_err() {
            tx.rollback().await.map_err(database_error)?;
            return Err(PaymentError::FulfillmentFailed);
        }
        let current = read_locked(&mut tx, key).await?;
        event(&mut tx, key, EventKind::Fulfilled, current.state).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(true)
    }

    pub(crate) async fn attempts(&self, key: &str) -> Result<Vec<PaymentAttempt>, PaymentError> {
        query!(
            self.0,
            "SELECT order_key, revision, operation, outcome, provider_code, started_at,
                finished_at, attempt_no, NULL AS operation_key, NULL AS amount_rial,
                NULL AS prior_state, NULL AS receipt_reference, NULL AS resolution_reference
                FROM iran_payment_attempts WHERE order_key = {key}
                UNION ALL SELECT order_key, revision, operation, outcome, provider_code, started_at,
                finished_at, attempt_no, operation_key, amount_rial, prior_state, receipt_reference,
                resolution_reference FROM iran_payment_financial_operations WHERE order_key = {key}
                ORDER BY revision"
        )
        .use_write_connection()
        .select()
        .await
        .map_err(database_error)?
        .into_iter()
        .map(read_attempt)
        .collect()
    }

    pub(crate) async fn events(&self, key: &str) -> Result<Vec<PaymentEvent>, PaymentError> {
        query!(
            self.0,
            "SELECT * FROM iran_payment_events WHERE order_key = {key} ORDER BY id"
        )
        .use_write_connection()
        .select()
        .await
        .map_err(database_error)?
        .into_iter()
        .map(|row| {
            Ok(PaymentEvent {
                id: row.try_get("id").map_err(storage)?,
                kind: EventKind::read(&row.try_get::<String>("kind").map_err(storage)?)?,
                state: PaymentState::read(&row.try_get::<String>("state").map_err(storage)?)?,
                created_at: row.try_get("created_at").map_err(storage)?,
                checkout_number: row.try_get("attempt_no").map_err(storage)?,
                operation_revision: row.try_get("revision").map_err(storage)?,
                evidence_reference: read_reference(&row, "evidence_reference")?,
            })
        })
        .collect()
    }
}

pub(super) async fn read_locked(
    tx: &mut Transaction<'_>,
    key: &str,
) -> Result<PaymentTransaction, PaymentError> {
    let row = query!(
        tx,
        "SELECT * FROM iran_payment_transactions WHERE order_key = {key}"
    )
    .select_one()
    .await
    .map_err(database_error)?
    .ok_or(PaymentError::NotFound)?;
    read_order(row)
}

pub(super) fn read_order(row: Row) -> Result<PaymentTransaction, PaymentError> {
    let amount: i64 = row.try_get("amount_rial").map_err(storage)?;
    let amount = u64::try_from(amount).map_err(storage)?;
    let authority = row
        .try_get::<Option<String>>("authority")
        .map_err(storage)?;
    let url = row
        .try_get::<Option<String>>("redirect_url")
        .map_err(storage)?;
    Ok(PaymentTransaction {
        order_key: row.try_get("order_key").map_err(storage)?,
        gateway: row.try_get("gateway").map_err(storage)?,
        amount: Rial::new(amount).map_err(storage)?,
        state: match row
            .try_get::<Option<String>>("lifecycle_state")
            .map_err(storage)?
        {
            Some(state) => PaymentState::read(&state)?,
            None => PaymentState::read(&row.try_get::<String>("state").map_err(storage)?)?,
        },
        authority: authority
            .as_deref()
            .map(PaymentId::parse)
            .transpose()
            .map_err(storage)?,
        redirect_url: url
            .as_deref()
            .map(Url::parse)
            .transpose()
            .map_err(storage)?,
        reference: read_reference(&row, "reference")?,
        fulfilled: row.try_get::<i64>("fulfilled").map_err(storage)? == 1,
        created_at: row.try_get("created_at").map_err(storage)?,
        updated_at: row.try_get("updated_at").map_err(storage)?,
        account_binding: row.try_get("account_binding").map_err(storage)?,
        intent_digest: row.try_get("intent_digest").map_err(storage)?,
        revision: row.try_get("revision").map_err(storage)?,
        attempt_no: row.try_get("attempt_no").map_err(storage)?,
        attempt_key: row.try_get("attempt_key").map_err(storage)?,
        refunded_rial: u64::try_from(row.try_get::<i64>("refunded_rial").map_err(storage)?)
            .map_err(storage)?,
        settlement_required: row.try_get::<i64>("settlement_required").map_err(storage)? == 1,
    })
}

pub(super) fn read_reference(
    row: &Row,
    column: &str,
) -> Result<Option<ProviderReference>, PaymentError> {
    row.try_get::<Option<String>>(column)
        .map_err(storage)?
        .map(ProviderReference::new)
        .transpose()
        .map_err(storage)
}

pub(super) async fn event(
    tx: &mut Transaction<'_>,
    key: &str,
    kind: EventKind,
    state: PaymentState,
) -> Result<(), PaymentError> {
    let event_kind = kind.as_str();
    let next_state = state.as_str();
    query!(tx, "INSERT INTO iran_payment_events (order_key, kind, state, attempt_no, revision)
        SELECT order_key, {event_kind}, {next_state}, attempt_no, revision FROM iran_payment_transactions WHERE order_key = {key}")
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

pub(crate) fn storage<E>(_: E) -> PaymentError {
    PaymentError::Storage
}

pub(super) const fn operation_name(operation: Operation) -> &'static str {
    match operation {
        Operation::Create => "create",
        Operation::Verify => "verify",
        Operation::Inquiry => "inquiry",
        Operation::Settle => "settle",
        Operation::Reverse => "reverse",
        Operation::Refund => "refund",
        Operation::Cancel => "cancel",
    }
}

pub(super) fn read_attempt(row: Row) -> Result<PaymentAttempt, PaymentError> {
    Ok(PaymentAttempt {
        revision: row.try_get("revision").map_err(storage)?,
        operation: match row
            .try_get::<String>("operation")
            .map_err(storage)?
            .as_str()
        {
            "create" => Operation::Create,
            "verify" => Operation::Verify,
            "settle" => Operation::Settle,
            "reverse" => Operation::Reverse,
            "refund" => Operation::Refund,
            "cancel" => Operation::Cancel,
            _ => return Err(PaymentError::Storage),
        },
        outcome: AttemptOutcome::read(&row.try_get::<String>("outcome").map_err(storage)?)?,
        provider_code: read_reference(&row, "provider_code")?,
        started_at: row.try_get("started_at").map_err(storage)?,
        finished_at: row.try_get("finished_at").map_err(storage)?,
        checkout_number: row.try_get("attempt_no").map_err(storage)?,
        operation_key: row.try_get("operation_key").map_err(storage)?,
        refund_amount: row
            .try_get::<Option<i64>>("amount_rial")
            .map_err(storage)?
            .map(|amount| Rial::new(u64::try_from(amount).map_err(storage)?).map_err(storage))
            .transpose()?,
        receipt_reference: read_reference(&row, "receipt_reference")?,
        resolution_reference: read_reference(&row, "resolution_reference")?,
        state_before_operation: row
            .try_get::<Option<String>>("prior_state")
            .map_err(storage)?
            .as_deref()
            .map(PaymentState::read)
            .transpose()?,
    })
}
