use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    if tx.driver() != laravel::db::Driver::Sqlite {
        return Err(std::io::Error::other("Iran payment migrations require SQLite").into());
    }
    // Keep the original tables, row IDs, constraints and application foreign keys.
    // The override records states introduced after the original SQLite CHECK.
    for sql in [
        "ALTER TABLE iran_payment_transactions ADD COLUMN lifecycle_state TEXT
            CHECK (lifecycle_state IS NULL OR (lifecycle_state IN ('pending','verified','settled',
                'cancelled','reversed','partially_refunded','refunded','unknown') AND authority IS NOT NULL))",
        "ALTER TABLE iran_payment_transactions ADD COLUMN attempt_no INTEGER NOT NULL DEFAULT 1
            CHECK (attempt_no > 0)",
        "ALTER TABLE iran_payment_transactions ADD COLUMN attempt_key TEXT NOT NULL DEFAULT '@initial'",
        "ALTER TABLE iran_payment_transactions ADD COLUMN attempt_created_at INTEGER",
        "ALTER TABLE iran_payment_transactions ADD COLUMN refunded_rial INTEGER NOT NULL DEFAULT 0
            CHECK (refunded_rial BETWEEN 0 AND amount_rial)",
        "ALTER TABLE iran_payment_transactions ADD COLUMN settlement_required INTEGER NOT NULL DEFAULT 0
            CHECK (settlement_required IN (0, 1))",
        "ALTER TABLE iran_payment_attempts ADD COLUMN attempt_no INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE iran_payment_events ADD COLUMN attempt_no INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE iran_payment_events ADD COLUMN revision INTEGER",
        "ALTER TABLE iran_payment_events ADD COLUMN evidence_reference TEXT",
        "CREATE TABLE iran_payment_checkouts (
            order_key TEXT NOT NULL REFERENCES iran_payment_transactions(order_key),
            attempt_no INTEGER NOT NULL,
            attempt_key TEXT NOT NULL,
            gateway TEXT NOT NULL,
            account_binding TEXT NOT NULL,
            state TEXT NOT NULL,
            authority TEXT,
            redirect_url TEXT,
            reference TEXT,
            refunded_rial INTEGER NOT NULL,
            settlement_required INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (order_key, attempt_no),
            UNIQUE (order_key, attempt_key),
            UNIQUE (account_binding, authority)
        )",
        "INSERT INTO iran_payment_checkouts SELECT order_key, attempt_no, attempt_key, gateway,
            account_binding, state, authority, redirect_url, reference, refunded_rial,
            settlement_required, created_at, updated_at FROM iran_payment_transactions",
        "CREATE TABLE iran_payment_financial_operations (
            order_key TEXT NOT NULL,
            revision INTEGER NOT NULL,
            operation TEXT NOT NULL CHECK (operation IN ('settle','reverse','refund','cancel')),
            outcome TEXT NOT NULL CHECK (outcome IN ('started','succeeded','rejected','unknown')),
            provider_code TEXT,
            started_at INTEGER NOT NULL DEFAULT (unixepoch()),
            finished_at INTEGER,
            attempt_no INTEGER NOT NULL,
            operation_key TEXT NOT NULL,
            amount_rial INTEGER CHECK (amount_rial > 0),
            prior_state TEXT NOT NULL,
            receipt_reference TEXT,
            resolution_reference TEXT,
            PRIMARY KEY (order_key, revision),
            FOREIGN KEY (order_key, attempt_no) REFERENCES iran_payment_checkouts(order_key, attempt_no),
            UNIQUE (order_key, operation, operation_key),
            CHECK ((amount_rial IS NOT NULL) = (operation = 'refund'))
        )",
        "CREATE INDEX iran_payment_financial_checkout
            ON iran_payment_financial_operations(order_key, attempt_no, outcome)",
        "CREATE INDEX iran_payment_attempts_checkout
            ON iran_payment_attempts(order_key, attempt_no, operation, outcome)",
    ] {
        tx.query(sql).statement().await?;
    }
    // The compatibility row projects the active checkout. These triggers keep the
    // keyed history and the global authority reservation atomic with every write.
    macro_rules! checkout_trigger {
        ($name:literal, $action:literal) => {
            concat!(
                "CREATE TRIGGER iran_payment_checkout_", $name, " AFTER ", $action,
                " ON iran_payment_transactions BEGIN
                    INSERT INTO iran_payment_checkouts (
                        order_key, attempt_no, attempt_key, gateway, account_binding, state, authority,
                        redirect_url, reference, refunded_rial, settlement_required, created_at, updated_at
                    ) VALUES (
                        NEW.order_key, NEW.attempt_no, NEW.attempt_key, NEW.gateway, NEW.account_binding,
                        COALESCE(NEW.lifecycle_state,NEW.state), NEW.authority, NEW.redirect_url, NEW.reference,
                        NEW.refunded_rial, NEW.settlement_required,
                        COALESCE(NEW.attempt_created_at,NEW.created_at), NEW.updated_at
                    ) ON CONFLICT(order_key, attempt_no) DO UPDATE SET
                        state = excluded.state, authority = excluded.authority, redirect_url = excluded.redirect_url,
                        reference = excluded.reference, refunded_rial = excluded.refunded_rial,
                        updated_at = excluded.updated_at;
                END"
            )
        };
    }
    for sql in [
        checkout_trigger!("insert", "INSERT"),
        checkout_trigger!("update", "UPDATE OF state, lifecycle_state, attempt_no, authority,
            reference, redirect_url, refunded_rial, updated_at"),
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
