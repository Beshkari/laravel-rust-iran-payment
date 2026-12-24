use super::database::{database_error, epoch, lock_order};
use super::gateway::Entry;
use super::persistence::{Store, event, read_locked, read_order, read_reference, storage};
use super::{EventKind, PaymentError, PaymentState, PaymentTransaction};
use crate::{PaymentId, ProviderReference, Rial};
use laravel::db::{Transaction, query};
use std::fmt;
use url::Url;

/// The application-owned order and its immutable payment amount.
#[derive(Clone)]
pub struct PaymentIntent {
    pub order_key: String,
    pub original_amount: Rial,
    pub active_checkout_number: i64,
    pub fulfilled: bool,
    pub created_at: i64,
}

impl From<PaymentTransaction> for PaymentIntent {
    fn from(order: PaymentTransaction) -> Self {
        Self {
            order_key: order.order_key,
            original_amount: order.amount,
            active_checkout_number: order.attempt_no,
            fulfilled: order.fulfilled,
            created_at: order.created_at,
        }
    }
}

/// One attempt to pay an intent, including closed attempts and their original account.
#[derive(Clone)]
pub struct CheckoutAttempt {
    pub number: i64,
    pub key: String,
    pub gateway: String,
    pub account_binding: String,
    pub state: PaymentState,
    pub transaction: Option<GatewayTransaction>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Provider identity, assigned authority and amounts associated with a checkout.
#[derive(Clone)]
pub struct GatewayTransaction {
    pub account_binding: String,
    pub authority: PaymentId,
    pub verification_reference: Option<ProviderReference>,
    pub redirect_url: Option<Url>,
    pub original_amount: Rial,
    pub refunded_rial: u64,
}

impl fmt::Debug for CheckoutAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckoutAttempt")
            .field("number", &self.number)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Store {
    pub(super) async fn by_authority(
        &self,
        gateway: &str,
        binding: &str,
        authority: &PaymentId,
    ) -> Result<PaymentTransaction, PaymentError> {
        let authority_value = authority.as_str();
        query!(self.0, "SELECT * FROM iran_payment_transactions
            WHERE gateway = {gateway} AND account_binding = {binding} AND authority = {authority_value}")
            .use_write_connection()
            .select_one()
            .await
            .map_err(database_error)?
            .map(read_order)
            .transpose()?
            .ok_or(PaymentError::NotFound)
    }

    pub(super) async fn checkouts(
        &self,
        order: &PaymentTransaction,
    ) -> Result<Vec<CheckoutAttempt>, PaymentError> {
        let key = order.order_key.as_str();
        query!(
            self.0,
            "SELECT * FROM iran_payment_checkouts WHERE order_key = {key} ORDER BY attempt_no"
        )
        .use_write_connection()
        .select()
        .await
        .map_err(database_error)?
        .into_iter()
        .map(|row| {
            let authority = row
                .try_get::<Option<String>>("authority")
                .map_err(storage)?;
            let account_binding = row.try_get::<String>("account_binding").map_err(storage)?;
            let transaction = authority
                .map(|authority| -> Result<_, PaymentError> {
                    let redirect = row
                        .try_get::<Option<String>>("redirect_url")
                        .map_err(storage)?;
                    Ok(GatewayTransaction {
                        account_binding: account_binding.clone(),
                        authority: PaymentId::parse(&authority).map_err(storage)?,
                        verification_reference: read_reference(&row, "reference")?,
                        redirect_url: redirect
                            .as_deref()
                            .map(Url::parse)
                            .transpose()
                            .map_err(storage)?,
                        original_amount: order.amount,
                        refunded_rial: u64::try_from(
                            row.try_get::<i64>("refunded_rial").map_err(storage)?,
                        )
                        .map_err(storage)?,
                    })
                })
                .transpose()?;
            Ok(CheckoutAttempt {
                number: row.try_get("attempt_no").map_err(storage)?,
                key: row.try_get("attempt_key").map_err(storage)?,
                gateway: row.try_get("gateway").map_err(storage)?,
                account_binding,
                state: PaymentState::read(&row.try_get::<String>("state").map_err(storage)?)?,
                transaction,
                created_at: row.try_get("created_at").map_err(storage)?,
                updated_at: row.try_get("updated_at").map_err(storage)?,
            })
        })
        .collect()
    }

    pub(super) async fn reserve_checkout(
        &self,
        expected: &PaymentTransaction,
        key: &str,
        gateway: &str,
        entry: &Entry,
    ) -> Result<PaymentTransaction, PaymentError> {
        let order_key = expected.order_key.as_str();
        let mut tx = self.begin().await?;
        let current = lock_order(&mut tx, order_key).await?;
        if current.attempt_key == key {
            if current.gateway != gateway {
                return Err(PaymentError::IdempotencyConflict);
            }
            tx.commit().await.map_err(database_error)?;
            return Ok(current);
        }
        let previously_used = query!(
            tx,
            "SELECT attempt_no FROM iran_payment_checkouts
            WHERE order_key = {order_key} AND attempt_key = {key}"
        )
        .select_one()
        .await
        .map_err(database_error)?
        .is_some();
        if previously_used {
            return Err(PaymentError::InactiveCheckout);
        }
        if current.attempt_no != expected.attempt_no
            || !current.state.allows_new_attempt()
            || current.fulfilled
        {
            return Err(PaymentError::InvalidTransition);
        }
        let now = epoch(&mut tx).await?;
        let account_binding = entry.account_binding.as_str();
        let needs_settlement = i64::from(entry.driver.operations().settlement_required);
        query!(tx, "UPDATE iran_payment_transactions SET gateway = {gateway}, account_binding = {account_binding},
            settlement_required = {needs_settlement}, state = 'created', lifecycle_state = NULL, authority = NULL, redirect_url = NULL,
            reference = NULL, revision = revision + 1, verify_until = NULL, updated_at = {now},
            attempt_no = attempt_no + 1, attempt_key = {key}, attempt_created_at = {now},
            refunded_rial = 0 WHERE order_key = {order_key}").update().await.map_err(database_error)?;
        event(
            &mut tx,
            order_key,
            EventKind::CheckoutStarted,
            PaymentState::Created,
        )
        .await?;
        let order = read_locked(&mut tx, order_key).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(order)
    }

    pub(super) async fn confirm_closed(
        &self,
        expected: &PaymentTransaction,
        checkout_number: i64,
        state: PaymentState,
        evidence: &ProviderReference,
    ) -> Result<PaymentTransaction, PaymentError> {
        let mut tx = self.begin().await?;
        let result =
            Self::confirm_closed_in(&mut tx, expected, checkout_number, state, evidence).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(result)
    }

    pub(super) async fn confirm_closed_in(
        tx: &mut Transaction<'_>,
        expected: &PaymentTransaction,
        checkout_number: i64,
        state: PaymentState,
        evidence: &ProviderReference,
    ) -> Result<PaymentTransaction, PaymentError> {
        let key = expected.order_key.as_str();
        let order = lock_order(tx, key).await?;
        if order.attempt_no != checkout_number
            || order.revision != expected.revision
            || !state.allows_new_attempt()
            || !order.state.permits(state)
            || order.fulfilled
            || financial_pending(tx, &order).await?
        {
            return Err(PaymentError::InvalidTransition);
        }
        let now = epoch(tx).await?;
        let next_state = state.as_str();
        query!(tx, "UPDATE iran_payment_transactions SET state = {next_state}, lifecycle_state = NULL, revision = revision + 1,
            verify_until = NULL, updated_at = {now} WHERE order_key = {key}")
        .update()
        .await
        .map_err(database_error)?;
        query!(
            tx,
            "UPDATE iran_payment_attempts SET outcome = 'unknown',
            provider_code = 'checkout_closed', finished_at = {now}
            WHERE order_key = {key} AND attempt_no = {checkout_number} AND outcome = 'started'"
        )
        .update()
        .await
        .map_err(database_error)?;
        let event_kind = EventKind::ClosureConfirmed.as_str();
        let evidence_reference = evidence.as_str();
        query!(
            tx,
            "INSERT INTO iran_payment_events
            (order_key, kind, state, attempt_no, revision, evidence_reference)
            SELECT order_key, {event_kind}, state, attempt_no, revision, {evidence_reference}
            FROM iran_payment_transactions WHERE order_key = {key}"
        )
        .statement()
        .await
        .map_err(database_error)?;
        let current = read_locked(tx, key).await?;
        Ok(current)
    }
}

pub(super) async fn financial_pending(
    tx: &mut Transaction<'_>,
    order: &PaymentTransaction,
) -> Result<bool, PaymentError> {
    let key = order.order_key.as_str();
    Ok(query!(tx, "SELECT 1 FROM iran_payment_financial_operations WHERE order_key = {key} AND attempt_no = {order.attempt_no}
        AND outcome IN ('started','unknown') LIMIT 1")
        .select_one()
        .await
        .map_err(database_error)?
        .is_some())
}
