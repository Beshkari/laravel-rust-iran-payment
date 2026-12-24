use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    if tx.driver() != laravel::db::Driver::Sqlite {
        return Err(std::io::Error::other("Iran payment migrations require SQLite").into());
    }
    tx.query(
        "CREATE TABLE iran_payment_transactions (
            order_key TEXT PRIMARY KEY NOT NULL,
            gateway TEXT NOT NULL,
            account_binding TEXT NOT NULL,
            intent_digest TEXT NOT NULL,
            amount_rial INTEGER NOT NULL CHECK (amount_rial > 0),
            state TEXT NOT NULL CHECK (state IN ('created','pending','verified','failed','cancelled','expired','unknown')),
            authority TEXT,
            redirect_url TEXT,
            reference TEXT,
            revision INTEGER NOT NULL DEFAULT 0,
            verify_until INTEGER,
            fulfilled INTEGER NOT NULL DEFAULT 0 CHECK (fulfilled IN (0, 1)),
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
            UNIQUE(account_binding, authority),
            CHECK (state NOT IN ('pending','verified') OR authority IS NOT NULL),
            CHECK (fulfilled = 0 OR state = 'verified')
        )",
    ).statement().await?;
    tx.query(
        "CREATE TABLE iran_payment_attempts (
            order_key TEXT NOT NULL REFERENCES iran_payment_transactions(order_key),
            revision INTEGER NOT NULL,
            operation TEXT NOT NULL CHECK (operation IN ('create','verify')),
            outcome TEXT NOT NULL CHECK (outcome IN ('started','succeeded','duplicate','rejected','unknown')),
            provider_code TEXT,
            started_at INTEGER NOT NULL DEFAULT (unixepoch()),
            finished_at INTEGER,
            PRIMARY KEY(order_key, revision)
        )",
    ).statement().await?;
    tx.query(
        "CREATE TABLE iran_payment_events (
            id INTEGER PRIMARY KEY,
            order_key TEXT NOT NULL REFERENCES iran_payment_transactions(order_key),
            kind TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (unixepoch())
         )",
    ).statement().await?;
    tx.query("CREATE INDEX iran_payment_events_order ON iran_payment_events(order_key, id)")
        .statement().await?;
    Ok(())
}
