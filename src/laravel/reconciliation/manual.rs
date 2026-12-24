use super::*;
use crate::OperationReceipt;

pub enum ReviewDecision {
    RecoverAuthority(PaymentId),
    ConfirmClosed(PaymentState),
    /// Authenticated provider evidence of a completed verification, with the original amount.
    ConfirmVerified {
        authority: PaymentId,
        amount: Rial,
        reference: ProviderReference,
    },
    FinancialApplied(OperationReceipt),
    FinancialNotApplied,
    /// Acknowledge a checkout or operation already resolved through an existing lifecycle API.
    Acknowledge,
}

#[derive(Clone, Debug)]
pub struct ReviewResolution {
    pub operator: ProviderReference,
    pub evidence: ProviderReference,
    pub decision: String,
    pub resolved_at: i64,
}

impl Reconciler {
    /// Caller must authorize the operator, authenticate provider evidence and ensure the
    /// original sender cannot still submit an operation. Action and audit commit together.
    pub async fn resolve_review(
        &self,
        review: &Job,
        operator: &ProviderReference,
        evidence: &ProviderReference,
        decision: ReviewDecision,
    ) -> Result<ReviewResolution, PaymentError> {
        let key = &review.key;
        let mut tx = self.manager.store.begin().await?;
        let order = lock_order(&mut tx, &key.order_key).await?;
        let now = epoch(&mut tx).await?;
        let kind = key.kind.as_str();
        let claimed = query!(
            tx,
            "UPDATE iran_payment_reconciliation_jobs SET fence=fence+1
            WHERE order_key={key.order_key} AND checkout_no={key.checkout_number} AND kind={kind}
            AND target_revision={key.target_revision} AND status='review' AND fence={review.fence}"
        )
        .update()
        .await
        .map_err(database_error)?;
        if claimed == 0 {
            return Err(PaymentError::StaleReconciliation);
        }
        if !matches!(decision, ReviewDecision::Acknowledge) {
            let persisted = super::jobs::load(&mut tx, key).await?;
            if order.attempt_no != key.checkout_number
                || persisted.review_revision != review.review_revision
                || Some(order.revision) != persisted.review_revision
            {
                return Err(PaymentError::StaleReconciliation);
            }
            self.manager.gateway_for(&order)?;
            if key.kind == JobKind::Create
                && (order.revision != key.target_revision || order.authority.is_some())
            {
                return Err(PaymentError::StaleReconciliation);
            }
        }
        let decision_name = match decision {
            ReviewDecision::RecoverAuthority(authority) if key.kind == JobKind::Create => {
                Store::recover_authority_in(&mut tx, &order, &authority).await?;
                "authority_recovered"
            }
            ReviewDecision::ConfirmClosed(state) if key.kind != JobKind::Financial => {
                Store::confirm_closed_in(&mut tx, &order, key.checkout_number, state, evidence)
                    .await?;
                "closed"
            }
            ReviewDecision::ConfirmVerified {
                authority,
                amount,
                reference,
            } if key.kind == JobKind::Verify => {
                if order.authority.as_ref() != Some(&authority)
                    || order.amount != amount
                    || !matches!(order.state, PaymentState::Pending | PaymentState::Unknown)
                    || super::super::checkout::financial_pending(&mut tx, &order).await?
                {
                    return Err(PaymentError::InvalidTransition);
                }
                let entry = self.manager.gateway_for(&order)?;
                Store::latch_settlement(
                    &mut tx,
                    &order,
                    entry.driver.operations().settlement_required,
                )
                .await?;
                let revision = order.revision + 1;
                let reference = reference.as_str();
                query!(tx,"UPDATE iran_payment_transactions SET state='verified',lifecycle_state=NULL,reference={reference},
                    revision={revision},verify_until=NULL,updated_at={now} WHERE order_key={key.order_key}")
                    .update().await.map_err(database_error)?;
                query!(tx,"UPDATE iran_payment_attempts SET outcome='unknown',finished_at={now}
                    WHERE order_key={key.order_key} AND attempt_no={key.checkout_number} AND operation='verify' AND outcome='started'")
                    .update().await.map_err(database_error)?;
                query!(tx,"INSERT INTO iran_payment_attempts(order_key,revision,operation,outcome,attempt_no,finished_at,provider_code)
                    VALUES ({key.order_key},{revision},'verify','succeeded',{key.checkout_number},{now},'operator_confirmed')")
                    .statement().await.map_err(database_error)?;
                event(
                    &mut tx,
                    &key.order_key,
                    EventKind::AttemptFinished,
                    PaymentState::Verified,
                )
                .await?;
                "verified"
            }
            ReviewDecision::FinancialApplied(receipt) if key.kind == JobKind::Financial => {
                Store::resolve_financial_in(
                    &mut tx,
                    &key.order_key,
                    key.target_revision,
                    OperationResolution::Applied {
                        evidence: evidence.clone(),
                        receipt,
                    },
                )
                .await?;
                "financial_applied"
            }
            ReviewDecision::FinancialNotApplied if key.kind == JobKind::Financial => {
                Store::resolve_financial_in(
                    &mut tx,
                    &key.order_key,
                    key.target_revision,
                    OperationResolution::NotApplied {
                        evidence: evidence.clone(),
                    },
                )
                .await?;
                "financial_not_applied"
            }
            ReviewDecision::Acknowledge => {
                if order.attempt_no == key.checkout_number {
                    let unresolved = match key.kind {
                        JobKind::Create => order.state==PaymentState::Unknown && order.authority.is_none(),
                        JobKind::Verify => matches!(order.state,PaymentState::Pending|PaymentState::Unknown),
                        JobKind::Financial => query!(tx,"SELECT 1 FROM iran_payment_financial_operations
                            WHERE order_key={key.order_key} AND revision={key.target_revision} AND outcome IN ('started','unknown')")
                            .select_one().await.map_err(database_error)?.is_some(),
                    };
                    if unresolved {
                        return Err(PaymentError::InvalidTransition);
                    }
                }
                "acknowledged"
            }
            _ => return Err(PaymentError::InvalidTransition),
        };
        let operator_identity = operator.as_str();
        let evidence_reference = evidence.as_str();
        query!(tx,"INSERT INTO iran_payment_reconciliation_resolutions(order_key,checkout_no,kind,target_revision,
            operator_identity,evidence_reference,decision,resolved_at)
            VALUES ({key.order_key},{key.checkout_number},{kind},{key.target_revision},{operator_identity},{evidence_reference},{decision_name},{now})")
            .statement().await.map_err(database_error)?;
        query!(tx,"UPDATE iran_payment_reconciliation_jobs SET status='completed',reason='operator_resolved',updated_at={now}
            WHERE order_key={key.order_key} AND checkout_no={key.checkout_number} AND kind={kind} AND target_revision={key.target_revision}")
            .update().await.map_err(database_error)?;
        tx.commit().await.map_err(database_error)?;
        Ok(ReviewResolution {
            operator: operator.clone(),
            evidence: evidence.clone(),
            decision: decision_name.to_owned(),
            resolved_at: now,
        })
    }

    pub async fn resolution(&self, key: &JobKey) -> Result<Option<ReviewResolution>, PaymentError> {
        validate_key(&key.order_key)?;
        let kind = key.kind.as_str();
        query!(self.manager.store.0,"SELECT * FROM iran_payment_reconciliation_resolutions WHERE order_key={key.order_key}
            AND checkout_no={key.checkout_number} AND kind={kind} AND target_revision={key.target_revision}")
            .use_write_connection().select_one().await.map_err(database_error)?.map(|row| Ok(ReviewResolution {
                operator:ProviderReference::new(row.try_get::<String>("operator_identity").map_err(storage)?).map_err(storage)?,
                evidence:ProviderReference::new(row.try_get::<String>("evidence_reference").map_err(storage)?).map_err(storage)?,
                decision:row.try_get("decision").map_err(storage)?,resolved_at:row.try_get("resolved_at").map_err(storage)?,
            })).transpose()
    }
}
