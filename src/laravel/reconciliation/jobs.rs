use super::*;
use std::hash::{Hash, Hasher};

impl Reconciler {
    async fn clock(&self) -> Result<i64, PaymentError> {
        let mut tx = self.manager.store.begin().await?;
        let now = epoch(&mut tx).await?;
        tx.commit().await.map_err(database_error)?;
        Ok(now)
    }

    pub(super) async fn discover(&self) -> Result<u64, PaymentError> {
        let mut tx = self.manager.store.begin().await?;
        let now = epoch(&mut tx).await?;
        let threshold = now - self.config.pending_age_seconds;
        let limit = self.config.batch_size as i64;
        let inserted = query!(tx, "INSERT INTO iran_payment_reconciliation_jobs
            (order_key,checkout_no,kind,target_revision,status,reason,due_at,updated_at)
            SELECT c.order_key,c.checkout_no,c.kind,c.target_revision,'scheduled',c.reason,{now},{now}
            FROM (
                SELECT t.order_key,t.attempt_no AS checkout_no,t.updated_at,
                    CASE WHEN f.revision IS NOT NULL THEN 'financial'
                         WHEN t.authority IS NULL THEN 'create' ELSE 'verify' END AS kind,
                    CASE WHEN f.revision IS NOT NULL OR t.authority IS NULL THEN t.revision ELSE 0 END AS target_revision,
                    CASE WHEN f.revision IS NOT NULL THEN 'uncertain_financial_operation'
                         WHEN t.authority IS NULL THEN 'uncertain_creation'
                         WHEN t.verify_until IS NOT NULL THEN 'verification_lease'
                         WHEN t.state='unknown' THEN 'unknown_payment' ELSE 'missing_callback' END AS reason
                FROM iran_payment_transactions t
                LEFT JOIN iran_payment_financial_operations f ON f.order_key=t.order_key AND f.attempt_no=t.attempt_no
                    AND f.revision=t.revision AND f.outcome IN ('started','unknown')
                WHERE COALESCE(t.lifecycle_state,t.state) IN ('pending','unknown') AND t.updated_at<={threshold}
            ) c WHERE NOT EXISTS (SELECT 1 FROM iran_payment_reconciliation_jobs j WHERE j.order_key=c.order_key
                  AND j.checkout_no=c.checkout_no AND j.kind=c.kind AND j.target_revision=c.target_revision)
            ORDER BY c.updated_at,c.order_key LIMIT {limit}
            ON CONFLICT(order_key,checkout_no,kind,target_revision) DO NOTHING")
            .update().await.map_err(database_error)?;
        tx.commit().await.map_err(database_error)?;
        Ok(inserted)
    }

    pub(super) async fn due(&self) -> Result<Vec<Job>, PaymentError> {
        let now = self.clock().await?;
        let limit = self.config.batch_size as i64;
        query!(self.manager.store.0, "SELECT * FROM iran_payment_reconciliation_jobs
            WHERE (status='scheduled' AND due_at<={now}) OR (status='running' AND lease_until<={now})
            ORDER BY due_at,order_key,checkout_no,kind,target_revision LIMIT {limit}")
            .use_write_connection().select().await.map_err(database_error)?
            .into_iter().map(read_job).collect()
    }

    pub(super) async fn claim(&self, job: &Job) -> Result<Option<Job>, PaymentError> {
        let mut tx = self.manager.store.begin().await?;
        let now = epoch(&mut tx).await?;
        let lease = now + self.config.lease_seconds;
        let key = &job.key;
        let kind = key.kind.as_str();
        let changed = query!(tx, "UPDATE iran_payment_reconciliation_jobs SET status='running',
            attempts=attempts+1,fence=fence+1,lease_until={lease},updated_at={now}
            WHERE order_key={key.order_key} AND checkout_no={key.checkout_number} AND kind={kind}
            AND target_revision={key.target_revision} AND fence={job.fence}
            AND ((status='scheduled' AND due_at<={now}) OR (status='running' AND lease_until<={now}))")
            .update().await.map_err(database_error)?;
        let result = if changed == 0 {
            None
        } else {
            Some(load(&mut tx, key).await?)
        };
        tx.commit().await.map_err(database_error)?;
        Ok(result)
    }

    pub(super) async fn verify_state(
        &self,
        order: &PaymentTransaction,
    ) -> Result<(bool, i64, bool), PaymentError> {
        let mut tx = self.manager.store.begin().await?;
        let current = lock_order(&mut tx, &order.order_key).await?;
        if current.attempt_no != order.attempt_no || current.revision != order.revision {
            return Err(PaymentError::StaleReconciliation);
        }
        let financial = super::super::checkout::financial_pending(&mut tx, &current).await?;
        let now = epoch(&mut tx).await?;
        let lease = query!(
            tx,
            "SELECT verify_until FROM iran_payment_transactions WHERE order_key={order.order_key}"
        )
        .select_one()
        .await
        .map_err(database_error)?
        .ok_or(PaymentError::NotFound)?
        .try_get::<Option<i64>>("verify_until")
        .map_err(storage)?
        .unwrap_or(0);
        let attempted = query!(
            tx,
            "SELECT 1 FROM iran_payment_attempts WHERE order_key={order.order_key}
            AND attempt_no={order.attempt_no} AND operation='verify'
            AND NOT (outcome='rejected' AND COALESCE(provider_code,'')='verification_not_dispatched') LIMIT 1"
        )
        .select_one()
        .await
        .map_err(database_error)?
        .is_some();
        tx.commit().await.map_err(database_error)?;
        Ok((financial, (lease - now).max(0), attempted))
    }

    /// The account row bounds calls across independent processes. A denied slot does not consume an attempt.
    pub(super) async fn rate(
        &self,
        job: &Job,
        order: &PaymentTransaction,
    ) -> Result<Option<i64>, PaymentError> {
        let mut tx = self.manager.store.begin().await?;
        let current = lock_order(&mut tx, &order.order_key).await?;
        if current.attempt_no != order.attempt_no || current.revision != order.revision {
            return Err(PaymentError::StaleReconciliation);
        }
        let now = epoch(&mut tx).await?;
        fence(&mut tx, job, now).await?;
        let interval = self
            .config
            .gateway_rate_seconds
            .get(&order.gateway)
            .copied()
            .unwrap_or(self.config.default_rate_seconds);
        let binding = &order.account_binding;
        query!(tx,"INSERT INTO iran_payment_reconciliation_rates(account_binding,next_at) VALUES ({binding},0)
            ON CONFLICT(account_binding) DO NOTHING").statement().await.map_err(database_error)?;
        let next = now + interval;
        let changed = query!(
            tx,
            "UPDATE iran_payment_reconciliation_rates SET next_at={next}
            WHERE account_binding={binding} AND next_at<={now}"
        )
        .update()
        .await
        .map_err(database_error)?;
        let delay = if changed != 0 {
            None
        } else {
            let at: i64 = query!(tx,"SELECT next_at FROM iran_payment_reconciliation_rates WHERE account_binding={binding}")
                .select_one().await.map_err(database_error)?.ok_or(PaymentError::Storage)?.try_get("next_at").map_err(storage)?;
            Some((at - now).max(1))
        };
        tx.commit().await.map_err(database_error)?;
        Ok(delay)
    }

    pub(super) async fn mark_inquired(&self, job: &Job) -> Result<(), PaymentError> {
        let mut tx = self.manager.store.begin().await?;
        let now = epoch(&mut tx).await?;
        fence(&mut tx, job, now).await?;
        let key = &job.key;
        let kind = key.kind.as_str();
        query!(tx,"UPDATE iran_payment_reconciliation_jobs SET inquiry_done=1
            WHERE order_key={key.order_key} AND checkout_no={key.checkout_number} AND kind={kind} AND target_revision={key.target_revision}")
            .update().await.map_err(database_error)?;
        tx.commit().await.map_err(database_error)?;
        Ok(())
    }

    pub(super) async fn finish(&self, job: &Job, outcome: Outcome) -> Result<bool, PaymentError> {
        let mut tx = self.manager.store.begin().await?;
        let key = &job.key;
        let order = lock_order(&mut tx, &key.order_key).await?;
        let now = epoch(&mut tx).await?;
        let kind = key.kind.as_str();
        let (status, reason, due, attempts, review_revision, reset_inquiry) = match outcome {
            Outcome::Completed => ("completed", "resolved", now, job.attempts, None, 0i64),
            Outcome::Retry(reason) => (
                "scheduled",
                reason,
                now + self.backoff(job),
                job.attempts,
                None,
                1,
            ),
            Outcome::Deferred(delay, reason) => (
                "scheduled",
                reason,
                now + delay,
                (job.attempts - 1).max(0),
                None,
                0,
            ),
            Outcome::Review(reason) => {
                ("review", reason, now, job.attempts, Some(order.revision), 0)
            }
        };
        let changed = query!(tx,"UPDATE iran_payment_reconciliation_jobs
            SET status={status}, reason={reason},due_at={due},attempts={attempts},lease_until=NULL,
                updated_at={now},review_revision={review_revision},
                inquiry_done=CASE WHEN {reset_inquiry}=1 THEN 0 ELSE inquiry_done END
            WHERE order_key={key.order_key} AND checkout_no={key.checkout_number} AND kind={kind}
            AND target_revision={key.target_revision} AND fence={job.fence} AND status='running' AND lease_until>{now}")
            .update().await.map_err(database_error)?;
        tx.commit().await.map_err(database_error)?;
        Ok(changed != 0)
    }

    fn backoff(&self, job: &Job) -> i64 {
        let shift = (job.attempts - 1).clamp(0, 20) as u32;
        let base = self
            .config
            .backoff_seconds
            .saturating_mul(1i64 << shift)
            .min(self.config.max_backoff_seconds);
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        job.key.order_key.hash(&mut hash);
        job.fence.hash(&mut hash);
        let jitter = (hash.finish() % (base as u64 / 4 + 1)) as i64;
        (base + jitter).min(self.config.max_backoff_seconds)
    }

    pub async fn job(&self, key: &JobKey) -> Result<Option<Job>, PaymentError> {
        validate_key(&key.order_key)?;
        let kind = key.kind.as_str();
        query!(self.manager.store.0,"SELECT * FROM iran_payment_reconciliation_jobs WHERE order_key={key.order_key}
            AND checkout_no={key.checkout_number} AND kind={kind} AND target_revision={key.target_revision}")
            .use_write_connection().select_one().await.map_err(database_error)?.map(read_job).transpose()
    }

    /// Deterministic keyset pagination of manual reviews.
    pub async fn reviews(
        &self,
        after: Option<&JobKey>,
        limit: usize,
    ) -> Result<Vec<Job>, PaymentError> {
        let limit = limit.clamp(1, 500) as i64;
        let rows = if let Some(key) = after {
            let kind = key.kind.as_str();
            query!(self.manager.store.0,"SELECT * FROM iran_payment_reconciliation_jobs WHERE status='review'
                AND (order_key,checkout_no,kind,target_revision)>({key.order_key},{key.checkout_number},{kind},{key.target_revision})
                ORDER BY order_key,checkout_no,kind,target_revision LIMIT {limit}").use_write_connection().select().await
        } else {
            query!(
                self.manager.store.0,
                "SELECT * FROM iran_payment_reconciliation_jobs WHERE status='review'
                ORDER BY order_key,checkout_no,kind,target_revision LIMIT {limit}"
            )
            .use_write_connection()
            .select()
            .await
        };
        rows.map_err(database_error)?
            .into_iter()
            .map(read_job)
            .collect()
    }
}

pub(super) async fn load(tx: &mut Transaction<'_>, key: &JobKey) -> Result<Job, PaymentError> {
    let kind = key.kind.as_str();
    query!(tx,"SELECT * FROM iran_payment_reconciliation_jobs WHERE order_key={key.order_key}
        AND checkout_no={key.checkout_number} AND kind={kind} AND target_revision={key.target_revision}")
        .select_one().await.map_err(database_error)?.map(read_job).transpose()?.ok_or(PaymentError::NotFound)
}
