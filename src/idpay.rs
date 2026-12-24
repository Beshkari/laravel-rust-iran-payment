//! IDPay contract status. No payment driver or network operation is enabled.
//!
//! The official v1.1 merchant documentation and API host could not be retrieved
//! with a valid TLS connection. Historical examples do not establish the current
//! financial contract. See the Phase 5.3 report before enabling this provider.

/// First-party documentation that must be confirmed before integration.
pub const DOCUMENTATION_URL: &str = "https://idpay.ir/web-service/v1.1/";

/// Explicit blocker for callers investigating available providers.
pub fn require_verified_contract() -> Result<(), crate::GatewayError> {
    Err(crate::GatewayError::ProviderContractUnverified)
}

#[cfg(test)]
mod tests {
    #[test]
    fn unavailable_contract_fails_closed() {
        assert_eq!(
            super::require_verified_contract(),
            Err(crate::GatewayError::ProviderContractUnverified)
        );
    }
}
