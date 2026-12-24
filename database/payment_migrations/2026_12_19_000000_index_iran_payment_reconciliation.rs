use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    if !crate::laravel::database::supports(tx.driver()) {
        return Err(std::io::Error::other("payment migration requires an enabled SQLite or PostgreSQL backend").into());
    }
    for sql in [
        "CREATE INDEX iran_payment_reconciliation_candidates
            ON iran_payment_transactions(updated_at, order_key)
            WHERE COALESCE(lifecycle_state,state) IN ('pending','unknown')",
        "CREATE INDEX iran_payment_financial_unresolved
            ON iran_payment_financial_operations(started_at, order_key, revision)
            WHERE outcome IN ('started','unknown')",
        "CREATE INDEX iran_payment_checkout_reference
            ON iran_payment_checkouts(account_binding, reference)
            WHERE reference IS NOT NULL",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
