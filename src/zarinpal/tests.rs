use super::*;
use crate::{Rial, Toman};
use serde_json::{Value, json};
use std::sync::Mutex;

const MERCHANT: &str = "00000000-0000-4000-8000-000000000001";
const SANDBOX_AUTHORITY: &str = "S00000000000000000000000000000000001";
const LIVE_AUTHORITY: &str = "A00000000000000000000000000000000001";

struct Fake {
    reply: Mutex<Option<Result<Response, Failure>>>,
    calls: Mutex<Vec<(String, Value)>>,
}

impl Fake {
    fn new(response: Result<Response, Failure>) -> Self {
        Self {
            reply: Mutex::new(Some(response)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn json(status: u16, value: Value) -> Self {
        Self::new(Ok(Response {
            status: StatusCode::from_u16(status).unwrap(),
            body: serde_json::to_vec(&value).unwrap(),
        }))
    }
}

impl Transport for Fake {
    async fn post(
        &self,
        endpoint: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<Response, Failure> {
        self.calls
            .lock()
            .unwrap()
            .push((endpoint.into(), serde_json::to_value(body).unwrap()));
        self.reply
            .lock()
            .unwrap()
            .take()
            .expect("a single gateway attempt")
    }
}

fn order() -> CreatePayment {
    let rials = Rial::try_from(Toman::new(25_000).unwrap()).unwrap();
    CreatePayment::new(
        rials,
        "Synthetic order",
        "https://shop.example/callback?order=4",
    )
    .unwrap()
}

fn record(authority: &str) -> VerifyPayment {
    VerifyPayment::from_trusted_record(PaymentId::parse(authority).unwrap(), order().amount())
}

#[tokio::test]
async fn environments_send_canonical_rials_and_use_official_hosts() {
    for (config, authority, host) in [
        (
            ZarinpalConfig::sandbox(MERCHANT).unwrap(),
            SANDBOX_AUTHORITY,
            "https://sandbox.zarinpal.com",
        ),
        (
            ZarinpalConfig::production(MERCHANT).unwrap(),
            LIVE_AUTHORITY,
            "https://payment.zarinpal.com",
        ),
    ] {
        let reply = Fake::json(
            200,
            json!({"data":{"code":100,"authority":authority}, "errors":[]}),
        );
        let session = create(&config, &reply, &order()).await.unwrap();
        assert_eq!(session.payment_id().as_str(), authority);
        assert_eq!(
            session.redirect_url().as_str(),
            format!("{host}/pg/StartPay/{authority}")
        );
        assert_eq!(
            reply.calls.lock().unwrap().as_slice(),
            &[(
                format!("{host}/pg/v4/payment/request.json"),
                json!({"amount":250000,"currency":"IRR","description":"Synthetic order",
                   "callback_url":"https://shop.example/callback?order=4","merchant_id":MERCHANT})
            )]
        );

        let reply = Fake::json(
            200,
            json!({"data":{"code":100,"ref_id":201,"card_pan":"discarded"}, "errors":[]}),
        );
        let result = verify(&config, &reply, &record(authority)).await.unwrap();
        assert!(matches!(result, Verification::Verified { reference } if reference.get() == 201));
        assert_eq!(
            reply.calls.lock().unwrap().as_slice(),
            &[(
                format!("{host}/pg/v4/payment/verify.json"),
                json!({"amount":250000,"authority":authority,"merchant_id":MERCHANT})
            )]
        );
    }
}

#[tokio::test]
async fn verification_distinguishes_duplicates_rejections_and_ambiguity() {
    let config = ZarinpalConfig::sandbox(MERCHANT).unwrap();
    let request = record(SANDBOX_AUTHORITY);
    let duplicate = Fake::json(200, json!({"data":{"code":101}, "errors":[]}));
    assert_eq!(
        verify(&config, &duplicate, &request).await,
        Ok(Verification::AlreadyVerified { reference: None })
    );
    let mismatch = Fake::json(
        422,
        json!({"data":[], "errors":{"code":-50,"message":"never surface this"}}),
    );
    assert_eq!(
        verify(&config, &mismatch, &request).await,
        Err(GatewayError::Rejected {
            operation: Operation::Verify,
            reason: Rejection::AmountMismatch
        })
    );
    let unknown = Fake::json(200, json!({"data":[], "errors":{"code":-52}}));
    assert_eq!(
        verify(&config, &unknown, &request).await,
        Err(indeterminate(Operation::Verify, Failure::ProviderInternal))
    );
    let timeout = Fake::new(Err(Failure::Timeout));
    assert_eq!(
        verify(&config, &timeout, &request).await,
        Err(indeterminate(Operation::Verify, Failure::Timeout))
    );
    assert_eq!(timeout.calls.lock().unwrap().len(), 1);
    let wrong = Fake::new(Err(Failure::Transport));
    assert_eq!(
        verify(&config, &wrong, &record(LIVE_AUTHORITY)).await,
        Err(GatewayError::WrongEnvironment)
    );
    assert!(wrong.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ambiguous_creates_are_never_retried() {
    let config = ZarinpalConfig::sandbox(MERCHANT).unwrap();
    let cases = [
        (Fake::new(Err(Failure::Transport)), Failure::Transport),
        (Fake::new(Err(Failure::Timeout)), Failure::Timeout),
        (
            Fake::json(500, json!({"data":[], "errors":{"code":-9}})),
            Failure::HttpStatus(500),
        ),
        (
            Fake::json(307, json!({"data":[], "errors":[]})),
            Failure::HttpStatus(307),
        ),
        (
            Fake::json(200, json!({"data":{"code":100}, "errors":[]})),
            Failure::InvalidResponse,
        ),
        (
            Fake::json(
                200,
                json!({"data":{"code":100,"authority":LIVE_AUTHORITY}, "errors":[]}),
            ),
            Failure::InvalidResponse,
        ),
        (
            Fake::json(
                200,
                json!({"data":{"code":100,"authority":SANDBOX_AUTHORITY}, "errors":{"code":-9}}),
            ),
            Failure::InvalidResponse,
        ),
    ];
    for (fake, failure) in cases {
        assert_eq!(
            create(&config, &fake, &order()).await.unwrap_err(),
            indeterminate(Operation::Create, failure)
        );
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn first_success_requires_reference() {
    let config = ZarinpalConfig::sandbox(MERCHANT).unwrap();
    let fake = Fake::json(200, json!({"data":{"code":100,"ref_id":0}, "errors":[]}));
    assert_eq!(
        verify(&config, &fake, &record(SANDBOX_AUTHORITY)).await,
        Err(indeterminate(Operation::Verify, Failure::InvalidResponse))
    );
}

#[tokio::test]
async fn phase71_uncertain_creation_and_conflicting_verification_never_report_success_or_rejection()
{
    let config = ZarinpalConfig::sandbox(MERCHANT).unwrap();
    for (status, body, failure) in [
        (
            200,
            json!({"data":[], "errors":{"code":-12345}}),
            Failure::ProviderCode(-12345),
        ),
        (
            200,
            json!({"data":{"code":-9,"authority":SANDBOX_AUTHORITY}, "errors":[]}),
            Failure::InvalidResponse,
        ),
        (
            202,
            json!({"data":{"code":100,"authority":SANDBOX_AUTHORITY}, "errors":[]}),
            Failure::HttpStatus(202),
        ),
    ] {
        let reply = Fake::json(status, body);
        assert_eq!(
            create(&config, &reply, &order()).await.unwrap_err(),
            indeterminate(Operation::Create, failure)
        );
        assert_eq!(reply.calls.lock().unwrap().len(), 1);
    }
    let rejected = Fake::json(422, json!({"data":[], "errors":{"code":-9}}));
    assert_eq!(
        create(&config, &rejected, &order()).await.unwrap_err(),
        GatewayError::Rejected {
            operation: Operation::Create,
            reason: Rejection::ProviderCode(-9),
        }
    );
    for code in [100, 101] {
        let conflicting = Fake::json(
            200,
            json!({"data":{"code":code,"authority":LIVE_AUTHORITY,"ref_id":201},"errors":[]}),
        );
        assert_eq!(
            verify(&config, &conflicting, &record(SANDBOX_AUTHORITY))
                .await
                .unwrap_err(),
            indeterminate(Operation::Verify, Failure::InvalidResponse)
        );
    }
}

#[tokio::test]
async fn error_object_with_success_identity_is_indeterminate() {
    let config = ZarinpalConfig::sandbox(MERCHANT).unwrap();
    for fields in [
        json!({"code":-9, "authority":SANDBOX_AUTHORITY}),
        json!({"code":-9, "ref_id":201}),
    ] {
        let reply = Fake::json(422, json!({"data":[], "errors":fields}));
        assert_eq!(
            create(&config, &reply, &order()).await.unwrap_err(),
            indeterminate(Operation::Create, Failure::InvalidResponse)
        );
    }
}

#[tokio::test]
async fn transport_disallows_plain_http() {
    let gateway = Zarinpal::new(ZarinpalConfig::sandbox(MERCHANT).unwrap()).unwrap();
    let error = gateway
        .transport
        .client
        .post("http://127.0.0.1:1/")
        .send()
        .await
        .unwrap_err();
    assert!(error.is_builder());
}

#[test]
fn callbacks_only_signal_verification_for_matching_trusted_records() {
    let callback =
        Callback::parse(&format!("Status=OK&Authority={SANDBOX_AUTHORITY}&amount=1")).unwrap();
    assert_eq!(callback.should_verify(&record(SANDBOX_AUTHORITY)), Ok(true));
    assert_eq!(
        callback.should_verify(&record(LIVE_AUTHORITY)),
        Err(CallbackError::AuthorityMismatch)
    );
    assert!(!format!("{callback:?}").contains(SANDBOX_AUTHORITY));
    let canceled = Callback::parse(&format!("Status=NOK&Authority={SANDBOX_AUTHORITY}")).unwrap();
    assert_eq!(
        canceled.should_verify(&record(SANDBOX_AUTHORITY)),
        Ok(false)
    );
    for raw in [
        "Authority=A1&Status=OK&Status=NOK",
        "Authority=A1&Authority=A2&Status=OK",
        "Authority=A%2F1&Status=OK",
        "Authority=A1&Status=yes",
        "Status=OK",
    ] {
        assert_eq!(Callback::parse(raw).unwrap_err(), CallbackError::Invalid);
    }
    assert!(ZarinpalConfig::production("bad").is_err());
    assert!(!format!("{:?}", ZarinpalConfig::sandbox(MERCHANT).unwrap()).contains(MERCHANT));
}

#[cfg(feature = "laravel")]
#[tokio::test]
async fn manager_uses_the_bundled_driver_with_offline_zarinpal_v4_responses() {
    use crate::laravel::{
        AttemptOutcome, GatewayRegistry, PaymentManager, PaymentServiceProvider, PaymentState,
        ZarinpalDriver,
    };
    use laravel::{
        Application,
        config::Env,
        db::{DatabaseManager, Migrations},
    };
    use laravel_database::db::migrations::Migrator;
    use std::sync::Arc;

    let mut gateway = Zarinpal::new(ZarinpalConfig::sandbox(MERCHANT).unwrap()).unwrap();
    gateway.transport.fixture = Some(Arc::new(|endpoint, payload| {
        assert_eq!(payload["amount"], 250_000);
        assert_eq!(payload["merchant_id"], MERCHANT);
        let body = match endpoint {
            "https://sandbox.zarinpal.com/pg/v4/payment/request.json" => {
                assert_eq!(payload["currency"], "IRR");
                json!({"data":{"code":100,"authority":SANDBOX_AUTHORITY}, "errors":[]})
            }
            "https://sandbox.zarinpal.com/pg/v4/payment/verify.json" => {
                assert_eq!(payload["authority"], SANDBOX_AUTHORITY);
                json!({"data":{"code":101,"ref_id":201}, "errors":[]})
            }
            _ => panic!("unexpected fixture route"),
        };
        Ok(Response {
            status: StatusCode::OK,
            body: serde_json::to_vec(&body).unwrap(),
        })
    }));
    let mut registry = GatewayRegistry::default();
    registry
        .register(
            "zarin",
            "sandbox_fixture",
            ZarinpalDriver::from_fixture(gateway),
        )
        .unwrap();
    let restart_registry = registry.clone();
    let database = crate::test_database::TestDatabase::new().await;
    let connection_config = database.config.clone();
    let app = Application::configure()
        .replace_env(Env::from_iter([("PAYMENT_DEFAULT_GATEWAY", "zarin")]))
        .with_providers(|providers| {
            providers.add(PaymentServiceProvider::with_registry(registry));
        })
        .with_config(move |config, _| {
            config.database.default = "payment".to_owned();
            config.database.add_connection("payment", connection_config);
        })
        .create();
    app.boot().await.unwrap();
    let connection = app
        .resolve::<DatabaseManager>()
        .await
        .default_connection()
        .unwrap();
    let migrations = app.resolve::<Migrations>().await;
    Migrator {
        connection,
        migrations: &migrations,
    }
    .migrate(|_| {})
    .await
    .unwrap();
    let manager = app.resolve::<PaymentManager>().await;
    let pending = manager
        .create("official-fixture", None, &order())
        .await
        .unwrap();
    assert_eq!(pending.state, PaymentState::Pending);
    let query = format!("Authority={SANDBOX_AUTHORITY}&Status=OK&amount=1");
    let verified = manager
        .handle_callback("official-fixture", &query)
        .await
        .unwrap();
    assert_eq!(verified.state, PaymentState::Verified);
    assert_eq!(verified.reference.unwrap().as_str(), "201");
    let latest = manager
        .attempts("official-fixture")
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(latest.outcome, AttemptOutcome::Duplicate);
    let (_reopened, connection) = crate::test_database::connect(database.config.clone()).await;
    let restarted =
        PaymentManager::new(connection, restart_registry, Some("zarin".into())).unwrap();
    let persisted = restarted.lookup("official-fixture").await.unwrap().unwrap();
    assert_eq!(persisted.state, PaymentState::Verified);
    assert_eq!(persisted.reference.unwrap().as_str(), "201");
}

#[tokio::test]
async fn inquiry_decodes_official_observations_and_sends_only_merchant_and_authority() {
    let config = ZarinpalConfig::sandbox(MERCHANT).unwrap();
    let request = record(SANDBOX_AUTHORITY);
    for (wire, expected) in [
        ("IN_BANK", InquiryStatus::Pending),
        ("PAID", InquiryStatus::Paid),
        ("VERIFIED", InquiryStatus::Verified),
        ("FAILED", InquiryStatus::Failed),
        ("REVERSED", InquiryStatus::Reversed),
    ] {
        let reply = Fake::json(200, json!({"data":{"code":100,"status":wire},"errors":[]}));
        assert_eq!(
            inquiry(&config, &reply, &request).await.unwrap().status,
            expected
        );
        assert_eq!(
            reply.calls.lock().unwrap().as_slice(),
            &[(
                "https://sandbox.zarinpal.com/pg/v4/payment/inquiry.json".into(),
                json!({"merchant_id":MERCHANT, "authority":SANDBOX_AUTHORITY}),
            )]
        );
    }
    let unknown = Fake::json(
        200,
        json!({"data":{"code":100,"status":"UNRECOGNIZED"},"errors":[]}),
    );
    assert_eq!(
        inquiry(&config, &unknown, &request).await,
        Err(indeterminate(Operation::Inquiry, Failure::InvalidResponse))
    );
    let invalid = Fake::json(
        422,
        json!({"message":"secret","errors":{"authority":["invalid","-54"]}}),
    );
    assert_eq!(
        inquiry(&config, &invalid, &request).await,
        Err(GatewayError::Rejected {
            operation: Operation::Inquiry,
            reason: Rejection::UnknownPayment,
        })
    );
}

#[tokio::test]
async fn reverse_checks_success_envelope_and_keeps_already_reversed_ambiguous() {
    let config = ZarinpalConfig::production(MERCHANT).unwrap();
    let request = record(LIVE_AUTHORITY);
    let response = Fake::json(
        200,
        json!({"data":{"code":100,"message":"Reversed"},"errors":[]}),
    );
    assert_eq!(
        reverse(&config, &response, &request).await,
        Ok(OperationReceipt::default())
    );
    assert_eq!(
        response.calls.lock().unwrap().as_slice(),
        &[(
            "https://payment.zarinpal.com/pg/v4/payment/reverse.json".into(),
            json!({"merchant_id":MERCHANT,"authority":LIVE_AUTHORITY}),
        )]
    );
    let response = Fake::json(
        422,
        json!({"data":{},"errors":{"code":-61,"message":"Not successful or already reversed"}}),
    );
    assert_eq!(
        reverse(&config, &response, &request).await,
        Err(indeterminate(
            Operation::Reverse,
            Failure::ProviderCode(-61)
        ))
    );
    let response = Fake::json(
        422,
        json!({"data":{},"errors":{"code":-62,"message":"IP restriction"}}),
    );
    assert_eq!(
        reverse(&config, &response, &request).await,
        Err(GatewayError::Rejected {
            operation: Operation::Reverse,
            reason: Rejection::ProviderCode(-62),
        })
    );
    let response = Fake::json(
        200,
        json!({"data":{"code":100,"message":"Unexpected"},"errors":[]}),
    );
    assert_eq!(
        reverse(&config, &response, &request).await,
        Err(indeterminate(Operation::Reverse, Failure::InvalidResponse))
    );
    assert_eq!(
        reverse(&config, &response, &record(SANDBOX_AUTHORITY)).await,
        Err(GatewayError::WrongEnvironment)
    );
    assert_eq!(response.calls.lock().unwrap().len(), 1);
    let driver = ZarinpalDriver::new(ZarinpalConfig::sandbox(MERCHANT).unwrap()).unwrap();
    let refund = FinancialRequest {
        transaction: TransactionRequest {
            payment: record(SANDBOX_AUTHORITY),
            reference: None,
        },
        operation_key: "test".into(),
    };
    assert_eq!(
        driver.reverse(&refund).await,
        Err(DriverError::Unsupported(Operation::Reverse))
    );
}
