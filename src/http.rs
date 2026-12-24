use crate::{Failure, GatewayError};
use reqwest::{Client, RequestBuilder, StatusCode};
use rustls_platform_verifier::BuilderVerifierExt;
use std::time::Duration;

pub(crate) const BODY_LIMIT: usize = 64 * 1024;

#[cfg(any(
    feature = "vandar",
    feature = "irandargah",
    feature = "zibal",
    feature = "aghayepardakht",
    feature = "payping",
    feature = "sepal",
    feature = "dorsa",
    feature = "soap"
))]
pub(crate) async fn read_with_media(
    request: RequestBuilder,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
    accept: &str,
    content_type: &str,
) -> Result<Response, Failure> {
    let request = request
        .header(reqwest::header::ACCEPT, accept)
        .headers(headers);
    let request = if body.is_empty() {
        request
    } else {
        request
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
    };
    read(request).await
}

pub(crate) fn client(timeout: Duration) -> Result<Client, GatewayError> {
    if timeout.is_zero() || timeout > Duration::from_secs(60) {
        return Err(GatewayError::InvalidConfiguration);
    }
    #[allow(
        deprecated,
        reason = "The gateways use standard TLS modes provided by ring."
    )]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .and_then(BuilderVerifierExt::with_platform_verifier)
        .map_err(|_| GatewayError::ClientInitialization)?
        .with_no_client_auth();
    Client::builder()
        .https_only(true)
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5).min(timeout))
        .timeout(timeout)
        .build()
        .map_err(|_| GatewayError::ClientInitialization)
}

pub(crate) struct Response {
    pub status: StatusCode,
    pub body: Vec<u8>,
    #[cfg(feature = "irandargah")]
    pub headers: reqwest::header::HeaderMap,
}

pub(crate) async fn read(request: RequestBuilder) -> Result<Response, Failure> {
    let mut reply = request.send().await.map_err(transport_failure)?;
    let status = reply.status();
    #[cfg(feature = "irandargah")]
    let headers = reply.headers().clone();
    if reply
        .content_length()
        .is_some_and(|len| len > BODY_LIMIT as u64)
    {
        return Err(Failure::ResponseTooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(transport_failure)? {
        if chunk.len() > BODY_LIMIT - body.len() {
            return Err(Failure::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Response {
        status,
        body,
        #[cfg(feature = "irandargah")]
        headers,
    })
}

fn transport_failure(error: reqwest::Error) -> Failure {
    if error.is_timeout() {
        Failure::Timeout
    } else {
        Failure::Transport
    }
}

#[cfg(any(
    feature = "vandar",
    feature = "irandargah",
    feature = "zibal",
    feature = "aghayepardakht",
    feature = "payping",
    feature = "sepal",
    feature = "dorsa"
))]
pub(crate) mod provider {
    use super::*;
    #[cfg(any(
        feature = "vandar",
        feature = "irandargah",
        feature = "zibal",
        feature = "aghayepardakht"
    ))]
    use crate::{CallbackRequest, PaymentId};
    use crate::{DriverError, Operation, Rejection};
    use reqwest::{Method, header::HeaderMap};
    use serde::de::DeserializeOwned;

    #[derive(Clone)]
    pub(crate) struct Transport {
        client: Client,
        #[cfg(test)]
        pub fixture: Option<Fixture>,
    }

    #[cfg(test)]
    pub(crate) type Fixture = std::sync::Arc<
        dyn Fn(&Method, &str, &HeaderMap, &[u8]) -> Result<Response, Failure> + Send + Sync,
    >;

    impl Transport {
        pub fn new(timeout: Duration) -> Result<Self, GatewayError> {
            Ok(Self {
                client: client(timeout)?,
                #[cfg(test)]
                fixture: None,
            })
        }

        pub async fn send(
            &self,
            method: Method,
            url: &str,
            headers: HeaderMap,
            body: Vec<u8>,
        ) -> Result<Response, Failure> {
            #[cfg(test)]
            if let Some(fixture) = &self.fixture {
                let response = fixture(&method, url, &headers, &body)?;
                if response.body.len() > BODY_LIMIT {
                    return Err(Failure::ResponseTooLarge);
                }
                return Ok(response);
            }
            read_with_media(
                self.client.request(method, url),
                headers,
                body,
                "application/json",
                "application/json",
            )
            .await
        }
    }

    pub fn unknown(operation: Operation, cause: Failure) -> DriverError {
        GatewayError::Indeterminate { operation, cause }.into()
    }

    pub fn invalid(operation: Operation) -> DriverError {
        unknown(operation, Failure::InvalidResponse)
    }

    pub fn reject(operation: Operation, reason: Rejection) -> DriverError {
        GatewayError::Rejected { operation, reason }.into()
    }

    pub fn decode<T: DeserializeOwned>(
        response: &Response,
        operation: Operation,
    ) -> Result<T, DriverError> {
        if !(response.status.is_success() || response.status.is_client_error())
            || matches!(response.status.as_u16(), 408 | 429)
        {
            return Err(unknown(
                operation,
                Failure::HttpStatus(response.status.as_u16()),
            ));
        }
        serde_json::from_slice(&response.body).map_err(|_| invalid(operation))
    }

    pub fn credential_valid(value: &str) -> bool {
        !value.is_empty() && value.len() <= 512 && value.bytes().all(|b| b.is_ascii_graphic())
    }

    #[cfg(any(
        feature = "vandar",
        feature = "irandargah",
        feature = "zibal",
        feature = "aghayepardakht"
    ))]
    pub fn callback_fields(
        callback: CallbackRequest<'_>,
        authority: &str,
        status: &str,
    ) -> Result<(PaymentId, String), DriverError> {
        let mut id = None;
        let mut state = None;
        for (key, value) in callback.fields().ok_or(DriverError::Callback)? {
            if key == authority
                && id
                    .replace(PaymentId::parse(&value).map_err(|_| DriverError::Callback)?)
                    .is_some()
            {
                return Err(DriverError::Callback);
            }
            if key == status
                && (value.is_empty()
                    || value.len() > 32
                    || state.replace(value.into_owned()).is_some())
            {
                return Err(DriverError::Callback);
            }
        }
        Ok((
            id.ok_or(DriverError::Callback)?,
            state.ok_or(DriverError::Callback)?,
        ))
    }
}

#[cfg(all(
    test,
    any(
        feature = "vandar",
        feature = "irandargah",
        feature = "zibal",
        feature = "aghayepardakht",
        feature = "payping",
        feature = "sepal",
        feature = "dorsa"
    )
))]
pub(crate) mod fixture {
    use super::*;
    use crate::{CreatePayment, PaymentId, Rial, VerifyPayment};
    pub fn response(status: u16, body: serde_json::Value) -> Response {
        Response {
            status: StatusCode::from_u16(status).unwrap(),
            body: serde_json::to_vec(&body).unwrap(),
            #[cfg(feature = "irandargah")]
            headers: reqwest::header::HeaderMap::new(),
        }
    }

    pub fn order() -> CreatePayment {
        CreatePayment::new(
            Rial::new(250_000).unwrap(),
            "Offline test",
            "https://merchant.example/callback",
        )
        .unwrap()
        .with_order_id("checkout-01")
        .unwrap()
    }

    pub fn record(authority: &str) -> VerifyPayment {
        VerifyPayment::from_trusted_record(PaymentId::parse(authority).unwrap(), order().amount())
    }

    #[cfg(feature = "laravel")]
    pub async fn manager(
        driver: impl crate::GatewayDriver,
    ) -> (
        crate::test_database::TestDatabase,
        std::sync::Arc<crate::laravel::PaymentManager>,
    ) {
        use crate::laravel::{GatewayRegistry, PaymentManager, PaymentServiceProvider};
        use laravel::{
            Application,
            config::Env,
            db::{DatabaseManager, Migrations},
        };
        use laravel_database::db::migrations::Migrator;
        let mut registry = GatewayRegistry::default();
        registry
            .register("fixture", "fixture_terminal", driver)
            .unwrap();
        let db = crate::test_database::TestDatabase::new().await;
        let config = db.config.clone();
        let app = Application::configure()
            .replace_env(Env::from_iter([("PAYMENT_DEFAULT_GATEWAY", "fixture")]))
            .with_providers(|providers| {
                providers.add(PaymentServiceProvider::with_registry(registry));
            })
            .with_config(move |cfg, _| {
                cfg.database.default = "payment".to_owned();
                cfg.database.add_connection("payment", config);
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
        (db, manager.into())
    }
}
