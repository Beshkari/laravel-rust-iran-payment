# Changelog

## 0.1.0 — Unreleased

- Added native Rust drivers for Zarinpal, Vandar, IranDargah, Zibal, AghayePardakht, PayPing, Sepal and Pasargad Dorsa.
- Added checked Rial and Toman amounts, an asynchronous gateway interface and an in-memory mock for offline checkout.
- Added optional Laravel Rust 0.3.0 integration with SQLite and PostgreSQL migrations, named accounts, a durable operation journal, once-only fulfillment and reconciliation.
- Added opt-in SOAP 1.1 and 1.2 transport with bounded XML parsing. The README records the contracts still needed for blocked providers.
- Hardened settlement-policy fencing across competing manager instances, provider error classification, callback limits and Dorsa receipt decoding.
- Packaged the database migrations and offline examples. Merchant deployment and live qualification have their own acceptance gates.
