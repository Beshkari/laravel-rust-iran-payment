//! Durable, opt-in recovery of payment checkouts.
use super::database::{database_error, epoch, lock_order};
use super::lifecycle::{trusted_request, validate_key};
use super::persistence::{Store, event, storage};
use super::{
    EventKind, OperationResolution, PaymentError, PaymentManager, PaymentState, PaymentTransaction,
};
use crate::{InquiryStatus, PaymentId, ProviderReference, Rial, TransactionRequest};
use futures_util::{StreamExt, stream};
use laravel::db::{Row, Transaction, query};
use std::{collections::BTreeMap, fmt, time::Duration};

mod command;
mod jobs;
mod manual;
pub(super) use command::ReconcileCommand;
pub use manual::{ReviewDecision, ReviewResolution};

#[derive(Clone, Debug)]
pub struct ReconciliationConfig {
    pub enabled: bool,
    pub batch_size: usize,
    pub concurrency: usize,
    pub interval_seconds: u64,
    pub pending_age_seconds: i64,
    pub lease_seconds: i64,
    pub request_timeout_seconds: u64,
    pub max_attempts: i64,
    pub backoff_seconds: i64,
    pub max_backoff_seconds: i64,
    pub default_rate_seconds: i64,
    /// Minimum database-clock spacing between requests to a named gateway.
    pub gateway_rate_seconds: BTreeMap<String, i64>,
}

impl Default for ReconciliationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            batch_size: 50,
            concurrency: 4,
            interval_seconds: 10,
            pending_age_seconds: 60,
            lease_seconds: 90,
            request_timeout_seconds: 20,
            max_attempts: 8,
            backoff_seconds: 15,
            max_backoff_seconds: 900,
            default_rate_seconds: 1,
            gateway_rate_seconds: BTreeMap::new(),
        }
    }
}

impl ReconciliationConfig {
    pub fn from_env(env: &laravel::config::Env) -> Result<Self, PaymentError> {
        let mut config = Self::default();
        macro_rules! read {
            ($field:ident, $name:literal) => {
                if let Some(value) = env.get::<String>($name) {
                    config.$field = value
                        .parse()
                        .map_err(|_| PaymentError::InvalidConfiguration)?;
                }
            };
        }
        read!(enabled, "PAYMENT_RECONCILIATION_ENABLED");
        read!(batch_size, "PAYMENT_RECONCILIATION_BATCH_SIZE");
        read!(concurrency, "PAYMENT_RECONCILIATION_CONCURRENCY");
        read!(interval_seconds, "PAYMENT_RECONCILIATION_INTERVAL");
        read!(pending_age_seconds, "PAYMENT_RECONCILIATION_MIN_AGE");
        read!(lease_seconds, "PAYMENT_RECONCILIATION_LEASE");
        read!(request_timeout_seconds, "PAYMENT_RECONCILIATION_TIMEOUT");
        read!(max_attempts, "PAYMENT_RECONCILIATION_MAX_ATTEMPTS");
        read!(backoff_seconds, "PAYMENT_RECONCILIATION_BACKOFF");
        read!(max_backoff_seconds, "PAYMENT_RECONCILIATION_MAX_BACKOFF");
        read!(default_rate_seconds, "PAYMENT_RECONCILIATION_RATE");
        if let Some(rates) = env.get::<String>("PAYMENT_RECONCILIATION_GATEWAY_RATES") {
            for pair in rates.split(',').filter(|v| !v.is_empty()) {
                let (name, value) = pair
                    .split_once('=')
                    .ok_or(PaymentError::InvalidConfiguration)?;
                if !super::gateway::valid_name(name) {
                    return Err(PaymentError::InvalidConfiguration);
                }
                config.gateway_rate_seconds.insert(
                    name.to_owned(),
                    value
                        .parse()
                        .map_err(|_| PaymentError::InvalidConfiguration)?,
                );
            }
        }
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), PaymentError> {
        if !(1..=500).contains(&self.batch_size)
            || !(1..=self.batch_size.min(32)).contains(&self.concurrency)
            || !(1..=3600).contains(&self.interval_seconds)
            || !(0..=86400).contains(&self.pending_age_seconds)
            || !(1..=25).contains(&self.request_timeout_seconds)
            || !(60..=3600).contains(&self.lease_seconds)
            || self.lease_seconds <= 2 * self.request_timeout_seconds as i64
            || !(1..=100).contains(&self.max_attempts)
            || !(1..=86400).contains(&self.backoff_seconds)
            || !(self.backoff_seconds..=86400).contains(&self.max_backoff_seconds)
            || !(0..=3600).contains(&self.default_rate_seconds)
            || self
                .gateway_rate_seconds
                .values()
                .any(|v| !(0..=3600).contains(v))
        {
            return Err(PaymentError::InvalidConfiguration);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobKind {
    Verify,
    Create,
    Financial,
}
impl JobKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::Create => "create",
            Self::Financial => "financial",
        }
    }
    fn read(value: &str) -> Result<Self, PaymentError> {
        match value {
            "verify" => Ok(Self::Verify),
            "create" => Ok(Self::Create),
            "financial" => Ok(Self::Financial),
            _ => Err(PaymentError::Storage),
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct JobKey {
    pub order_key: String,
    pub checkout_number: i64,
    pub kind: JobKind,
    pub target_revision: i64,
}
impl fmt::Debug for JobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobKey")
            .field("kind", &self.kind)
            .field("checkout_number", &self.checkout_number)
            .field("target_revision", &self.target_revision)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub key: JobKey,
    pub status: String,
    pub reason: String,
    pub due_at: i64,
    pub attempts: i64,
    pub fence: i64,
    pub lease_until: Option<i64>,
    pub updated_at: i64,
    pub review_revision: Option<i64>,
    inquiry_done: bool,
}

#[derive(Default, Debug, Eq, PartialEq)]
pub struct BatchSummary {
    pub discovered: u64,
    pub claimed: usize,
    pub completed: usize,
    pub retried: usize,
    pub deferred: usize,
    pub manual_review: usize,
    pub stale: usize,
    pub storage_errors: usize,
}

#[derive(Clone)]
pub struct Reconciler {
    manager: PaymentManager,
    config: ReconciliationConfig,
}

#[derive(Clone, Copy)]
enum Outcome {
    Completed,
    Retry(&'static str),
    Deferred(i64, &'static str),
    Review(&'static str),
}

impl Reconciler {
    pub fn new(
        manager: PaymentManager,
        config: ReconciliationConfig,
    ) -> Result<Self, PaymentError> {
        config.validate()?;
        Ok(Self { manager, config })
    }

    pub const fn config(&self) -> &ReconciliationConfig {
        &self.config
    }

    /// Discovers one bounded page and runs one bounded page of due jobs.
    pub async fn run_batch(&self) -> Result<BatchSummary, PaymentError> {
        if !self.config.enabled {
            return Err(PaymentError::ReconciliationDisabled);
        }
        let mut summary = BatchSummary {
            discovered: self.discover().await?,
            ..BatchSummary::default()
        };
        let jobs = self.due().await?;
        let results = stream::iter(jobs.into_iter().map(|job| async move {
            let claim = match self.claim(&job).await {
                Ok(Some(claim)) => claim,
                Ok(None) => return (false, Ok(None)),
                Err(error) => return (false, Err(error)),
            };
            let result = async {
                let outcome = match self.process(&claim).await {
                    Err(PaymentError::StaleReconciliation | PaymentError::InactiveCheckout) => {
                        Outcome::Deferred(1, "checkout_changed")
                    }
                    result => result?,
                };
                let applied = self.finish(&claim, outcome).await?;
                Ok::<_, PaymentError>(Some((outcome, applied)))
            }
            .await;
            (true, result)
        }))
        .buffer_unordered(self.config.concurrency);
        futures_util::pin_mut!(results);
        while let Some((claimed, result)) = results.next().await {
            summary.claimed += usize::from(claimed);
            match result {
                Ok(Some((outcome, true))) => match outcome {
                    Outcome::Completed => summary.completed += 1,
                    Outcome::Retry(_) => summary.retried += 1,
                    Outcome::Deferred(..) => summary.deferred += 1,
                    Outcome::Review(_) => summary.manual_review += 1,
                },
                Ok(Some((_, false))) | Ok(None) | Err(PaymentError::StaleReconciliation) => {
                    summary.stale += 1
                }
                Err(_) => summary.storage_errors += 1,
            }
        }
        Ok(summary)
    }

    async fn process(&self, job: &Job) -> Result<Outcome, PaymentError> {
        let order = self.manager.required(&job.key.order_key).await?;
        if order.attempt_no != job.key.checkout_number {
            return Ok(Outcome::Completed);
        }
        match job.key.kind {
            JobKind::Create => {
                return Ok(
                    if order.authority.is_some()
                        || order.state != PaymentState::Unknown
                        || order.revision != job.key.target_revision
                    {
                        Outcome::Completed
                    } else {
                        Outcome::Review("uncertain_creation")
                    },
                );
            }
            JobKind::Financial => {
                let key = &job.key;
                let unresolved = query!(
                    self.manager.store.0,
                    "SELECT 1 FROM iran_payment_financial_operations
                    WHERE order_key={key.order_key} AND attempt_no={key.checkout_number}
                    AND revision={key.target_revision} AND outcome IN ('started','unknown')"
                )
                .use_write_connection()
                .select_one()
                .await
                .map_err(database_error)?
                .is_some();
                return Ok(if unresolved {
                    Outcome::Review("uncertain_financial_operation")
                } else {
                    Outcome::Completed
                });
            }
            JobKind::Verify => {}
        }
        if !matches!(order.state, PaymentState::Pending | PaymentState::Unknown) {
            return Ok(Outcome::Completed);
        }
        let (financial, lease, attempted) = self.verify_state(&order).await?;
        if financial {
            return Ok(Outcome::Deferred(
                self.config.interval_seconds as i64,
                "financial_operation_pending",
            ));
        }
        if lease > 0 {
            return Ok(Outcome::Deferred(lease, "verification_in_progress"));
        }
        if order.authority.is_none() {
            return Ok(Outcome::Review("missing_authority"));
        }
        let Ok(entry) = self.manager.gateway_for(&order) else {
            return Ok(Outcome::Review("gateway_binding_unavailable"));
        };
        if !entry.driver.operations().verify || !entry.driver.capabilities().repeatable_verification
        {
            return Ok(Outcome::Review(if attempted {
                "nonrepeatable_verification_interrupted"
            } else {
                "nonrepeatable_verification"
            }));
        }
        if job.attempts > self.config.max_attempts {
            return Ok(Outcome::Review("retry_exhausted"));
        }
        let timeout = Duration::from_secs(self.config.request_timeout_seconds);
        if entry.driver.operations().inquiry && !job.inquiry_done {
            if let Some(delay) = self.rate(job, &order).await? {
                return Ok(Outcome::Deferred(delay, "rate_limited"));
            }
            let request = TransactionRequest {
                payment: trusted_request(&order, entry.driver.uses_managed_order_id())?,
                reference: order.reference.clone(),
            };
            match tokio::time::timeout(timeout, entry.driver.inquiry(&request)).await {
                Ok(Ok(receipt)) if entry.driver.should_verify_after_inquiry(receipt.status) => {
                    self.mark_inquired(job).await?;
                }
                Ok(Ok(receipt))
                    if matches!(
                        receipt.status,
                        InquiryStatus::Reversed
                            | InquiryStatus::Refunded
                            | InquiryStatus::PartiallyRefunded
                    ) =>
                {
                    return Ok(Outcome::Review("provider_status_requires_review"));
                }
                _ => return Ok(self.retry(job, "inquiry_unconfirmed")),
            }
        }
        if let Some(delay) = self.rate(job, &order).await? {
            return Ok(Outcome::Deferred(delay, "rate_limited"));
        }
        match tokio::time::timeout(timeout, self.manager.verify_guarded(order, Some(job))).await {
            Ok(Ok(current))
                if !matches!(current.state, PaymentState::Pending | PaymentState::Unknown) =>
            {
                Ok(Outcome::Completed)
            }
            Ok(Err(PaymentError::StaleReconciliation | PaymentError::InactiveCheckout)) => {
                Ok(Outcome::Deferred(1, "checkout_changed"))
            }
            Ok(Err(PaymentError::Gateway(crate::DriverError::Core(
                crate::GatewayError::Rejected {
                    reason: crate::Rejection::AmountMismatch,
                    ..
                },
            )))) => Ok(Outcome::Review("amount_mismatch")),
            _ => Ok(self.retry(job, "verification_unconfirmed")),
        }
    }

    fn retry(&self, job: &Job, reason: &'static str) -> Outcome {
        if job.attempts >= self.config.max_attempts {
            Outcome::Review("retry_exhausted")
        } else {
            Outcome::Retry(reason)
        }
    }
}

fn read_job(row: Row) -> Result<Job, PaymentError> {
    Ok(Job {
        key: JobKey {
            order_key: row.try_get("order_key").map_err(storage)?,
            checkout_number: row.try_get("checkout_no").map_err(storage)?,
            kind: JobKind::read(&row.try_get::<String>("kind").map_err(storage)?)?,
            target_revision: row.try_get("target_revision").map_err(storage)?,
        },
        status: row.try_get("status").map_err(storage)?,
        reason: row.try_get("reason").map_err(storage)?,
        due_at: row.try_get("due_at").map_err(storage)?,
        attempts: row.try_get("attempts").map_err(storage)?,
        fence: row.try_get("fence").map_err(storage)?,
        lease_until: row.try_get("lease_until").map_err(storage)?,
        updated_at: row.try_get("updated_at").map_err(storage)?,
        review_revision: row.try_get("review_revision").map_err(storage)?,
        inquiry_done: row.try_get::<i64>("inquiry_done").map_err(storage)? != 0,
    })
}

pub(super) async fn fence(
    tx: &mut Transaction<'_>,
    job: &Job,
    now: i64,
) -> Result<(), PaymentError> {
    let key = &job.key;
    let kind = key.kind.as_str();
    if query!(tx, "UPDATE iran_payment_reconciliation_jobs SET fence=fence
        WHERE order_key={key.order_key} AND checkout_no={key.checkout_number} AND kind={kind}
        AND target_revision={key.target_revision} AND fence={job.fence} AND status='running' AND lease_until>{now}")
        .update().await.map_err(database_error)? == 0 { return Err(PaymentError::StaleReconciliation); }
    Ok(())
}
