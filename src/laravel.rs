//! Optional Laravel Rust 0.3.0 integration backed by SQLite or PostgreSQL.
//!
//! Register [`PaymentServiceProvider`] and migrate the configured writer before
//! resolving [`PaymentManager`]. A stable order key identifies one payment
//! intent. Provider operations use the persisted authority and amount.
//! Use [`PaymentManager::fulfill_once`] for application-owned database writes
//! after verification and any required settlement. Reconciliation can verify
//! repeatable operations and flag ambiguous mutations for authorized review.
mod checkout;
mod database;
mod financial;
mod gateway;
mod lifecycle;
mod persistence;
mod provider;
pub mod reconciliation;

pub use crate::{
    DriverError, GatewayCapabilities, GatewayDriver, GatewayFuture, GatewayProtocol, PaymentState,
    ProviderReference, VerificationReceipt, zarinpal::ZarinpalDriver,
};
pub use checkout::{CheckoutAttempt, GatewayTransaction, PaymentIntent};
pub use financial::OperationResolution;
pub use gateway::GatewayRegistry;
pub use lifecycle::{FulfillmentFuture, PaymentError, PaymentManager};
pub use persistence::{
    AttemptOutcome, EventKind, PaymentAttempt, PaymentEvent, PaymentTransaction,
};
pub use provider::{NamedZarinpal, PaymentConfig, PaymentServiceProvider};

#[cfg(feature = "irandargah")]
pub use provider::NamedIranDargah;
#[cfg(feature = "vandar")]
pub use provider::NamedVandar;

#[cfg(feature = "aghayepardakht")]
pub use provider::NamedAghayePardakht;
#[cfg(feature = "zibal")]
pub use provider::NamedZibal;

#[cfg(feature = "payping")]
pub use provider::NamedPayPing;
#[cfg(feature = "sepal")]
pub use provider::NamedSepal;

#[cfg(feature = "dorsa")]
pub use provider::NamedDorsa;
