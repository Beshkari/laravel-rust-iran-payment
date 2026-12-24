#[cfg(feature = "postgres")]
use laravel::db::AssertSqlSafe;
use laravel::{
    Application,
    config::{Env, database::ConnectionConfig},
    db::{Connection, DatabaseManager},
};
#[cfg(feature = "postgres")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "postgres")]
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) struct TestDatabase {
    pub(crate) config: ConnectionConfig,
    _directory: Option<tempfile::TempDir>,
}

impl TestDatabase {
    pub(crate) async fn new() -> Self {
        match std::env::var("IRAN_PAYMENT_TEST_BACKEND").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("sqlite") => {
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path().join("payments.sqlite");
                let url = format!(
                    "sqlite:{}?mode=rwc&busy_timeout=5000",
                    path.to_string_lossy().replace('\\', "/")
                );
                let mut config = ConnectionConfig::new(url);
                config.max_connections = 4;
                Self {
                    config,
                    _directory: Some(directory),
                }
            }
            #[cfg(not(feature = "postgres"))]
            Ok("postgres") => panic!("enable the postgres feature for PostgreSQL tests"),
            #[cfg(feature = "postgres")]
            Ok("postgres") => {
                let url = std::env::var("IRAN_PAYMENT_TEST_POSTGRES_URL")
                    .expect("PostgreSQL tests require IRAN_PAYMENT_TEST_POSTGRES_URL");
                let mut config = ConnectionConfig::new(url);
                config.max_connections = 4;
                let (_app, connection) = connect(config.clone()).await;
                assert_eq!(connection.driver(), laravel::db::Driver::Postgres);

                static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);
                let millis = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis();
                let sequence = NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed);
                let schema = format!("iran_payment_t_{}_{millis}_{sequence}", std::process::id());
                // Only generated numbers enter the identifier. The test URL is never interpolated.
                connection
                    .query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                    .statement()
                    .await
                    .expect("create an isolated payment test schema");
                connection.close().await;
                Self {
                    config: config
                        .initialize(AssertSqlSafe(format!("SET search_path TO {schema}"))),
                    _directory: None,
                }
            }
            _ => panic!("IRAN_PAYMENT_TEST_BACKEND must be sqlite or postgres"),
        }
    }
}

pub(crate) async fn connect(config: ConnectionConfig) -> (Application, Connection) {
    let app = Application::configure()
        .replace_env(Env::from_iter([] as [(&str, &str); 0]))
        .with_config(move |cfg, _| {
            cfg.database.add_connection("payments", config);
            cfg.database.default = "payments".to_owned();
        })
        .create();
    app.boot().await.unwrap();
    let connection = app
        .resolve::<DatabaseManager>()
        .await
        .default_connection()
        .unwrap();
    (app, connection)
}
