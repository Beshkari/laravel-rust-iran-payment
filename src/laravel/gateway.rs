use super::PaymentError;
use crate::{GatewayCapabilities, GatewayDriver, GatewayOperations};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Default)]
pub struct GatewayRegistry {
    entries: BTreeMap<String, Entry>,
}

#[derive(Clone)]
pub(crate) struct Entry {
    pub(crate) account_binding: String,
    pub(crate) driver: Arc<dyn GatewayDriver>,
}

impl GatewayRegistry {
    /// Use a stable, nonsecret account binding that changes when the provider account changes.
    pub fn register(
        &mut self,
        name: &str,
        account_binding: &str,
        driver: impl GatewayDriver,
    ) -> Result<(), PaymentError> {
        if !valid_name(name)
            || account_binding.is_empty()
            || account_binding.len() > 160
            || !account_binding
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(PaymentError::InvalidConfiguration);
        }
        let operations = driver.operations();
        if (operations.partial_refunds && !operations.refund)
            || (operations.settlement_required && !operations.settle)
        {
            return Err(PaymentError::InvalidConfiguration);
        }
        if self.entries.contains_key(name) {
            return Err(PaymentError::DuplicateGateway);
        }
        self.entries.insert(
            name.to_owned(),
            Entry {
                account_binding: account_binding.to_owned(),
                driver: Arc::new(driver),
            },
        );
        Ok(())
    }

    pub fn capabilities(&self, name: &str) -> Option<GatewayCapabilities> {
        self.entries
            .get(name)
            .map(|entry| entry.driver.capabilities())
    }

    pub fn operations(&self, name: &str) -> Option<GatewayOperations> {
        self.entries
            .get(name)
            .map(|entry| entry.driver.operations())
    }

    pub(crate) fn get(&self, name: &str) -> Result<&Entry, PaymentError> {
        self.entries
            .get(name)
            .ok_or(PaymentError::GatewayNotConfigured)
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
