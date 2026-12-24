//! Native Rust payment types and an asynchronous gateway interface.
//!
//! Use [`CreatePayment`] with an application-owned order and a checked [`Rial`]
//! amount, and persist the gateway's [`PaymentId`] and original amount before
//! redirecting the buyer. Construct [`VerifyPayment`] from that stored record.
//! A [`CallbackRequest`] may signal verification. Fulfillment requires a
//! trusted verification result and, on applicable accounts, confirmed settlement.
//!
//! The default feature enables Zarinpal. Disable default features for the
//! framework-independent core and [`mock::MockGateway`]. Enable `laravel`
//! for the durable payment manager with SQLite, or `postgres` to add PostgreSQL.
//! The optional `soap` feature provides a transport for verified provider
//! contracts. Driver capability declarations identify supported operations.
//!
//! ```
//! use laravel_rust_iran_payment::{CreatePayment, Rial, Toman};
//!
//! let amount = Rial::try_from(Toman::new(25_000)?)?;
//! let payment = CreatePayment::new(
//!     amount,
//!     "Server-owned cart",
//!     "https://shop.example/payment/return",
//! )?;
//! assert_eq!(payment.amount().get(), 250_000);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
#![forbid(unsafe_code)]

mod amount;
mod callback;
mod driver;
mod error;
mod payment;
mod state;

#[cfg(feature = "aghayepardakht")]
pub mod aghayepardakht;
#[cfg(feature = "dorsa")]
pub mod dorsa;
#[cfg(any(
    feature = "zarinpal",
    feature = "vandar",
    feature = "irandargah",
    feature = "zibal",
    feature = "aghayepardakht",
    feature = "payping",
    feature = "sepal",
    feature = "dorsa",
    feature = "soap"
))]
mod http;
#[cfg(feature = "idpay")]
pub mod idpay;
#[cfg(feature = "irandargah")]
pub mod irandargah;
pub mod mock;
#[cfg(feature = "payping")]
pub mod payping;
#[cfg(feature = "sepal")]
pub mod sepal;
#[cfg(feature = "soap")]
pub mod soap;
#[cfg(feature = "vandar")]
pub mod vandar;
#[cfg(feature = "zarinpal")]
pub mod zarinpal;
#[cfg(feature = "zibal")]
pub mod zibal;

pub use amount::{AmountError, Rial, Toman};
pub use callback::{CallbackPayload, CallbackRequest};
pub use driver::{
    DriverError, FinancialRequest, GatewayCapabilities, GatewayDriver, GatewayFuture,
    GatewayOperations, GatewayProtocol, InquiryReceipt, InquiryStatus, InvalidProviderReference,
    OperationReceipt, ProviderReference, RefundPayment, TransactionRequest, VerificationReceipt,
};
pub use error::{Failure, GatewayError, Operation, Rejection};
pub use payment::{
    CreatePayment, PaymentGateway, PaymentId, PaymentSession, PaymentStatus, ReferenceId,
    Verification, VerifyPayment,
};
pub use state::PaymentState;

#[cfg(feature = "laravel")]
pub mod laravel;

#[cfg(all(test, feature = "laravel"))]
#[path = "../tests/fixtures/database.rs"]
mod test_database;
