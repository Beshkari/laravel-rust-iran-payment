use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    if !crate::laravel::database::supports(tx.driver()) {
        return Err(std::io::Error::other("unsupported payment database").into());
    }
    for sql in [
        "CREATE TABLE iran_payment_reconciliation_jobs (
            order_key TEXT NOT NULL, checkout_no BIGINT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('verify','create','financial')),
            target_revision BIGINT NOT NULL, status TEXT NOT NULL CHECK (status IN ('scheduled','running','review','completed')),
            reason TEXT NOT NULL, due_at BIGINT NOT NULL, attempts BIGINT NOT NULL DEFAULT 0 CHECK (attempts >= 0),
            fence BIGINT NOT NULL DEFAULT 0, lease_until BIGINT, inquiry_done BIGINT NOT NULL DEFAULT 0,
            updated_at BIGINT NOT NULL, review_revision BIGINT, PRIMARY KEY(order_key,checkout_no,kind,target_revision),
            FOREIGN KEY(order_key,checkout_no) REFERENCES iran_payment_checkouts(order_key,attempt_no),
            CHECK ((status = 'running') = (lease_until IS NOT NULL)),
            CHECK (inquiry_done IN (0,1))
        )",
        "CREATE INDEX iran_payment_reconciliation_due ON iran_payment_reconciliation_jobs(status,due_at,lease_until,order_key)",
        "CREATE INDEX iran_payment_reconciliation_review ON iran_payment_reconciliation_jobs(status,updated_at,order_key)",
        "CREATE TABLE iran_payment_reconciliation_rates (
            account_binding TEXT PRIMARY KEY NOT NULL, next_at BIGINT NOT NULL
        )",
        "CREATE TABLE iran_payment_reconciliation_resolutions (
            order_key TEXT NOT NULL, checkout_no BIGINT NOT NULL, kind TEXT NOT NULL, target_revision BIGINT NOT NULL,
            operator_identity TEXT NOT NULL, evidence_reference TEXT NOT NULL, decision TEXT NOT NULL,
            resolved_at BIGINT NOT NULL, PRIMARY KEY(order_key,checkout_no,kind,target_revision),
            FOREIGN KEY(order_key,checkout_no,kind,target_revision)
            REFERENCES iran_payment_reconciliation_jobs(order_key,checkout_no,kind,target_revision)
        )",
    ] { tx.query(sql).statement().await?; }
    match tx.driver() {
        laravel::db::Driver::Sqlite => {
            for sql in [
                "CREATE TRIGGER iran_payment_review_no_update BEFORE UPDATE ON iran_payment_reconciliation_resolutions
                    BEGIN SELECT RAISE(ABORT,'immutable payment resolution'); END",
                "CREATE TRIGGER iran_payment_review_no_delete BEFORE DELETE ON iran_payment_reconciliation_resolutions
                    BEGIN SELECT RAISE(ABORT,'immutable payment resolution'); END",
            ] { tx.query(sql).statement().await?; }
        }
        laravel::db::Driver::Postgres => {
            tx.query("CREATE FUNCTION iran_payment_immutable_resolution() RETURNS trigger LANGUAGE plpgsql
                AS $payment$ BEGIN RAISE EXCEPTION 'immutable payment resolution'; END; $payment$").statement().await?;
            tx.query("CREATE TRIGGER iran_payment_review_immutable BEFORE UPDATE OR DELETE ON iran_payment_reconciliation_resolutions
                FOR EACH ROW EXECUTE FUNCTION iran_payment_immutable_resolution()").statement().await?;
            tx.query("CREATE TRIGGER iran_payment_review_no_truncate BEFORE TRUNCATE ON iran_payment_reconciliation_resolutions
                FOR EACH STATEMENT EXECUTE FUNCTION iran_payment_immutable_resolution()").statement().await?;
        }
        _ => return Err(std::io::Error::other("unsupported payment database").into()),
    }
    Ok(())
}
