use super::Reconciler;
use laravel::{
    console::{Console, clap},
    container::Inject,
};
use std::time::Duration;

/// Reconcile durable payments once or continuously.
#[derive(clap::Parser)]
#[command(name = "payment:reconcile")]
pub(crate) struct ReconcileCommand {
    /// Run until Ctrl+C or SIGTERM, draining the current batch before stopping.
    #[arg(long)]
    continuous: bool,
}

#[laravel::console::command]
impl ReconcileCommand {
    async fn handle(
        self,
        console: &mut Console,
        worker: Inject<Reconciler>,
    ) -> laravel::Result<()> {
        let shutdown = console.trap_shutdown()?;
        loop {
            let summary = match worker.run_batch().await {
                Ok(summary) => summary,
                Err(error)
                    if self.continuous
                        && matches!(
                            error,
                            super::PaymentError::DatabaseUnavailable
                                | super::PaymentError::DatabaseConflict
                                | super::PaymentError::Storage
                        ) =>
                {
                    console.warn("reconciliation batch unavailable");
                    super::BatchSummary {
                        storage_errors: 1,
                        ..super::BatchSummary::default()
                    }
                }
                Err(error) => return Err(error.into()),
            };
            console.info(format!("{summary:?}"));
            if summary.storage_errors != 0 && !self.continuous {
                return Err(std::io::Error::other(
                    "reconciliation batch has unresolved storage errors",
                )
                .into());
            }
            if !self.continuous || shutdown.is_requested() {
                return Ok(());
            }
            tokio::select! {
                ()=shutdown.wait()=>return Ok(()),
                ()=tokio::time::sleep(Duration::from_secs(worker.config().interval_seconds))=>{}
            }
        }
    }
}
