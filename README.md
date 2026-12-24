# laravel-rust-iran-payment

An MIT-licensed Rust payment library with a framework-independent gateway API, checked integer Rial and Toman amounts, Zarinpal v4, Vandar v3, IranDargah v2, Zibal v1, AghayePardakht v2, PayPing v3, Sepal v1 and Pasargad Dorsa drivers, and optional Laravel Rust integration backed by SQLite or PostgreSQL.

## Installation

Use Rust 1.99 or later to install version 0.1.0 from crates.io.

```sh
cargo add laravel-rust-iran-payment@0.1.0
cargo add laravel-rust-iran-payment@0.1.0 --no-default-features
cargo add laravel-rust-iran-payment@0.1.0 --no-default-features --features postgres,dorsa
```

For a checkout of the source, use a Cargo path dependency. Adjust the path for the host project's location.

```toml
[dependencies]
laravel-rust-iran-payment = { path = "../laravel-rust-iran-payment", default-features = false, features = ["laravel", "sepal"] }
```

| Features | What they enable |
| --- | --- |
| No default features | Native amount and lifecycle types, gateway traits, and an in-memory mock |
| Default (`zarinpal`) | Native Zarinpal driver and HTTPS transport |
| `vandar`, `irandargah`, `zibal`, `aghayepardakht`, `payping`, `sepal`, `dorsa` | Independent native drivers. Enable the accounts your application uses. |
| `laravel` | Laravel Rust 0.3.0 integration with SQLite, migrations, and the bundled Zarinpal driver |
| `postgres` | The Laravel integration with both SQLite and PostgreSQL |
| `soap` | Standalone SOAP 1.1 and 1.2 transport for custom verified provider contracts |
| `idpay` | A diagnostic for the blocked IDPay configuration |

### Offline examples

Run the examples from a checkout after Cargo has fetched the dependencies.

```sh
cargo run --locked --no-default-features --example mock_checkout
cargo run --locked --example zarinpal_config
cargo run --locked --features laravel --example laravel_payments
```

The [native example](examples/mock_checkout.rs) creates and verifies a mock checkout and observes duplicate verification. The [Zarinpal configuration example](examples/zarinpal_config.rs) constructs a local client with a synthetic ID. The [Laravel example](examples/laravel_payments.rs) creates a disposable SQLite database, runs all four migrations, registers two mock accounts, and demonstrates callback verification, settlement, once-only outbox writes, and both automatic reconciliation and audited recovery.

## Native Rust payment flow

1. Establish the order and amount on your server. Use `Rial::new` or convert a positive `Toman` with `Rial::try_from`. Conversion checks for overflow and rejects fractional tomans in the reverse direction.
2. Build `CreatePayment` with a server-chosen HTTPS callback URL and call `PaymentGateway::create`. Store the returned payment ID and original Rial amount on your server before redirecting the buyer to the session URL.
3. Build `VerifyPayment::from_trusted_record` from that stored pair. For Zarinpal, parse the return query with `Callback::parse` and check `should_verify` against the stored request. Callback `Status=OK` is only a signal to call `verify`.
4. Fulfill an order only after server-side verification, with application-owned durable deduplication. On `AlreadyVerified`, reconcile against your records before making fulfillment decisions. Keep an ambiguous verification pending and reconcile the same stored payment. An ambiguous create needs investigation before any new attempt.

Select `ZarinpalConfig::sandbox` or `ZarinpalConfig::production` explicitly. Supply merchant credentials from application configuration. Keep redirect URLs, authority values, references, callback data and request fields out of logs. The core alone has no Laravel integration, database or fulfillment logic. The offline checks do not qualify the driver for live production use.

## Gateway support

The eight listed drivers are implemented and covered by deterministic offline fixtures. Live qualification remains specific to each merchant account. In this table, inquiry is read-only and amount units describe the create and verify requests.

| Gateway | Feature | Currency | Browser return | Additional operations |
| --- | --- | --- | --- | --- |
| Zarinpal v4 | `zarinpal` | Rial | GET | Inquiry, production reversal |
| Vandar v3 | `vandar` | Rial | GET | Inquiry. Verification is one-shot. |
| IranDargah v2 | `irandargah` | Rial | GET or POST form | Inquiry, non-forced cancellation |
| Zibal v1 | `zibal` | Rial | GET | Inquiry, optional corporate refunds |
| AghayePardakht v2 | `aghayepardakht` | Whole Toman | GET or POST form | Optional production inquiry. Verification is one-shot. |
| PayPing v3 | `payping` | Whole Toman | POST form with JSON data | Inquiry in Rial, cancellation, optional reversal |
| Sepal v1 | `sepal` | Rial | GET or POST form | Inquiry |
| Pasargad Dorsa | `dorsa` | Rial | Order-scoped GET | Inquiry, mandatory settlement, optional pre-confirmation reversal. Production configuration only. |

IDPay, SEP, Sadad, Behpardakht Mellat, Parsian and Sepehr are blocked pending authoritative current merchant contracts or checkout-correlation evidence. SOAP provides transport for custom verified provider contracts. [Merchant qualification](#merchant-qualification)

## Vandar and IranDargah

Enable the providers independently with `vandar` and `irandargah` (both may be enabled together). They implement the framework-independent `GatewayDriver` interface.

| Operation | Vandar | IranDargah |
| --- | --- | --- |
| Create and redirect | Yes | Yes |
| Callback | GET | GET or POST form |
| Verify original amount | Yes, one-shot | Yes, repeatable |
| Inquiry | Yes | Yes |
| Cancellation | Unsupported | Yes (production non-forced POST, sandbox PUT) |
| Separate settle, reverse, refund | Unsupported | Unsupported |
| Automatic verification recovery | Manual review | Enabled when reconciliation is configured |

Construct a client using credentials obtained from the provider. This example only validates local configuration.

```rust
use laravel_rust_iran_payment::{
    GatewayDriver, CreatePayment, Rial,
    vandar::{VandarConfig, VandarDriver},
    irandargah::{IranDargahConfig, IranDargahDriver},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let vandar = VandarDriver::new(VandarConfig::sandbox(
        &std::env::var("VANDAR_API_KEY")?,
    )?)?;
    let iran = IranDargahDriver::new(IranDargahConfig::sandbox(
        &std::env::var("IRANDARGAH_API_TOKEN")?,
    )?)?;

    let request = CreatePayment::new(
        Rial::new(250_000)?,
        "Purchase",
        "https://merchant.example/callback",
    )?.with_order_id("unique-checkout-001")?;

    // In a real checkout, choose exactly one driver, call create(&request)
    // and persist the returned authority and amount before redirect.
    assert!(!vandar.capabilities().repeatable_verification);
    assert!(iran.capabilities().repeatable_verification);
    assert_eq!(request.amount().get(), 250_000);
    Ok(())
}
```

For framework-independent payment code, the same driver handles creation and trusted callback verification. The host must persist the authority and amount from creation before redirecting, and use durable fulfillment deduplication.

```rust
use laravel_rust_iran_payment::{
    CallbackRequest, CreatePayment, DriverError, GatewayDriver, PaymentSession,
    VerificationReceipt, VerifyPayment,
};

async fn create_checkout(
    driver: &dyn GatewayDriver,
    request: &CreatePayment,
) -> Result<PaymentSession, DriverError> {
    driver.create(request).await
}

async fn verify_callback(
    driver: &dyn GatewayDriver,
    callback: CallbackRequest<'_>,
    trusted: &VerifyPayment,
) -> Result<Option<VerificationReceipt>, DriverError> {
    if driver.validate_callback(callback, trusted)? {
        return driver.verify(trusted).await.map(Some);
    }
    Ok(None)
}
```

With a standalone IranDargah driver, provide a unique checkout order ID and retain it across an interrupted call. The persistent manager generates its own stable provider order ID per checkout. A Vandar sandbox key must be obtained from Vandar and uses the documented IPG host. Configure Vandar with merchant-paid fees so both authenticated amounts can match the original checkout. IranDargah has distinct test and production token prefixes and hosts. Sandbox amounts are limited to 10,000,000 Rial. Use `with_signing_secret` when IranDargah terminal signing is enabled. Both drivers accept bounded timeouts through `with_timeout`. Both require callback domains registered with the terminal. IranDargah also documents a browser Referer check on redirection.

See the official [Vandar IPG v3](https://vandarpay.github.io/docs/ipg/) and [IranDargah v2](https://docs.irandargah.com/) merchant API specifications.

## Zibal and AghayePardakht

Enable the independent Cargo features `zibal` and `aghayepardakht`. Both implement the same object-safe `GatewayDriver` interface.

| Operation | Zibal | AghayePardakht |
| --- | --- | --- |
| Create and redirect | Yes | Yes |
| Callback | GET | GET or POST form |
| Verify original amount | Rial | Whole Toman |
| Inquiry | Yes | Optional production account credentials |
| Duplicate verification recovery | Authenticated inquiry after code 201 | Manual review after code 2 |
| Full and partial refund | Optional production corporate account | Unsupported |
| Separate reversal, settlement, cancellation | Unsupported | Unsupported |

```rust
use laravel_rust_iran_payment::{
    CreatePayment, GatewayDriver, Rial,
    zibal::{ZibalConfig, ZibalDriver},
    aghayepardakht::{AghayePardakhtConfig, AghayePardakhtDriver},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let zibal = ZibalDriver::new(ZibalConfig::sandbox())?;
    let aghaye = AghayePardakhtDriver::new(AghayePardakhtConfig::sandbox())?;
    let order = CreatePayment::new(
        Rial::new(250_000)?,
        "Purchase",
        "https://merchant.example/callback",
    )?.with_order_id("checkout-001")?;

    assert_eq!(order.amount().get(), 250_000);
    assert!(zibal.capabilities().repeatable_verification);
    assert!(!aghaye.capabilities().repeatable_verification);
    Ok(())
}
```

These constructors configure the providers' documented test credentials and send no requests. In production, use `ZibalConfig::production(merchant)` or `AghayePardakhtConfig::production(pin)`. The persistent manager generates a stable provider order identifier for each checkout. The application must retain the original server-owned Rial amount. AghayePardakht rejects fractional-Toman amounts and requires a whole-Toman amount from 1,000 to 400,000,000.

Zibal uses the standard IPG flow. For production refunds, call `with_refunds(account_id, api_token)` to configure the corporate account and the platform Bearer token. A refund registration can be asynchronous. The driver reports success only after matching confirmed refund IDs and amounts, and leaves pending results for manual review. Its reversal option falls back to refunds, so the driver does not advertise an independent reversal operation.

AghayePardakht optionally supports `with_inquiry_credentials(account, code)` for the separate production inquiry API. Inquiry cannot authorize fulfillment. The successful verify response authenticates the submitted amount and transaction ID. It contains no bank reference, so retain the gateway transaction ID as the reference. The callback tracking number is untrusted. A previously verified response requires manual review because the duplicate response does not return the amount.

Official merchant contracts are available from [Zibal IPG](https://help.zibal.ir/ipg/), [Zibal platform](https://help.zibal.ir/platform/), and [AghayePardakht](https://aqayepardakht.ir/api/).

## PayPing and Sepal

Enable the optional Cargo features `payping` and `sepal`. IDPay's current merchant documentation could not be retrieved over verified TLS. Its optional `idpay` feature exposes the contract blocker and Laravel rejects any IDPay account configuration.

| Operation | PayPing v3 | Sepal v1 |
| --- | --- | --- |
| Create / redirect | Yes | Yes |
| Callback | POST form with JSON data field | GET query or POST form |
| Server-side verify / safe repeat | Yes, authenticated report and original amount | Yes, authenticated invoice inquiry |
| Inquiry | Yes | Yes |
| Cancel | Untouched payment links | Unsupported |
| Reverse | Full reversal, opt-in and subject to provider window | Unsupported |
| Refund / explicit settlement | Unsupported | Unsupported |
| Test environment | Provider-issued test token on the same host | Separate sandbox path and test key |
| Remote qualification | Pending | Pending |

```rust
use laravel_rust_iran_payment::{
    payping::{PayPingConfig, PayPingDriver},
    sepal::{SepalConfig, SepalDriver},
};

fn configure(test_token: &str, test_key: &str) -> Result<(), laravel_rust_iran_payment::GatewayError> {
    let _payping = PayPingDriver::new(PayPingConfig::sandbox(test_token)?)?;
    let _sepal = SepalDriver::new(SepalConfig::sandbox(test_key)?)?;
    Ok(())
}
```

The standalone API requires a unique checkout order ID in `CreatePayment::with_order_id` and the same persisted trusted ID in `VerifyPayment::with_order_id`. Store the original Rial amount and returned authority before redirecting. The Laravel manager supplies this identifier automatically and uses it for later correlation, including recovery. Pass the original callback as `CallbackRequest` for provider validation, then verify server-side. Callback and inquiry responses alone cannot fulfill orders.

PayPing sends integer Tomans for creation and verification. Its v3 report detail documents the amount in Rials. The driver requires whole Tomans and caps the original Rial amount to the report's signed 32-bit range so it can reliably validate the report. The authoritative payment reference comes from the authenticated report, including during reconciliation. PayPing documents a 10-minute verification window, so the application must verify promptly and configure a suitable reconciliation schedule. A fee arrangement that causes the reported original amount to differ from the trusted gross amount requires qualification before use. The `with_reversal(true)` option enables link creation with reversal eligibility and the documented full reversal within 30 minutes. Cancellation is limited to links not yet transferred to a bank. An uncertain financial mutation must be manually resolved.

PayPing's published API specifies test tokens but no distinct sandbox hostname or token introspection contract. Supply a genuine provider-issued test token to `sandbox` and use a separate account identity. Sepal has a different sandbox base path and integer Rial amounts starting at 100,000. The redirect to Sepal must preserve the merchant Referrer header as required by its browser gateway documentation. Sepal v2 terminal selection is not included.

Official contract references include the [PayPing merchant API](https://docs.payping.ir/), its [OpenAPI specification](https://statics.payping.ir/openapi.json), and the [Sepal merchant API](https://sepal.ir/docs).

## Pasargad Electronic Payment (Dorsa)

The optional `dorsa` driver implements the official ordinary-purchase REST flow. Each production terminal has a provider-assigned base path (dorsa1, dorsa2, dorsa3 or nvcservice), terminal number, username, password and merchant HTTPS origin. It uses integer Rial amounts. The current guide does not specify a sandbox or universal amount range; terminal-specific restrictions apply.

| Operation | Dorsa |
| --- | --- |
| Create / redirect | Ordinary purchase, fixed Shaparak host |
| Callback | GET query with merchant invoice |
| Verify / repeat | Authenticated invoice and urlId inquiry, detailed verification receipt |
| Inquiry | Authenticated checkout status, amount and identities |
| Final confirmation | Explicit confirm; required before fulfillment |
| Reverse | Opt in if the terminal contract permits reversal, before final confirmation |
| Cancellation / refund | Unsupported |
| Sandbox / live qualification | No documented isolated sandbox; remote qualification pending |

```rust
use laravel_rust_iran_payment::dorsa::{DorsaConfig, DorsaDriver, DorsaEndpoint};

fn configure(username: &str, password: &str) -> Result<(), laravel_rust_iran_payment::GatewayError> {
    let config = DorsaConfig::production(
        DorsaEndpoint::Dorsa1,
        12345678, // provider-assigned terminal
        username,
        password,
        "https://merchant.example",
    )?;
    let _driver = DorsaDriver::new(config)?;
    Ok(())
}
```

The standalone API requires a unique checkout invoice in `CreatePayment::with_order_id` and the same trusted invoice in `VerifyPayment::with_order_id`. The manager supplies this identifier automatically. Store the returned urlId and original amount before redirecting. Make the callback URL resolve to the original local order through an application-owned opaque routing identifier. Dorsa returns the merchant invoice rather than the urlId in its callback, so use `PaymentManager::handle_callback` or `handle_callback_request` with that trusted local order key. The general authority-based callback handler is unavailable for Dorsa. Validate callbacks and perform server-side verification with the original amount. The browser link must preserve the registered merchant Referrer under the provider's documented policy.

Dorsa verification records a provisionally verified payment. Reversal is available before final confirmation for qualified terminals. The library requires explicit `manager.settle(order_key, operation_key)` to call the provider's irreversible confirm endpoint. Only then can `fulfill_once` succeed. Local Settled denotes final PSP confirmation and the resulting entitlement to Shaparak settlement. Actual bank-account credit follows the clearing cycle. A duplicate confirm is accepted only with an authenticated observation matching the original checkout and confirmed state. Use an opt-in `with_reversal(true)` only for terminals whose contract allows reversal. Reversal is restricted to verified, unconfirmed payments. Ambiguous confirmation or reversal requires manual review.

The provider's guide gives different verification deadlines in different sections. Use the more conservative 10-minute maximum and the terminal-specific agreement, and verify promptly. The optional cardholder identity checks (requiring mobile or national code), split payments and post-confirmation refunds requiring the full card number are outside this driver.

The official [Dorsa merchant specification](https://github.com/pep-ipg/Dorsa-IPG-pasargad/tree/34522ae28ec82b031f0fa17f5760357edc84b63f/docs) and [technical guide 28.0](https://pep.co.ir/wp-content/uploads/2024/01/Parsa-IPG-2.pdf) describe the PSP flow. Saman SEP's v3.6 verification response omits the reservation number and token, and the optional session-key binding leaves checkout correlation unconfirmed. Sadad requires a verified current merchant contract. Both candidates remain disabled.

## Native SOAP transport

The optional `soap` feature supplies a framework-independent document-literal SOAP 1.1 and 1.2 transport for custom drivers with verified merchant contracts. It shares the existing HTTPS-only client, TLS validation, timeouts, disabled HTTP retries and redirects, and 64 KiB response bound. The XML layer uses expanded element names, escapes scalar values, rejects DTDs and external entities, and bounds nesting and node counts. SOAP faults expose a typed standard classification and HTTP status with redacted provider details.

For a sibling checkout, enable the feature in the host application's manifest.

```toml
laravel-rust-iran-payment = { path = "../laravel-rust-iran-payment", default-features = false, features = ["soap"] }
```

Construct a `SoapClient` with the verified fixed HTTPS endpoint and explicit `SoapVersion`, and use `SoapRequest`, `SoapName` and `SoapElement` for the provider's documented wire models. The client sends once and requires the expected expanded response name. A transport failure or fault is an uncertain financial outcome unless the verified provider contract establishes otherwise.

The Behpardakht Mellat, Parsian and Sepehr configurations remain blocked pending merchant contracts that establish authenticated checkout correlation, amount verification and final financial status.

## Local validation

Run the reusable suite from the checkout using PowerShell 7, Rust 1.99, cargo-audit and a running Docker engine.

```powershell
pwsh -File scripts/validate.ps1
```

The script checks formatting, strict Clippy, SQLite and real PostgreSQL all-feature tests, the standalone core, each individual provider feature and SOAP transport, baseline database features, Rustdoc and Cargo Audit. It creates a disposable PostgreSQL 17 container bound to loopback and removes that container when finished. To use an existing **dedicated test database**, supply its URL with `-PostgresUrl`. The tests create isolated schemas. Do not supply a production database.

Use `-Offline` for locked, cached Cargo builds. If cargo-audit is installed outside PATH, pass its executable path using `-AuditExecutable`. By default the audit verifies the current RustSec Git revision and scans an isolated snapshot with Cargo Audit under a 120-second deadline. It checks every locked crates.io version and checksum against the live official sparse index using two 12-second attempts, with a fallback to the current official Git index at a verified revision. Missing, yanked, mismatched or unverifiable entries fail validation. The advisory snapshot is retained in the operating system's temporary directory. Run just this security check with `pwsh -File scripts/audit.ps1`. The explicit `-AdvisoryCacheOnly` option scans the cached advisories and reports that live registry yank checking is skipped. Required checks stop the script with a nonzero exit code on failure.

Validation runs locally. The crate and its feature-gated dependencies retain the license terms in their respective manifests. See the [security policy](SECURITY.md).

## Laravel Rust integration

Enable `laravel` for the existing SQLite integration or `postgres` to enable both backends. Both features use Laravel Rust `=0.3.0`. Register `PaymentServiceProvider::default()` through `with_providers`, then resolve `Inject<PaymentManager>` in an application handler. The selected Laravel connection's URL determines the backend. Set `PAYMENT_DB_CONNECTION` when payments use a named connection.

```rust
use laravel::{Application, container::Inject};
use laravel_rust_iran_payment::laravel::{PaymentManager, PaymentServiceProvider};

fn app() -> Application {
    Application::configure()
        .with_providers(|providers| {
            providers.add(PaymentServiceProvider::default());
        })
        .create()
}

async fn ready(_: Inject<PaymentManager>) -> &'static str {
    "payment service configured"
}
```

This section assumes a host app that already uses Laravel Rust. In its manifest, declare the framework as `laravel = { package = "laravel-rust", version = "=0.3.0", default-features = false }` if it is not already configured.

### SQLite

The existing file-backed configuration and migration history remain valid.

```dotenv
DB_CONNECTION=payments
DATABASE_URL=sqlite:payments.sqlite?mode=rwc&busy_timeout=5000
PAYMENT_DB_CONNECTION=payments
PAYMENT_ZARINPAL_GATEWAYS=zarin_test
PAYMENT_DEFAULT_GATEWAY=zarin_test
PAYMENT_ZARIN_TEST_ENVIRONMENT=sandbox
PAYMENT_ZARIN_TEST_MERCHANT_ID=00000000-0000-4000-8000-000000000001
```

### PostgreSQL

Enable the `postgres` feature and inject the database URL through the application's secret configuration. Use the same named connection for the payment manager and migration command.

```dotenv
DB_CONNECTION=payments
PAYMENT_DB_CONNECTION=payments
DATABASE_URL=postgresql://payments@db.example.internal:5432/payments?sslmode=verify-full
```

Supply the authenticated URL and trusted certificates through the application's database configuration. The production database role and schema should be configured before migrating.

### Migrations

Run pending migrations against the same writer the payment manager will use. Start the workers after the schema and indexes are in place. Pass the options to your own Laravel application's console entry point. Production Laravel requires confirmation or the explicit `--force` flag.

```sh
cargo run --locked --bin your_laravel_app -- migrate --database payments
```

The provider registers the migrations included with the crate. A new PostgreSQL connection receives the same logical schema. The offline example exercises the same registrations by running the framework migrator against a temporary SQLite database.

Configure each provider name in `PAYMENT_ZARINPAL_GATEWAYS` independently. Production terminals require an explicit production setting and a merchant ID from trusted server configuration.

### Multiple payment providers

Enable the selected provider features in addition to `laravel` (SQLite) or `postgres`. Each account has a named configuration. Set the stable, nonsecret account ID to the merchant's terminal identity. Preserve it when rotating credentials for the same terminal, and change it when the terminal changes. Values below are illustrative and should be injected from your secret configuration.

```dotenv
PAYMENT_VANDAR_GATEWAYS=vandar_test,vandar_live
PAYMENT_VANDAR_TEST_ENVIRONMENT=sandbox
PAYMENT_VANDAR_TEST_ACCOUNT_ID=terminal-v-test
PAYMENT_VANDAR_TEST_API_KEY=<provider-issued-test-key>
PAYMENT_VANDAR_LIVE_ENVIRONMENT=production
PAYMENT_VANDAR_LIVE_ACCOUNT_ID=terminal-v-live
PAYMENT_VANDAR_LIVE_API_KEY=<provider-issued-live-key>

PAYMENT_IRANDARGAH_GATEWAYS=iran_test
PAYMENT_IRAN_TEST_ENVIRONMENT=sandbox
PAYMENT_IRAN_TEST_ACCOUNT_ID=terminal-i-test
PAYMENT_IRAN_TEST_API_TOKEN=<provider-issued-idg_test-token>
PAYMENT_IRAN_TEST_CALLBACK_METHOD=POST
PAYMENT_IRAN_TEST_TIMEOUT_SECONDS=15
PAYMENT_DEFAULT_GATEWAY=iran_test
```

Set `PAYMENT_<NAME>_SIGNING_SECRET` for IranDargah terminals with HMAC signing. Set `PAYMENT_<NAME>_TIMEOUT_SECONDS` for either provider to override the default 15 seconds (positive, at most 60). IranDargah's callback method is POST by default, or GET when configured. The application may also configure `PaymentConfig::vandar` and `PaymentConfig::irandargah` using `NamedVandar::new` and `NamedIranDargah::new`. All providers use the same persistent checkout, operation journal and fulfillment API.

For the new providers, enable `zibal` and `aghayepardakht` alongside `laravel` or `postgres`. Test environments use the documented fixed test credentials. Production values must come from the server's secret configuration.

```dotenv
PAYMENT_ZIBAL_GATEWAYS=zibal_test,zibal_live
PAYMENT_ZIBAL_TEST_ENVIRONMENT=sandbox
PAYMENT_ZIBAL_TEST_ACCOUNT_ID=terminal-z-test
PAYMENT_ZIBAL_LIVE_ENVIRONMENT=production
PAYMENT_ZIBAL_LIVE_ACCOUNT_ID=terminal-z-live
PAYMENT_ZIBAL_LIVE_MERCHANT_ID=<merchant-credential>
PAYMENT_AGHAYEPARDAKHT_GATEWAYS=aghaye_test
PAYMENT_AGHAYE_TEST_ENVIRONMENT=sandbox
PAYMENT_AGHAYE_TEST_ACCOUNT_ID=terminal-a-test
PAYMENT_AGHAYE_TEST_CALLBACK_METHOD=GET
PAYMENT_DEFAULT_GATEWAY=zibal_test
```

The optional production Zibal refund configuration accepts both `PAYMENT_<NAME>_REFUND_ACCOUNT_ID` and `PAYMENT_<NAME>_REFUND_API_TOKEN`. AghayePardakht production requires `PAYMENT_<NAME>_PIN`. Supply both `PAYMENT_<NAME>_INQUIRY_ACCOUNT` and `PAYMENT_<NAME>_INQUIRY_CODE` to enable production inquiry. Both drivers support the bounded timeout setting. Keep account identity stable when rotating credentials and use different account IDs when changing terminals. Programmatic configuration is available through `NamedZibal` and `NamedAghayePardakht`.

For PayPing and Sepal, enable their corresponding features and configure independent named accounts.

```dotenv
PAYMENT_PAYPING_GATEWAYS=payping_test,payping_live
PAYMENT_PAYPING_TEST_ENVIRONMENT=sandbox
PAYMENT_PAYPING_TEST_ACCOUNT_ID=payping-test-terminal
PAYMENT_PAYPING_TEST_API_TOKEN=your-provider-test-token
PAYMENT_PAYPING_LIVE_ENVIRONMENT=production
PAYMENT_PAYPING_LIVE_ACCOUNT_ID=payping-live-terminal
PAYMENT_PAYPING_LIVE_API_TOKEN=your-provider-live-token
PAYMENT_PAYPING_LIVE_ENABLE_REVERSAL=false
PAYMENT_SEPAL_GATEWAYS=sepal_test
PAYMENT_SEPAL_TEST_ENVIRONMENT=sandbox
PAYMENT_SEPAL_TEST_ACCOUNT_ID=sepal-test-terminal
PAYMENT_SEPAL_TEST_API_KEY=your-test-key
PAYMENT_SEPAL_TEST_CALLBACK_METHOD=POST
PAYMENT_DEFAULT_GATEWAY=sepal_test
```

Both accept `PAYMENT_<NAME>_TIMEOUT_SECONDS` (1–60); Sepal accepts GET or POST callback selection and PayPing accepts true or false reversal policy. Programmatic configuration is available through `NamedPayPing` and `NamedSepal`. Account IDs are nonsecret stable merchant identities. Rotate credentials independently of them.

Enable the optional Dorsa feature together with the Laravel or PostgreSQL feature for an ordinary, production-only direct PSP terminal.

```dotenv
PAYMENT_DORSA_GATEWAYS=dorsa_main
PAYMENT_DORSA_MAIN_ENVIRONMENT=production
PAYMENT_DORSA_MAIN_ACCOUNT_ID=your-stable-terminal-identity
PAYMENT_DORSA_MAIN_ENDPOINT=dorsa1
PAYMENT_DORSA_MAIN_TERMINAL_NUMBER=12345678
PAYMENT_DORSA_MAIN_USERNAME=your-provider-username
PAYMENT_DORSA_MAIN_PASSWORD=your-provider-password
PAYMENT_DORSA_MAIN_MERCHANT_ORIGIN=https://merchant.example
PAYMENT_DORSA_MAIN_ENABLE_REVERSAL=false
PAYMENT_DEFAULT_GATEWAY=dorsa_main
```

The account binding includes the explicit nonsecret account ID, provider-assigned endpoint and terminal number. Credentials can rotate without changing the existing checkout identity. Optional TIMEOUT_SECONDS is bounded to 1–60 seconds. Only the production environment is accepted for Dorsa. Programmatic configuration is available through `NamedDorsa`. The SEP and Sadad account lists fail configuration until their safe contracts are confirmed.

### Checkout and callbacks

Use one globally unique order key for each payment intent. Call `prepare` to reserve it or `create` to submit its initial attempt. Redirect a pending checkout with `PaymentManager::redirect`. Query the intent with `intent` and inspect individual attempts and authorities with `checkout_attempts`.

Send a known order key and a raw GET query to `handle_callback`. For form or JSON POST callbacks, call `handle_callback_request` with the original payload and headers. Custom drivers can extract an authority for `handle_gateway_callback` when the trusted route selects the configured gateway. The manager correlates the authority with the active checkout and asks the driver to verify the original amount. Callback fields and read-only inquiry responses cannot authorize fulfillment.

Authorize checkout and status APIs in the host app. Apply ingress limits before buffering callbacks. Managed callbacks allow up to 64 KiB of payload, 128 headers, and 16 KiB of combined header name/value bytes. Keep the order key and amount in server-owned storage.

When a checkout is definitively failed, cancelled or expired, use `start_attempt` with a new stable checkout key and the original creation parameters. An uncertain checkout must be recovered or conclusively closed first.

### Financial operations

Custom drivers implement the operations they support and advertise them with `GatewayOperations`. The manager offers `inquiry`, `settle`, `reverse`, `refund` and `cancel_payment`. Use a stable operation key for each business instruction. Resubmitting the same key returns the journal record, including when a request is still in flight. Inspect its outcome before making a business decision. A timed-out or interrupted mutation leaves the checkout uncertain until an operator records authoritative evidence with `resolve_operation`.

Call `fulfill_once` after verification, or after settlement when the checkout requires it. Write local fulfillment records or an outbox message through the supplied database transaction. Deduplicate outbox delivery in the consumer. Resolve ambiguous provider results using authenticated, checkout-specific evidence.

```rust
use laravel_rust_iran_payment::laravel::{AttemptOutcome, PaymentError, PaymentManager};

async fn confirm_settlement(
    payments: &PaymentManager,
    order_key: &str,
    stable_operation_key: &str,
) -> Result<bool, PaymentError> {
    let receipt = payments.settle(order_key, stable_operation_key).await?;
    Ok(receipt.outcome == AttemptOutcome::Succeeded)
}
```

Use this flow only for settlement-capable accounts. After confirmation, call `fulfill_once` with the application transaction work. Follow the [settlement-policy rollout](#settlement-policy-changes) when changing this requirement.

The Zarinpal driver supports creation, verified-amount verification and read-only inquiry. The production configuration also allows documented reversal within the provider's window and requires the merchant terminal's server IP to be configured. Its API has no enabled settlement, refund or cancellation driver methods in this library. [Zarinpal inquiry](https://www.zarinpal.com/docs/paymentGateway/otherMethods/Inquiry) · [Zarinpal reversal](https://www.zarinpal.com/docs/paymentGateway/moreFeatures/reverse)

## Durable reconciliation

Reconciliation is disabled by default. Enable it through the payment configuration after applying the pending migrations to the selected SQLite or PostgreSQL writer.

```dotenv
PAYMENT_RECONCILIATION_ENABLED=true
PAYMENT_RECONCILIATION_BATCH_SIZE=50
PAYMENT_RECONCILIATION_CONCURRENCY=4
PAYMENT_RECONCILIATION_INTERVAL=10
PAYMENT_RECONCILIATION_MIN_AGE=60
PAYMENT_RECONCILIATION_LEASE=90
PAYMENT_RECONCILIATION_TIMEOUT=20
PAYMENT_RECONCILIATION_MAX_ATTEMPTS=8
PAYMENT_RECONCILIATION_BACKOFF=15
PAYMENT_RECONCILIATION_MAX_BACKOFF=900
PAYMENT_RECONCILIATION_RATE=1
PAYMENT_RECONCILIATION_GATEWAY_RATES=zarinpal=2
```

All durations are in seconds. Use the same rate policy for aliases of the same provider account. A zero rate interval disables worker rate throttling for that account. The optional named overrides use gateway configuration names.

```sh
cargo run --locked --bin your_laravel_app -- payment:reconcile
cargo run --locked --bin your_laravel_app -- payment:reconcile --continuous
```

Select the same database feature and configuration as the host application. The single command runs a bounded discovery and execution batch. Continuous execution drains the current batch on shutdown. Multiple processes coordinate through the database.

The worker uses inquiry as an observational hint when supported, then verifies with the stored authority and original amount only for a driver declaring repeatable verification. Uncertain creations and financial mutations enter manual review. Applications can inject `Reconciler`, page through `reviews`, and use `resolve_review` with an authenticated operator identity and authoritative evidence. The decision and its audit record commit together. Fulfillment remains the application's responsibility.

## Merchant qualification

- Confirm the merchant agreement, terminal version, registered callback domains, IP requirements, amount units and limits, and enabled operations for each account. Keep account bindings stable across credential rotation and distinct across environments.
- Qualify creation, callback correlation, verification, duplicate handling, and any enabled settlements, cancellations, reversals or refunds. Include provider timeouts, interrupted requests and clearing evidence. Dorsa bank credit follows the clearing cycle after final provider confirmation.
- Verify database access, PostgreSQL TLS, backups and recovery. Set ingress limits before buffering callbacks, restrict payment and operator routes, protect credentials and record unresolved operations for review.

### Settlement-policy changes

Pause affected payment processing and drain instances using the former policy. Back up the writer and inventory affected open, provisionally verified and fulfilled checkouts with their journal entries. Reconcile pre-upgrade payments against authenticated PSP records and the active transaction row. Obtain required settlement before fulfilling open checkouts and audit already-fulfilled cases with the merchant. Deploy the same policy and stable account binding to every instance before resuming processing. A stricter instance records the requirement when it takes the applicable checkout lock, so the rollout must prevent weaker instances from acting before the stricter policy is recorded.

## Known limitations

- The core does not store orders or run fulfillment. The Laravel integration persists checkout and operation records, while the host owns authorization, manual recovery evidence and outbox delivery.
- Provider capabilities vary by environment, account and contract. Ambiguous creation and non-repeatable financial mutations require authoritative recovery. The manager never resends them automatically.
- SOAP requires a verified provider contract and a trusted endpoint. Direct PSP candidates with incomplete authoritative contracts fail closed.
- The package's offline results cover implementation and packaging. Deployment and real merchant qualification remain separate gates.
