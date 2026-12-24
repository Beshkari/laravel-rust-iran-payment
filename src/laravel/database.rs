use super::PaymentError;
use super::persistence::{PaymentTransaction, read_order};
use laravel::db::{DatabaseError, Driver, ErrorKind, Row, Transaction, query};

pub(super) fn supports(driver: Driver) -> bool {
    driver == Driver::Sqlite || (cfg!(feature = "postgres") && driver == Driver::Postgres)
}

/// Use the primary's wall clock for leases and journal timestamps across independent processes.
pub(super) async fn epoch(tx: &mut Transaction<'_>) -> Result<i64, PaymentError> {
    let sql = match tx.driver() {
        Driver::Sqlite => "SELECT unixepoch() AS seconds",
        Driver::Postgres => {
            "SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()))::BIGINT AS seconds"
        }
        _ => return Err(PaymentError::UnsupportedDatabase),
    };
    tx.query(sql)
        .select_one()
        .await
        .map_err(database_error)?
        .ok_or(PaymentError::Storage)?
        .try_get("seconds")
        .map_err(database_error)
}

/// PostgreSQL locks only the intent row. SQLite acquires its writer lock before a
/// read can establish a snapshot, avoiding a deferred read-to-write upgrade.
pub(super) async fn lock_order(
    tx: &mut Transaction<'_>,
    key: &str,
) -> Result<PaymentTransaction, PaymentError> {
    let row: Option<Row> = match tx.driver() {
        Driver::Sqlite => {
            query!(
                tx,
                "UPDATE iran_payment_transactions SET revision = revision WHERE order_key = {key}"
            )
            .update()
            .await
            .map_err(database_error)?;
            query!(
                tx,
                "SELECT * FROM iran_payment_transactions WHERE order_key = {key}"
            )
            .select_one()
            .await
            .map_err(database_error)?
        }
        Driver::Postgres => query!(
            tx,
            "SELECT * FROM iran_payment_transactions WHERE order_key = {key} FOR UPDATE"
        )
        .select_one()
        .await
        .map_err(database_error)?,
        _ => return Err(PaymentError::UnsupportedDatabase),
    };
    read_order(row.ok_or(PaymentError::NotFound)?)
}

pub(super) fn database_error(error: laravel::Error) -> PaymentError {
    let Some(error) = error.downcast_ref::<DatabaseError>() else {
        return PaymentError::Storage;
    };
    if error.is_lost_connection() {
        return PaymentError::DatabaseUnavailable;
    }
    match error {
        DatabaseError::Io(_)
        | DatabaseError::Tls(_)
        | DatabaseError::PoolClosed
        | DatabaseError::PoolTimedOut => PaymentError::DatabaseUnavailable,
        DatabaseError::Database(server) => match server.kind {
            ErrorKind::Deadlock
            | ErrorKind::SerializationFailure
            | ErrorKind::Busy
            | ErrorKind::Locked => PaymentError::DatabaseConflict,
            ErrorKind::UniqueViolation
            | ErrorKind::ForeignKeyViolation
            | ErrorKind::CheckViolation
            | ErrorKind::NotNullViolation => PaymentError::DatabaseConstraint,
            _ if matches!(server.code.as_deref(), Some("55P03")) => PaymentError::DatabaseConflict,
            _ => PaymentError::Storage,
        },
        _ => PaymentError::Storage,
    }
}
