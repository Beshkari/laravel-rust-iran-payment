use super::checkout::financial_pending;
use super::database::{database_error, epoch, lock_order};
use super::lifecycle::{require_operation, trusted_request, validate_key};
use super::persistence::{Store, event, operation_name, read_attempt, storage};
use super::{
    AttemptOutcome, EventKind, PaymentAttempt, PaymentError, PaymentManager, PaymentTransaction,
};
use crate::driver::DriverOutcome;
use crate::{
    DriverError, FinancialRequest, GatewayOperations, InquiryReceipt, Operation, OperationReceipt,
    PaymentState, ProviderReference, RefundPayment, Rial, TransactionRequest,
};
use laravel::db::{Transaction, query};
use sha2::{Digest, Sha256};

/// An operator's decision based on authoritative final evidence for this exact
/// operation, after ensuring the original sender cannot still submit it.
#[derive(Clone, Debug)]
pub enum OperationResolution {
    Applied {
        evidence: ProviderReference,
        receipt: OperationReceipt,
    },
    NotApplied {
        evidence: ProviderReference,
    },
}

#[derive(Clone, Copy)]
struct Command<'a> {
    operation: Operation,
    key: &'a str,
    refund: Option<Rial>,
}

enum Claim {
    Dispatch(PaymentAttempt, TransactionRequest),
    Replay(PaymentAttempt),
}

impl PaymentManager {
    /// Reads the provider's observation without changing the order or authorizing fulfillment.
    pub async fn inquiry(&self, order_key: &str) -> Result<InquiryReceipt, PaymentError> {
        validate_key(order_key)?;
        let order = self.store.read_for_inquiry(order_key).await?;
        let entry = self.gateway_for(&order)?;
        require_operation(entry, Operation::Inquiry)?;
        Ok(entry
            .driver
            .inquiry(&transaction_request(
                &order,
                entry.driver.uses_managed_order_id(),
            )?)
            .await?)
    }

    pub async fn settle(
        &self,
        order_key: &str,
        operation_key: &str,
    ) -> Result<PaymentAttempt, PaymentError> {
        self.run_financial(
            order_key,
            Command {
                operation: Operation::Settle,
                key: operation_key,
                refund: None,
            },
        )
        .await
    }

    pub async fn reverse(
        &self,
        order_key: &str,
        operation_key: &str,
    ) -> Result<PaymentAttempt, PaymentError> {
        self.run_financial(
            order_key,
            Command {
                operation: Operation::Reverse,
                key: operation_key,
                refund: None,
            },
        )
        .await
    }

    pub async fn refund(
        &self,
        order_key: &str,
        operation_key: &str,
        amount: Rial,
    ) -> Result<PaymentAttempt, PaymentError> {
        self.run_financial(
            order_key,
            Command {
                operation: Operation::Refund,
                key: operation_key,
                refund: Some(amount),
            },
        )
        .await
    }

    /// Requests cancellation at the provider. A successful response must guarantee
    /// that this authority cannot be paid or collected later.
    pub async fn cancel_payment(
        &self,
        order_key: &str,
        operation_key: &str,
    ) -> Result<PaymentAttempt, PaymentError> {
        self.run_financial(
            order_key,
            Command {
                operation: Operation::Cancel,
                key: operation_key,
                refund: None,
            },
        )
        .await
    }

    /// Resolves an interrupted or ambiguous operation without sending it again.
    /// Restrict this method to operators and authenticate the evidence separately.
    pub async fn resolve_operation(
        &self,
        order_key: &str,
        revision: i64,
        resolution: OperationResolution,
    ) -> Result<PaymentAttempt, PaymentError> {
        let order = self.required(order_key).await?;
        self.gateway_for(&order)?;
        let completion = match resolution {
            OperationResolution::Applied { evidence, receipt } => Completion {
                outcome: AttemptOutcome::Succeeded,
                reference: receipt.reference,
                resolution: Some(evidence),
                provider_code: None,
            },
            OperationResolution::NotApplied { evidence } => Completion {
                outcome: AttemptOutcome::Rejected,
                reference: None,
                resolution: Some(evidence),
                provider_code: None,
            },
        };
        self.store
            .finish_financial(order_key, revision, &completion)
            .await
    }

    async fn run_financial(
        &self,
        order_key: &str,
        command: Command<'_>,
    ) -> Result<PaymentAttempt, PaymentError> {
        validate_key(command.key).map_err(|_| PaymentError::InvalidOperationKey)?;
        let order = self.required(order_key).await?;
        let entry = self.gateway_for(&order)?;
        let capabilities = require_operation(entry, command.operation)?;
        let claim = self
            .store
            .claim_financial(
                &order,
                command,
                capabilities,
                entry.driver.uses_managed_order_id(),
            )
            .await?;
        let (attempt, transaction) = match claim {
            Claim::Replay(attempt) => return Ok(attempt),
            Claim::Dispatch(attempt, transaction) => (attempt, transaction),
        };
        let request = FinancialRequest {
            transaction,
            operation_key: provider_operation_key(&order, command),
        };
        let result = match (command.operation, command.refund) {
            (Operation::Settle, _) => entry.driver.settle(&request).await,
            (Operation::Reverse, _) => entry.driver.reverse(&request).await,
            (Operation::Cancel, _) => entry.driver.cancel(&request).await,
            (Operation::Refund, Some(amount)) => {
                entry
                    .driver
                    .refund(&RefundPayment {
                        payment: request,
                        amount,
                    })
                    .await
            }
            _ => unreachable!("command is constructed by operation-specific manager methods"),
        };
        let completion = Completion::from_result(&result, command.operation);
        let record = self
            .store
            .finish_financial(order_key, attempt.revision, &completion)
            .await?;
        result.map(|_| record).map_err(PaymentError::Gateway)
    }
}

fn provider_operation_key(order: &PaymentTransaction, command: Command<'_>) -> String {
    let mut digest = Sha256::new();
    digest.update(order.attempt_no.to_be_bytes());
    for part in [
        order.account_binding.as_str(),
        order.order_key.as_str(),
        operation_name(command.operation),
        command.key,
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    use std::fmt::Write;
    let mut encoded = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(encoded, "{byte:02x}").expect("writing to a String is infallible");
    }
    encoded
}

fn transaction_request(
    order: &PaymentTransaction,
    managed: bool,
) -> Result<TransactionRequest, PaymentError> {
    Ok(TransactionRequest {
        payment: trusted_request(order, managed)?,
        reference: order.reference.clone(),
    })
}

struct Completion {
    outcome: AttemptOutcome,
    reference: Option<ProviderReference>,
    resolution: Option<ProviderReference>,
    provider_code: Option<String>,
}

impl Completion {
    fn from_result(result: &Result<OperationReceipt, DriverError>, operation: Operation) -> Self {
        match result {
            Ok(receipt) => Self {
                outcome: AttemptOutcome::Succeeded,
                reference: receipt.reference.clone(),
                resolution: None,
                provider_code: None,
            },
            Err(error) => Self {
                outcome: match (error, error.outcome()) {
                    (
                        DriverError::Core(crate::GatewayError::Rejected {
                            operation: other, ..
                        }),
                        _,
                    ) if *other != operation => AttemptOutcome::Unknown,
                    (_, DriverOutcome::Rejected) | (DriverError::Unsupported(_), _) => {
                        AttemptOutcome::Rejected
                    }
                    _ => AttemptOutcome::Unknown,
                },
                reference: None,
                resolution: None,
                provider_code: error.journal_code(),
            },
        }
    }
}

impl Store {
    async fn claim_financial(
        &self,
        expected: &PaymentTransaction,
        command: Command<'_>,
        capabilities: GatewayOperations,
        managed: bool,
    ) -> Result<Claim, PaymentError> {
        let key = expected.order_key.as_str();
        let mut tx = self.begin().await?;
        let current = lock_order(&mut tx, key).await?;
        if expected.attempt_no != current.attempt_no {
            return Err(PaymentError::InactiveCheckout);
        }
        let operation = operation_name(command.operation);
        let existing = query!(
            tx,
            "SELECT * FROM iran_payment_financial_operations
            WHERE order_key = {key} AND operation = {operation} AND operation_key = {command.key}"
        )
        .select_one()
        .await
        .map_err(database_error)?
        .map(read_attempt)
        .transpose()?;
        if let Some(record) = existing {
            if record.refund_amount != command.refund
                || record.checkout_number != current.attempt_no
            {
                return Err(PaymentError::IdempotencyConflict);
            }
            tx.commit().await.map_err(database_error)?;
            return Ok(Claim::Replay(record));
        }
        if financial_pending(&mut tx, &current).await?
            || verification_pending(&mut tx, &current).await?
        {
            return Err(PaymentError::OperationPending);
        }
        check_financial(&current, command, capabilities)?;
        let request = transaction_request(&current, managed)?;
        let revision = current.revision + 1;
        let now = epoch(&mut tx).await?;
        query!(tx, "UPDATE iran_payment_transactions SET lifecycle_state = 'unknown', revision = {revision},
            updated_at = {now} WHERE order_key = {key}")
        .update()
        .await
        .map_err(database_error)?;
        let refund = command
            .refund
            .map(|amount| i64::try_from(amount.get()))
            .transpose()
            .map_err(|_| PaymentError::AmountOutOfRange)?;
        let operation = operation_name(command.operation);
        let prior_state = current.state.as_str();
        query!(tx, "INSERT INTO iran_payment_financial_operations (order_key, revision, operation,
            outcome, attempt_no, operation_key, amount_rial, prior_state)
            VALUES ({key}, {revision}, {operation}, 'started', {current.attempt_no}, {command.key}, {refund}, {prior_state})")
        .statement()
        .await
        .map_err(database_error)?;
        event(
            &mut tx,
            key,
            EventKind::OperationStarted,
            PaymentState::Unknown,
        )
        .await?;
        let attempt = load_attempt(&mut tx, key, revision).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(Claim::Dispatch(attempt, request))
    }

    async fn finish_financial(
        &self,
        key: &str,
        revision: i64,
        result: &Completion,
    ) -> Result<PaymentAttempt, PaymentError> {
        let mut tx = self.begin().await?;
        let result = Self::finish_financial_in(&mut tx, key, revision, result).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(result)
    }

    pub(super) async fn resolve_financial_in(
        tx: &mut Transaction<'_>,
        key: &str,
        revision: i64,
        resolution: OperationResolution,
    ) -> Result<PaymentAttempt, PaymentError> {
        let completion = match resolution {
            OperationResolution::Applied { evidence, receipt } => Completion {
                outcome: AttemptOutcome::Succeeded,
                reference: receipt.reference,
                resolution: Some(evidence),
                provider_code: None,
            },
            OperationResolution::NotApplied { evidence } => Completion {
                outcome: AttemptOutcome::Rejected,
                reference: None,
                resolution: Some(evidence),
                provider_code: None,
            },
        };
        Self::finish_financial_in(tx, key, revision, &completion).await
    }

    async fn finish_financial_in(
        tx: &mut Transaction<'_>,
        key: &str,
        revision: i64,
        result: &Completion,
    ) -> Result<PaymentAttempt, PaymentError> {
        let order = lock_order(tx, key).await?;
        let attempt = load_attempt(tx, key, revision).await?;
        if order.revision != revision
            || order.attempt_no != attempt.checkout_number
            || order.state != PaymentState::Unknown
            || attempt.operation_key.is_none()
            || !(attempt.outcome == AttemptOutcome::Started
                || (attempt.outcome == AttemptOutcome::Unknown && result.resolution.is_some()))
        {
            return Err(PaymentError::InvalidTransition);
        }
        let (next, refunded) = financial_result(&order, &attempt, result.outcome)?;
        let now = epoch(tx).await?;
        let next_state = next.as_str();
        let refunded_rial = i64::try_from(refunded).map_err(storage)?;
        query!(tx, "UPDATE iran_payment_transactions SET lifecycle_state = NULLIF({next_state}, state), refunded_rial = {refunded_rial},
            updated_at = {now} WHERE order_key = {key}")
        .update()
        .await
        .map_err(database_error)?;
        let outcome = result.outcome.as_str();
        let provider_code = result.provider_code.as_deref();
        let reference = result.reference.as_ref().map(ProviderReference::as_str);
        let resolution = result.resolution.as_ref().map(ProviderReference::as_str);
        query!(tx, "UPDATE iran_payment_financial_operations SET outcome = {outcome},
            provider_code = COALESCE({provider_code}, provider_code), receipt_reference = {reference},
            resolution_reference = {resolution}, finished_at = {now} WHERE order_key = {key} AND revision = {revision}").update().await.map_err(database_error)?;
        let kind = if result.resolution.is_some() {
            EventKind::OperationResolved
        } else {
            EventKind::OperationFinished
        };
        event(tx, key, kind, next).await?;
        let attempt = load_attempt(tx, key, revision).await?;
        Ok(attempt)
    }
}

async fn verification_pending(
    tx: &mut Transaction<'_>,
    order: &PaymentTransaction,
) -> Result<bool, PaymentError> {
    let key = order.order_key.as_str();
    Ok(query!(tx, "SELECT 1 FROM iran_payment_attempts WHERE order_key = {key} AND attempt_no = {order.attempt_no}
        AND operation = 'verify' AND outcome = 'started' LIMIT 1")
        .select_one()
        .await
        .map_err(database_error)?
        .is_some())
}

async fn load_attempt(
    tx: &mut Transaction<'_>,
    key: &str,
    revision: i64,
) -> Result<PaymentAttempt, PaymentError> {
    query!(tx, "SELECT * FROM iran_payment_financial_operations WHERE order_key = {key} AND revision = {revision}")
        .select_one()
        .await
        .map_err(database_error)?
        .map(read_attempt)
        .transpose()?
        .ok_or(PaymentError::NotFound)
}

fn check_financial(
    order: &PaymentTransaction,
    command: Command<'_>,
    capabilities: GatewayOperations,
) -> Result<(), PaymentError> {
    use PaymentState::*;
    let valid = match command.operation {
        Operation::Settle => order.state == Verified,
        Operation::Reverse => matches!(order.state, Verified | Settled),
        Operation::Cancel => order.state == Pending,
        Operation::Refund => {
            matches!(order.state, Settled | PartiallyRefunded)
                || (order.state == Verified
                    && !order.settlement_required
                    && !capabilities.settlement_required)
        }
        _ => false,
    };
    if !valid {
        return Err(PaymentError::InvalidTransition);
    }
    if let Some(amount) = command.refund {
        let available = order.amount.get() - order.refunded_rial;
        if amount.get() > available {
            return Err(PaymentError::RefundExceedsAvailable);
        }
        if amount != order.amount && !capabilities.partial_refunds {
            return Err(PaymentError::PartialRefundUnsupported);
        }
    }
    Ok(())
}

fn financial_result(
    order: &PaymentTransaction,
    attempt: &PaymentAttempt,
    outcome: AttemptOutcome,
) -> Result<(PaymentState, u64), PaymentError> {
    use PaymentState::*;
    let mut total = order.refunded_rial;
    let original = attempt
        .state_before_operation
        .ok_or(PaymentError::Storage)?;
    let next = match outcome {
        AttemptOutcome::Rejected => original,
        AttemptOutcome::Unknown => Unknown,
        AttemptOutcome::Succeeded => match attempt.operation {
            Operation::Settle => Settled,
            Operation::Reverse => Reversed,
            Operation::Cancel => Cancelled,
            Operation::Refund => {
                let amount = attempt.refund_amount.ok_or(PaymentError::Storage)?;
                total = total
                    .checked_add(amount.get())
                    .filter(|sum| *sum <= order.amount.get())
                    .ok_or(PaymentError::RefundExceedsAvailable)?;
                if total == order.amount.get() {
                    Refunded
                } else {
                    PartiallyRefunded
                }
            }
            _ => return Err(PaymentError::InvalidTransition),
        },
        _ => return Err(PaymentError::InvalidTransition),
    };
    if !order.state.permits(next)
        || (outcome == AttemptOutcome::Succeeded && !original.permits(next))
    {
        return Err(PaymentError::InvalidTransition);
    }
    Ok((next, total))
}
