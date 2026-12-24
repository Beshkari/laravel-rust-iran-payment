use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum Operation {
    #[error("payment creation")]
    Create,
    #[error("payment verification")]
    Verify,
    #[error("payment inquiry")]
    Inquiry,
    #[error("payment settlement")]
    Settle,
    #[error("payment reversal")]
    Reverse,
    #[error("payment refund")]
    Refund,
    #[error("payment cancellation")]
    Cancel,
}

/// Safe to log. Does not contain the request, response, URL, or credentials.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum Failure {
    #[error("transport failed")]
    Transport,
    #[error("request timed out")]
    Timeout,
    #[error("unexpected HTTP status {0}")]
    HttpStatus(u16),
    #[error("malformed or inconsistent gateway response")]
    InvalidResponse,
    #[error("gateway response exceeded the size limit")]
    ResponseTooLarge,
    #[error("provider reported an internal error")]
    ProviderInternal,
    #[error("provider returned code {0} with an uncertain result")]
    ProviderCode(i32),
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum Rejection {
    #[error("stored amount does not match")]
    AmountMismatch,
    #[error("payment is not paid")]
    NotPaid,
    #[error("payment was not found or is invalid")]
    UnknownPayment,
    #[error("provider returned code {0}")]
    ProviderCode(i32),
}

/// A gateway failure. An indeterminate outcome may have reached the provider.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum GatewayError {
    #[error("invalid payment identifier")]
    InvalidPaymentId,
    #[error("callback URL must be an absolute HTTPS URL without user info or fragment")]
    InvalidCallbackUrl,
    #[error("description must contain between 1 and 500 characters")]
    InvalidDescription,
    #[error("invalid merchant identifier")]
    InvalidMerchantId,
    #[error("payment identifier does not belong to this gateway environment")]
    WrongEnvironment,
    #[error("could not initialize the gateway client")]
    ClientInitialization,
    #[error("invalid provider order identifier")]
    InvalidOrderId,
    #[error("invalid provider configuration")]
    InvalidConfiguration,
    /// The driver completed or failed a read-only preflight without dispatching verification.
    #[error("verification was not dispatched: {cause}")]
    VerificationNotDispatched { cause: Failure },
    #[error("current official provider contract could not be verified")]
    ProviderContractUnverified,
    #[error("local mock gateway state is unavailable")]
    MockUnavailable,
    #[error("{operation} was rejected: {reason}")]
    Rejected {
        operation: Operation,
        reason: Rejection,
    },
    #[error("{operation} has an indeterminate outcome: {cause}")]
    Indeterminate {
        operation: Operation,
        cause: Failure,
    },
}
