use super::reconciliation::{ReconcileCommand, Reconciler, ReconciliationConfig};
use super::{
    DriverError, GatewayRegistry, PaymentError, PaymentManager, ZarinpalDriver, gateway::valid_name,
};
use crate::zarinpal::{Environment, ZarinpalConfig};
use laravel::{
    config::{Config, Env},
    container::Registrar,
    db::DatabaseManager,
    foundation::ServiceProvider,
};
use sha2::{Digest, Sha256};
use std::fmt;

laravel::db::migrations!(fn payment_migrations = "database/payment_migrations");

#[derive(Clone)]
pub struct NamedZarinpal {
    name: String,
    binding: String,
    config: ZarinpalConfig,
}

impl NamedZarinpal {
    pub fn new(
        name: &str,
        environment: Environment,
        merchant_id: &str,
    ) -> Result<Self, PaymentError> {
        if !valid_name(name) {
            return Err(PaymentError::InvalidConfiguration);
        }
        let (config, environment_byte) = match environment {
            Environment::Sandbox => (ZarinpalConfig::sandbox(merchant_id), b'S'),
            Environment::Production => (ZarinpalConfig::production(merchant_id), b'A'),
        };
        let config = config.map_err(DriverError::from)?;
        let mut digest = Sha256::new();
        digest.update(b"zarinpal:");
        digest.update([environment_byte]);
        digest.update(merchant_id.to_ascii_lowercase().as_bytes());
        let hash: String = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            name: name.to_owned(),
            binding: format!("zarinpal-{hash}"),
            config,
        })
    }
}

/// A named Vandar terminal. Account identity is independent of its rotatable key.
#[cfg(feature = "vandar")]
#[derive(Clone)]
pub struct NamedVandar {
    name: String,
    binding: String,
    config: crate::vandar::VandarConfig,
}

#[cfg(feature = "vandar")]
impl NamedVandar {
    pub fn new(
        name: &str,
        account_id: &str,
        config: crate::vandar::VandarConfig,
    ) -> Result<Self, PaymentError> {
        use crate::vandar::Environment;
        let environment = match config.environment() {
            Environment::Sandbox => "sandbox",
            Environment::Production => "production",
        };
        Ok(Self {
            name: name.to_owned(),
            binding: account_binding(name, "vandar", environment, account_id)?,
            config,
        })
    }
}

/// A named IranDargah terminal. Use the same nonsecret account ID across token rotation.
#[cfg(feature = "irandargah")]
#[derive(Clone)]
pub struct NamedIranDargah {
    name: String,
    binding: String,
    config: crate::irandargah::IranDargahConfig,
}

#[cfg(feature = "irandargah")]
impl NamedIranDargah {
    pub fn new(
        name: &str,
        account_id: &str,
        config: crate::irandargah::IranDargahConfig,
    ) -> Result<Self, PaymentError> {
        use crate::irandargah::Environment;
        let environment = match config.environment() {
            Environment::Sandbox => "sandbox",
            Environment::Production => "production",
        };
        Ok(Self {
            name: name.to_owned(),
            binding: account_binding(name, "irandargah", environment, account_id)?,
            config,
        })
    }
}

/// Named Zibal terminal with a stable account binding across credential rotation.
#[cfg(feature = "zibal")]
#[derive(Clone)]
pub struct NamedZibal {
    name: String,
    binding: String,
    config: crate::zibal::ZibalConfig,
}

#[cfg(feature = "zibal")]
impl NamedZibal {
    pub fn new(
        name: &str,
        account_id: &str,
        config: crate::zibal::ZibalConfig,
    ) -> Result<Self, PaymentError> {
        use crate::zibal::Environment;
        let environment = match config.environment() {
            Environment::Sandbox => "sandbox",
            Environment::Production => "production",
        };
        Ok(Self {
            name: name.to_owned(),
            binding: account_binding(name, "zibal", environment, account_id)?,
            config,
        })
    }
}

/// Named AghayePardakht terminal with a stable account binding across credential rotation.
#[cfg(feature = "aghayepardakht")]
#[derive(Clone)]
pub struct NamedAghayePardakht {
    name: String,
    binding: String,
    config: crate::aghayepardakht::AghayePardakhtConfig,
}

#[cfg(feature = "aghayepardakht")]
impl NamedAghayePardakht {
    pub fn new(
        name: &str,
        account_id: &str,
        config: crate::aghayepardakht::AghayePardakhtConfig,
    ) -> Result<Self, PaymentError> {
        use crate::aghayepardakht::Environment;
        let environment = match config.environment() {
            Environment::Sandbox => "sandbox",
            Environment::Production => "production",
        };
        Ok(Self {
            name: name.to_owned(),
            binding: account_binding(name, "aghayepardakht", environment, account_id)?,
            config,
        })
    }
}

/// Named PayPing terminal with a stable account binding across credential rotation.
#[cfg(feature = "payping")]
#[derive(Clone)]
pub struct NamedPayPing {
    name: String,
    binding: String,
    config: crate::payping::PayPingConfig,
}

#[cfg(feature = "payping")]
impl NamedPayPing {
    pub fn new(
        name: &str,
        account_id: &str,
        config: crate::payping::PayPingConfig,
    ) -> Result<Self, PaymentError> {
        use crate::payping::Environment;
        let environment = match config.environment() {
            Environment::Sandbox => "sandbox",
            Environment::Production => "production",
        };
        Ok(Self {
            name: name.to_owned(),
            binding: account_binding(name, "payping", environment, account_id)?,
            config,
        })
    }
}

/// Named Sepal terminal with a stable account binding across credential rotation.
#[cfg(feature = "sepal")]
#[derive(Clone)]
pub struct NamedSepal {
    name: String,
    binding: String,
    config: crate::sepal::SepalConfig,
}

#[cfg(feature = "sepal")]
impl NamedSepal {
    pub fn new(
        name: &str,
        account_id: &str,
        config: crate::sepal::SepalConfig,
    ) -> Result<Self, PaymentError> {
        use crate::sepal::Environment;
        let environment = match config.environment() {
            Environment::Sandbox => "sandbox",
            Environment::Production => "production",
        };
        Ok(Self {
            name: name.to_owned(),
            binding: account_binding(name, "sepal", environment, account_id)?,
            config,
        })
    }
}

/// A named Pasargad terminal with an account binding independent of its password.
#[cfg(feature = "dorsa")]
#[derive(Clone)]
pub struct NamedDorsa {
    name: String,
    binding: String,
    config: crate::dorsa::DorsaConfig,
}

#[cfg(feature = "dorsa")]
impl NamedDorsa {
    pub fn new(
        name: &str,
        account_id: &str,
        config: crate::dorsa::DorsaConfig,
    ) -> Result<Self, PaymentError> {
        let terminal = format!(
            "production:{}:{}",
            config.endpoint().as_str(),
            config.terminal_number()
        );
        Ok(Self {
            name: name.to_owned(),
            binding: account_binding(name, "dorsa", &terminal, account_id)?,
            config,
        })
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
fn account_binding(
    name: &str,
    provider: &str,
    environment: &str,
    account_id: &str,
) -> Result<String, PaymentError> {
    if !valid_name(name)
        || account_id.is_empty()
        || account_id.len() > 128
        || !account_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(PaymentError::InvalidConfiguration);
    }
    let hash: String = Sha256::digest(format!("{provider}:{environment}:{account_id}").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(format!("{provider}-{hash}"))
}

/// Package config loaded from Laravel's environment and overridable in application configuration.
#[derive(Clone, Default)]
pub struct PaymentConfig {
    pub default_gateway: Option<String>,
    pub database_connection: Option<String>,
    pub zarinpal: Vec<NamedZarinpal>,
    #[cfg(feature = "vandar")]
    pub vandar: Vec<NamedVandar>,
    #[cfg(feature = "irandargah")]
    pub irandargah: Vec<NamedIranDargah>,
    #[cfg(feature = "zibal")]
    pub zibal: Vec<NamedZibal>,
    #[cfg(feature = "aghayepardakht")]
    pub aghayepardakht: Vec<NamedAghayePardakht>,
    #[cfg(feature = "payping")]
    pub payping: Vec<NamedPayPing>,
    #[cfg(feature = "sepal")]
    pub sepal: Vec<NamedSepal>,
    #[cfg(feature = "dorsa")]
    pub dorsa: Vec<NamedDorsa>,
    pub reconciliation: ReconciliationConfig,
    load_error: Option<PaymentError>,
}

impl fmt::Debug for PaymentConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("PaymentConfig");
        debug.field("zarinpal_gateways", &self.zarinpal.len());
        #[cfg(feature = "vandar")]
        debug.field("vandar_gateways", &self.vandar.len());
        #[cfg(feature = "irandargah")]
        debug.field("irandargah_gateways", &self.irandargah.len());
        #[cfg(feature = "zibal")]
        debug.field("zibal_gateways", &self.zibal.len());
        #[cfg(feature = "aghayepardakht")]
        debug.field("aghayepardakht_gateways", &self.aghayepardakht.len());
        #[cfg(feature = "payping")]
        debug.field("payping_gateways", &self.payping.len());
        #[cfg(feature = "sepal")]
        debug.field("sepal_gateways", &self.sepal.len());
        #[cfg(feature = "dorsa")]
        debug.field("dorsa_gateways", &self.dorsa.len());
        debug.finish_non_exhaustive()
    }
}

impl PaymentConfig {
    pub fn new(
        default_gateway: Option<String>,
        database_connection: Option<String>,
        zarinpal: Vec<NamedZarinpal>,
    ) -> Self {
        Self {
            default_gateway,
            database_connection,
            zarinpal,
            #[cfg(feature = "vandar")]
            vandar: Vec::new(),
            #[cfg(feature = "irandargah")]
            irandargah: Vec::new(),
            #[cfg(feature = "zibal")]
            zibal: Vec::new(),
            #[cfg(feature = "aghayepardakht")]
            aghayepardakht: Vec::new(),
            #[cfg(feature = "payping")]
            payping: Vec::new(),
            #[cfg(feature = "sepal")]
            sepal: Vec::new(),
            #[cfg(feature = "dorsa")]
            dorsa: Vec::new(),
            reconciliation: ReconciliationConfig::default(),
            load_error: None,
        }
    }

    pub fn from_env(env: &Env) -> Result<Self, PaymentError> {
        for variable in [
            "PAYMENT_IDPAY_GATEWAYS",
            "PAYMENT_SEP_GATEWAYS",
            "PAYMENT_SADAD_GATEWAYS",
            "PAYMENT_BEHPARDAKHT_GATEWAYS",
            "PAYMENT_MELLAT_GATEWAYS",
            "PAYMENT_PARSIAN_GATEWAYS",
            "PAYMENT_SEPEHR_GATEWAYS",
        ] {
            if env
                .get::<String>(variable)
                .is_some_and(|names| !names.trim().is_empty())
            {
                return Err(
                    DriverError::from(crate::GatewayError::ProviderContractUnverified).into(),
                );
            }
        }
        let names = env
            .get::<String>("PAYMENT_ZARINPAL_GATEWAYS")
            .unwrap_or_default();
        let mut zarinpal = Vec::new();
        for name in names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !valid_name(name) {
                return Err(PaymentError::InvalidConfiguration);
            }
            let prefix = format!("PAYMENT_{}", name.to_ascii_uppercase());
            let environment = match env
                .get::<String>(&format!("{prefix}_ENVIRONMENT"))
                .as_deref()
            {
                Some("sandbox") => Environment::Sandbox,
                Some("production") => Environment::Production,
                _ => return Err(PaymentError::InvalidConfiguration),
            };
            let merchant = env
                .get::<String>(&format!("{prefix}_MERCHANT_ID"))
                .ok_or(PaymentError::InvalidConfiguration)?;
            zarinpal.push(NamedZarinpal::new(name, environment, &merchant)?);
        }
        let mut config = Self::new(
            env.get("PAYMENT_DEFAULT_GATEWAY"),
            env.get("PAYMENT_DB_CONNECTION"),
            zarinpal,
        );
        let vandar_names = env
            .get::<String>("PAYMENT_VANDAR_GATEWAYS")
            .unwrap_or_default();
        let iran_names = env
            .get::<String>("PAYMENT_IRANDARGAH_GATEWAYS")
            .unwrap_or_default();
        #[cfg(not(feature = "vandar"))]
        if !vandar_names.trim().is_empty() {
            return Err(PaymentError::InvalidConfiguration);
        }
        #[cfg(not(feature = "irandargah"))]
        if !iran_names.trim().is_empty() {
            return Err(PaymentError::InvalidConfiguration);
        }
        #[cfg(feature = "vandar")]
        for name in vandar_names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            use crate::vandar::VandarConfig;
            let fields = NamedFields::new(env, name)?;
            let secret = fields.get("API_KEY")?;
            let mut driver = match fields.environment.as_str() {
                "sandbox" => VandarConfig::sandbox(&secret),
                "production" => VandarConfig::production(&secret),
                _ => return Err(PaymentError::InvalidConfiguration),
            }
            .map_err(DriverError::from)?;
            if let Some(timeout) = fields.timeout()? {
                driver = driver.with_timeout(timeout).map_err(DriverError::from)?;
            }
            config
                .vandar
                .push(NamedVandar::new(name, &fields.account_id, driver)?);
        }
        #[cfg(feature = "irandargah")]
        for name in iran_names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            use crate::irandargah::{CallbackMethod, IranDargahConfig};
            let fields = NamedFields::new(env, name)?;
            let token = fields.get("API_TOKEN")?;
            let mut driver = match fields.environment.as_str() {
                "sandbox" => IranDargahConfig::sandbox(&token),
                "production" => IranDargahConfig::production(&token),
                _ => return Err(PaymentError::InvalidConfiguration),
            }
            .map_err(DriverError::from)?;
            if let Some(secret) = fields.optional("SIGNING_SECRET") {
                driver = driver
                    .with_signing_secret(&secret)
                    .map_err(DriverError::from)?;
            }
            if let Some(timeout) = fields.timeout()? {
                driver = driver.with_timeout(timeout).map_err(DriverError::from)?;
            }
            if let Some(method) = fields.optional("CALLBACK_METHOD") {
                driver = driver.with_callback_method(match method.as_str() {
                    "GET" => CallbackMethod::Get,
                    "POST" => CallbackMethod::Post,
                    _ => return Err(PaymentError::InvalidConfiguration),
                });
            }
            config
                .irandargah
                .push(NamedIranDargah::new(name, &fields.account_id, driver)?);
        }
        let zibal_names = env
            .get::<String>("PAYMENT_ZIBAL_GATEWAYS")
            .unwrap_or_default();
        let aghaye_names = env
            .get::<String>("PAYMENT_AGHAYEPARDAKHT_GATEWAYS")
            .unwrap_or_default();
        #[cfg(not(feature = "zibal"))]
        if !zibal_names.trim().is_empty() {
            return Err(PaymentError::InvalidConfiguration);
        }
        #[cfg(not(feature = "aghayepardakht"))]
        if !aghaye_names.trim().is_empty() {
            return Err(PaymentError::InvalidConfiguration);
        }
        #[cfg(feature = "zibal")]
        for name in zibal_names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            use crate::zibal::ZibalConfig;
            let fields = NamedFields::new(env, name)?;
            let mut driver = match fields.environment.as_str() {
                "sandbox"
                    if fields
                        .optional("MERCHANT_ID")
                        .is_none_or(|key| key == "zibal") =>
                {
                    ZibalConfig::sandbox()
                }
                "production" => ZibalConfig::production(&fields.get("MERCHANT_ID")?)
                    .map_err(DriverError::from)?,
                _ => return Err(PaymentError::InvalidConfiguration),
            };
            match (
                fields.optional("REFUND_ACCOUNT_ID"),
                fields.optional("REFUND_API_TOKEN"),
            ) {
                (Some(account), Some(token)) => {
                    driver = driver
                        .with_refunds(&account, &token)
                        .map_err(DriverError::from)?
                }
                (None, None) => {}
                _ => return Err(PaymentError::InvalidConfiguration),
            }
            if let Some(timeout) = fields.timeout()? {
                driver = driver.with_timeout(timeout).map_err(DriverError::from)?;
            }
            config
                .zibal
                .push(NamedZibal::new(name, &fields.account_id, driver)?);
        }
        #[cfg(feature = "aghayepardakht")]
        for name in aghaye_names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            use crate::aghayepardakht::{AghayePardakhtConfig, CallbackMethod};
            let fields = NamedFields::new(env, name)?;
            let mut driver = match fields.environment.as_str() {
                "sandbox" if fields.optional("PIN").is_none_or(|key| key == "sandbox") => {
                    AghayePardakhtConfig::sandbox()
                }
                "production" => AghayePardakhtConfig::production(&fields.get("PIN")?)
                    .map_err(DriverError::from)?,
                _ => return Err(PaymentError::InvalidConfiguration),
            };
            match (
                fields.optional("INQUIRY_ACCOUNT"),
                fields.optional("INQUIRY_CODE"),
            ) {
                (Some(account), Some(code)) => {
                    driver = driver
                        .with_inquiry_credentials(&account, &code)
                        .map_err(DriverError::from)?
                }
                (None, None) => {}
                _ => return Err(PaymentError::InvalidConfiguration),
            }
            if let Some(method) = fields.optional("CALLBACK_METHOD") {
                driver = driver.with_callback_method(match method.as_str() {
                    "GET" => CallbackMethod::Get,
                    "POST" => CallbackMethod::Post,
                    _ => return Err(PaymentError::InvalidConfiguration),
                });
            }
            if let Some(timeout) = fields.timeout()? {
                driver = driver.with_timeout(timeout).map_err(DriverError::from)?;
            }
            config
                .aghayepardakht
                .push(NamedAghayePardakht::new(name, &fields.account_id, driver)?);
        }
        let payping_names = env
            .get::<String>("PAYMENT_PAYPING_GATEWAYS")
            .unwrap_or_default();
        #[cfg(not(feature = "payping"))]
        if !payping_names.trim().is_empty() {
            return Err(PaymentError::InvalidConfiguration);
        }
        #[cfg(feature = "payping")]
        for name in payping_names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            use crate::payping::PayPingConfig;
            let fields = NamedFields::new(env, name)?;
            let secret = fields.get("API_TOKEN")?;
            let mut driver = match fields.environment.as_str() {
                "sandbox" => PayPingConfig::sandbox(&secret),
                "production" => PayPingConfig::production(&secret),
                _ => return Err(PaymentError::InvalidConfiguration),
            }
            .map_err(DriverError::from)?;
            if let Some(value) = fields.optional("ENABLE_REVERSAL") {
                driver = driver.with_reversal(match value.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err(PaymentError::InvalidConfiguration),
                });
            }
            if let Some(timeout) = fields.timeout()? {
                driver = driver.with_timeout(timeout).map_err(DriverError::from)?;
            }
            config
                .payping
                .push(NamedPayPing::new(name, &fields.account_id, driver)?);
        }
        let sepal_names = env
            .get::<String>("PAYMENT_SEPAL_GATEWAYS")
            .unwrap_or_default();
        #[cfg(not(feature = "sepal"))]
        if !sepal_names.trim().is_empty() {
            return Err(PaymentError::InvalidConfiguration);
        }
        #[cfg(feature = "sepal")]
        for name in sepal_names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            use crate::sepal::SepalConfig;
            let fields = NamedFields::new(env, name)?;
            let secret = fields.get("API_KEY")?;
            let mut driver = match fields.environment.as_str() {
                "sandbox" => SepalConfig::sandbox(&secret),
                "production" => SepalConfig::production(&secret),
                _ => return Err(PaymentError::InvalidConfiguration),
            }
            .map_err(DriverError::from)?;
            if let Some(value) = fields.optional("CALLBACK_METHOD") {
                driver = driver.with_callback_method(match value.as_str() {
                    "GET" => crate::sepal::CallbackMethod::Get,
                    "POST" => crate::sepal::CallbackMethod::Post,
                    _ => return Err(PaymentError::InvalidConfiguration),
                });
            }
            if let Some(timeout) = fields.timeout()? {
                driver = driver.with_timeout(timeout).map_err(DriverError::from)?;
            }
            config
                .sepal
                .push(NamedSepal::new(name, &fields.account_id, driver)?);
        }
        let dorsa_names = env
            .get::<String>("PAYMENT_DORSA_GATEWAYS")
            .unwrap_or_default();
        #[cfg(not(feature = "dorsa"))]
        if !dorsa_names.trim().is_empty() {
            return Err(PaymentError::InvalidConfiguration);
        }
        #[cfg(feature = "dorsa")]
        for name in dorsa_names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            use crate::dorsa::{DorsaConfig, DorsaEndpoint};
            let fields = NamedFields::new(env, name)?;
            if fields.environment != "production" {
                return Err(PaymentError::InvalidConfiguration);
            }
            let endpoint = match fields.get("ENDPOINT")?.as_str() {
                "dorsa1" => DorsaEndpoint::Dorsa1,
                "dorsa2" => DorsaEndpoint::Dorsa2,
                "dorsa3" => DorsaEndpoint::Dorsa3,
                "nvcservice" => DorsaEndpoint::NvcService,
                _ => return Err(PaymentError::InvalidConfiguration),
            };
            let terminal = fields
                .get("TERMINAL_NUMBER")?
                .parse::<u64>()
                .map_err(|_| PaymentError::InvalidConfiguration)?;
            let mut driver = DorsaConfig::production(
                endpoint,
                terminal,
                &fields.get("USERNAME")?,
                &fields.get("PASSWORD")?,
                &fields.get("MERCHANT_ORIGIN")?,
            )
            .map_err(DriverError::from)?;
            if let Some(value) = fields.optional("ENABLE_REVERSAL") {
                driver = driver.with_reversal(match value.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err(PaymentError::InvalidConfiguration),
                });
            }
            if let Some(timeout) = fields.timeout()? {
                driver = driver.with_timeout(timeout).map_err(DriverError::from)?;
            }
            config
                .dorsa
                .push(NamedDorsa::new(name, &fields.account_id, driver)?);
        }
        config.reconciliation = ReconciliationConfig::from_env(env)?;
        Ok(config)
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
struct NamedFields<'a> {
    env: &'a Env,
    prefix: String,
    environment: String,
    account_id: String,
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
impl<'a> NamedFields<'a> {
    fn new(env: &'a Env, name: &str) -> Result<Self, PaymentError> {
        if !valid_name(name) {
            return Err(PaymentError::InvalidConfiguration);
        }
        let prefix = format!("PAYMENT_{}", name.to_ascii_uppercase());
        let environment = env
            .get(&format!("{prefix}_ENVIRONMENT"))
            .ok_or(PaymentError::InvalidConfiguration)?;
        let account_id = env
            .get(&format!("{prefix}_ACCOUNT_ID"))
            .ok_or(PaymentError::InvalidConfiguration)?;
        Ok(Self {
            env,
            prefix,
            environment,
            account_id,
        })
    }
    fn optional(&self, field: &str) -> Option<String> {
        self.env.get(&format!("{}_{field}", self.prefix))
    }
    fn get(&self, field: &str) -> Result<String, PaymentError> {
        self.optional(field)
            .ok_or(PaymentError::InvalidConfiguration)
    }
    fn timeout(&self) -> Result<Option<std::time::Duration>, PaymentError> {
        self.optional("TIMEOUT_SECONDS")
            .map(|seconds| {
                seconds
                    .parse::<u64>()
                    .map(std::time::Duration::from_secs)
                    .map_err(|_| PaymentError::InvalidConfiguration)
            })
            .transpose()
    }
}

#[derive(Clone, Default)]
pub struct PaymentServiceProvider {
    custom_gateways: GatewayRegistry,
}

impl PaymentServiceProvider {
    pub const fn with_registry(custom_gateways: GatewayRegistry) -> Self {
        Self { custom_gateways }
    }
}

impl ServiceProvider for PaymentServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(
            PaymentConfig::from_env(env).unwrap_or_else(|error| PaymentConfig {
                load_error: Some(error),
                ..PaymentConfig::default()
            }),
        );
    }

    fn register(&self, app: &mut Registrar) {
        app.migrations().add(payment_migrations());
        app.commands().add::<ReconcileCommand>();
        app.singleton(|app: laravel::container::Container| async move {
            let manager = app.resolve::<PaymentManager>().await?;
            let config = app
                .config()
                .section::<PaymentConfig>()
                .reconciliation
                .clone();
            Ok(Reconciler::new((*manager).clone(), config)?)
        });
        let custom = self.custom_gateways.clone();
        app.singleton(move |app: laravel::container::Container| {
            let mut registry = custom.clone();
            async move {
                let config = app.config().section::<PaymentConfig>().clone();
                if let Some(error) = config.load_error {
                    return Err(error.into());
                }
                let db = app.resolve::<DatabaseManager>().await?;
                let connection = match config.database_connection.as_deref() {
                    Some(name) => db.connection(name),
                    None => db.default_connection(),
                }
                .map_err(super::database::database_error)?;
                for named in config.zarinpal {
                    let driver = ZarinpalDriver::new(named.config).map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                #[cfg(feature = "vandar")]
                for named in config.vandar {
                    let driver = crate::vandar::VandarDriver::new(named.config)
                        .map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                #[cfg(feature = "irandargah")]
                for named in config.irandargah {
                    let driver = crate::irandargah::IranDargahDriver::new(named.config)
                        .map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                #[cfg(feature = "zibal")]
                for named in config.zibal {
                    let driver =
                        crate::zibal::ZibalDriver::new(named.config).map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                #[cfg(feature = "aghayepardakht")]
                for named in config.aghayepardakht {
                    let driver = crate::aghayepardakht::AghayePardakhtDriver::new(named.config)
                        .map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                #[cfg(feature = "payping")]
                for named in config.payping {
                    let driver = crate::payping::PayPingDriver::new(named.config)
                        .map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                #[cfg(feature = "sepal")]
                for named in config.sepal {
                    let driver =
                        crate::sepal::SepalDriver::new(named.config).map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                #[cfg(feature = "dorsa")]
                for named in config.dorsa {
                    let driver =
                        crate::dorsa::DorsaDriver::new(named.config).map_err(DriverError::from)?;
                    registry.register(&named.name, &named.binding, driver)?;
                }
                Ok(PaymentManager::new(
                    connection,
                    registry,
                    config.default_gateway,
                )?)
            }
        });
    }
}

#[cfg(all(test, feature = "vandar", feature = "irandargah"))]
mod phase51_tests {
    use super::*;
    use crate::{irandargah::IranDargahConfig, vandar::VandarConfig};
    use laravel::Application;

    #[test]
    fn stable_provider_bindings_survive_credential_rotation() {
        let v1 = NamedVandar::new(
            "one",
            "terminal1",
            VandarConfig::production("old_key").unwrap(),
        )
        .unwrap();
        let v2 = NamedVandar::new(
            "alias",
            "terminal1",
            VandarConfig::production("rotated_key").unwrap(),
        )
        .unwrap();
        let v3 = NamedVandar::new(
            "one",
            "terminal2",
            VandarConfig::production("old_key").unwrap(),
        )
        .unwrap();
        let v4 = NamedVandar::new(
            "one",
            "terminal1",
            VandarConfig::sandbox("old_key").unwrap(),
        )
        .unwrap();
        assert_eq!(v1.binding, v2.binding);
        assert_ne!(v1.binding, v3.binding);
        assert_ne!(v1.binding, v4.binding);
        let i1 = NamedIranDargah::new(
            "iran",
            "terminal1",
            IranDargahConfig::production("idg_live_old").unwrap(),
        )
        .unwrap();
        let i2 = NamedIranDargah::new(
            "iran",
            "terminal1",
            IranDargahConfig::production("idg_live_new")
                .unwrap()
                .with_signing_secret("new_secret")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(i1.binding, i2.binding);
        assert_ne!(v1.binding, i1.binding);
    }

    #[tokio::test]
    async fn env_registers_named_accounts_with_correct_capabilities() {
        let env = Env::from_iter([
            ("PAYMENT_VANDAR_GATEWAYS", "v1,v2"),
            ("PAYMENT_V1_ENVIRONMENT", "sandbox"),
            ("PAYMENT_V1_ACCOUNT_ID", "terminal1"),
            ("PAYMENT_V1_API_KEY", "vandar_key1"),
            ("PAYMENT_V2_ENVIRONMENT", "production"),
            ("PAYMENT_V2_ACCOUNT_ID", "terminal2"),
            ("PAYMENT_V2_API_KEY", "vandar_key2"),
            ("PAYMENT_IRANDARGAH_GATEWAYS", "i1"),
            ("PAYMENT_I1_ENVIRONMENT", "sandbox"),
            ("PAYMENT_I1_ACCOUNT_ID", "terminal1"),
            ("PAYMENT_I1_API_TOKEN", "idg_test_token"),
            ("PAYMENT_I1_SIGNING_SECRET", "signing_secret"),
            ("PAYMENT_I1_CALLBACK_METHOD", "GET"),
            ("PAYMENT_I1_TIMEOUT_SECONDS", "12"),
            ("PAYMENT_DEFAULT_GATEWAY", "i1"),
        ]);
        let parsed = PaymentConfig::from_env(&env).unwrap();
        assert_eq!(parsed.vandar.len(), 2);
        assert_eq!(parsed.irandargah.len(), 1);
        assert!(!format!("{parsed:?}").contains("vandar_key1"));
        assert!(!format!("{parsed:?}").contains("signing_secret"));
        let database = crate::test_database::TestDatabase::new().await;
        let db = database.config.clone();
        let app = Application::configure()
            .replace_env(env)
            .with_providers(|providers| {
                providers.add(PaymentServiceProvider::default());
            })
            .with_config(move |cfg, _| {
                cfg.database.add_connection("payments", db);
                cfg.database.default = "payments".to_owned();
            })
            .create();
        app.boot().await.unwrap();
        let manager = app.resolve::<PaymentManager>().await;
        assert!(
            !manager
                .gateways()
                .capabilities("v1")
                .unwrap()
                .repeatable_verification
        );
        assert!(
            !manager
                .gateways()
                .capabilities("v2")
                .unwrap()
                .repeatable_verification
        );
        assert!(
            manager
                .gateways()
                .capabilities("i1")
                .unwrap()
                .repeatable_verification
        );
        assert!(manager.gateways().operations("i1").unwrap().cancel);
    }
}

#[cfg(all(test, feature = "zibal", feature = "aghayepardakht"))]
mod phase52_tests {
    use super::*;
    use crate::{aghayepardakht::AghayePardakhtConfig, zibal::ZibalConfig};
    use laravel::Application;

    #[test]
    fn credentials_rotate_without_moving_gateway_identity() {
        let a =
            NamedZibal::new("one", "terminal-a", ZibalConfig::production("old").unwrap()).unwrap();
        let b = NamedZibal::new(
            "alias",
            "terminal-a",
            ZibalConfig::production("new").unwrap(),
        )
        .unwrap();
        let c =
            NamedZibal::new("one", "terminal-b", ZibalConfig::production("old").unwrap()).unwrap();
        let d = NamedZibal::new("one", "terminal-a", ZibalConfig::sandbox()).unwrap();
        assert_eq!(a.binding, b.binding);
        assert_ne!(a.binding, c.binding);
        assert_ne!(a.binding, d.binding);
        let a = NamedAghayePardakht::new(
            "one",
            "terminal-a",
            AghayePardakhtConfig::production("old").unwrap(),
        )
        .unwrap();
        let b = NamedAghayePardakht::new(
            "one",
            "terminal-a",
            AghayePardakhtConfig::production("new")
                .unwrap()
                .with_inquiry_credentials("account", "new-key")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(a.binding, b.binding);
        let invalid = Env::from_iter([
            ("PAYMENT_ZIBAL_GATEWAYS", "zibal"),
            ("PAYMENT_ZIBAL_ENVIRONMENT", "sandbox"),
            ("PAYMENT_ZIBAL_ACCOUNT_ID", "terminal"),
            ("PAYMENT_ZIBAL_MERCHANT_ID", "production-secret"),
        ]);
        assert!(PaymentConfig::from_env(&invalid).is_err());
    }

    #[tokio::test]
    async fn named_environment_accounts_register_independently() {
        let env = Env::from_iter([
            ("PAYMENT_ZIBAL_GATEWAYS", "z1,z2"),
            ("PAYMENT_Z1_ENVIRONMENT", "sandbox"),
            ("PAYMENT_Z1_ACCOUNT_ID", "z-terminal1"),
            ("PAYMENT_Z2_ENVIRONMENT", "production"),
            ("PAYMENT_Z2_ACCOUNT_ID", "z-terminal2"),
            ("PAYMENT_Z2_MERCHANT_ID", "z-merchant"),
            ("PAYMENT_Z2_REFUND_ACCOUNT_ID", "bank-account"),
            ("PAYMENT_Z2_REFUND_API_TOKEN", "z-refund-secret"),
            ("PAYMENT_AGHAYEPARDAKHT_GATEWAYS", "a1,a2"),
            ("PAYMENT_A1_ENVIRONMENT", "sandbox"),
            ("PAYMENT_A1_ACCOUNT_ID", "a-terminal1"),
            ("PAYMENT_A1_CALLBACK_METHOD", "GET"),
            ("PAYMENT_A2_ENVIRONMENT", "production"),
            ("PAYMENT_A2_ACCOUNT_ID", "a-terminal2"),
            ("PAYMENT_A2_PIN", "pin-secret"),
            ("PAYMENT_A2_INQUIRY_ACCOUNT", "account"),
            ("PAYMENT_A2_INQUIRY_CODE", "inquiry-secret"),
            ("PAYMENT_DEFAULT_GATEWAY", "a1"),
        ]);
        let parsed = PaymentConfig::from_env(&env).unwrap();
        assert_eq!(parsed.zibal.len(), 2);
        assert_eq!(parsed.aghayepardakht.len(), 2);
        assert!(!format!("{parsed:?}").contains("pin-secret"));
        let database = crate::test_database::TestDatabase::new().await;
        let db = database.config.clone();
        let app = Application::configure()
            .replace_env(env)
            .with_providers(|providers| {
                providers.add(PaymentServiceProvider::default());
            })
            .with_config(move |cfg, _| {
                cfg.database.add_connection("payments", db);
                cfg.database.default = "payments".to_owned();
            })
            .create();
        app.boot().await.unwrap();
        let manager = app.resolve::<PaymentManager>().await;
        assert!(
            manager
                .gateways()
                .capabilities("z1")
                .unwrap()
                .repeatable_verification
        );
        assert!(!manager.gateways().operations("z1").unwrap().refund);
        assert!(manager.gateways().operations("z2").unwrap().partial_refunds);
        assert!(
            !manager
                .gateways()
                .capabilities("a1")
                .unwrap()
                .repeatable_verification
        );
        assert!(!manager.gateways().operations("a1").unwrap().inquiry);
        assert!(manager.gateways().operations("a2").unwrap().inquiry);
    }
}

#[cfg(all(test, feature = "payping", feature = "sepal"))]
mod phase53_tests {
    use super::*;
    use crate::{payping::PayPingConfig, sepal::SepalConfig};
    use laravel::Application;

    #[test]
    fn account_binding_survives_credential_rotation_and_isolates_environments() {
        let p1 = NamedPayPing::new("one", "terminal", PayPingConfig::production("old").unwrap())
            .unwrap();
        let p2 = NamedPayPing::new(
            "alias",
            "terminal",
            PayPingConfig::production("new").unwrap(),
        )
        .unwrap();
        let p3 =
            NamedPayPing::new("one", "terminal", PayPingConfig::sandbox("test").unwrap()).unwrap();
        let p4 =
            NamedPayPing::new("one", "other", PayPingConfig::production("old").unwrap()).unwrap();
        assert_eq!(p1.binding, p2.binding);
        assert_ne!(p1.binding, p3.binding);
        assert_ne!(p1.binding, p4.binding);
        let s1 =
            NamedSepal::new("one", "terminal", SepalConfig::production("old").unwrap()).unwrap();
        let s2 =
            NamedSepal::new("alias", "terminal", SepalConfig::production("new").unwrap()).unwrap();
        let s3 = NamedSepal::new("one", "terminal", SepalConfig::sandbox("test").unwrap()).unwrap();
        let s4 = NamedSepal::new("one", "other", SepalConfig::production("old").unwrap()).unwrap();
        assert_eq!(s1.binding, s2.binding);
        assert_ne!(s1.binding, s3.binding);
        assert_ne!(s1.binding, s4.binding);
        assert_ne!(s1.binding, p1.binding);
    }

    #[tokio::test]
    async fn named_providers_register_and_select_default() {
        let env = Env::from_iter([
            ("PAYMENT_PAYPING_GATEWAYS", "p1,p2"),
            ("PAYMENT_P1_ENVIRONMENT", "sandbox"),
            ("PAYMENT_P1_ACCOUNT_ID", "p-test"),
            ("PAYMENT_P1_API_TOKEN", "test-token"),
            ("PAYMENT_P2_ENVIRONMENT", "production"),
            ("PAYMENT_P2_ACCOUNT_ID", "p-live"),
            ("PAYMENT_P2_API_TOKEN", "production-token"),
            ("PAYMENT_P2_ENABLE_REVERSAL", "true"),
            ("PAYMENT_SEPAL_GATEWAYS", "s1,s2"),
            ("PAYMENT_S1_ENVIRONMENT", "sandbox"),
            ("PAYMENT_S1_ACCOUNT_ID", "s-test"),
            ("PAYMENT_S1_API_KEY", "test-key"),
            ("PAYMENT_S2_ENVIRONMENT", "production"),
            ("PAYMENT_S2_ACCOUNT_ID", "s-live"),
            ("PAYMENT_S2_API_KEY", "production-key"),
            ("PAYMENT_S2_CALLBACK_METHOD", "GET"),
            ("PAYMENT_DEFAULT_GATEWAY", "s1"),
        ]);
        let parsed = PaymentConfig::from_env(&env).unwrap();
        assert_eq!(parsed.payping.len(), 2);
        assert_eq!(parsed.sepal.len(), 2);
        assert_eq!(parsed.default_gateway.as_deref(), Some("s1"));
        assert!(!format!("{parsed:?}").contains("production-token"));
        let database = crate::test_database::TestDatabase::new().await;
        let db = database.config.clone();
        let app = Application::configure()
            .replace_env(env)
            .with_providers(|providers| {
                providers.add(PaymentServiceProvider::default());
            })
            .with_config(move |cfg, _| {
                cfg.database.add_connection("payments", db);
                cfg.database.default = "payments".to_owned();
            })
            .create();
        app.boot().await.unwrap();
        let manager = app.resolve::<PaymentManager>().await;
        assert!(manager.gateways().operations("p1").unwrap().cancel);
        assert!(!manager.gateways().operations("p1").unwrap().reverse);
        assert!(manager.gateways().operations("p2").unwrap().reverse);
        assert!(manager.gateways().operations("s1").unwrap().inquiry);
        assert!(
            manager
                .gateways()
                .capabilities("s2")
                .unwrap()
                .repeatable_verification
        );
    }
}

#[cfg(test)]
#[test]
fn idpay_configuration_is_explicitly_blocked() {
    let env = Env::from_iter([("PAYMENT_IDPAY_GATEWAYS", "idpay")]);
    assert!(matches!(
        PaymentConfig::from_env(&env),
        Err(PaymentError::Gateway(DriverError::Core(
            crate::GatewayError::ProviderContractUnverified
        )))
    ));
}

#[cfg(all(test, feature = "dorsa"))]
mod phase61_tests {
    use super::*;
    use crate::dorsa::{DorsaConfig, DorsaEndpoint};
    use laravel::Application;

    fn config(endpoint: DorsaEndpoint, terminal: u64, password: &str) -> DorsaConfig {
        DorsaConfig::production(
            endpoint,
            terminal,
            "merchant-user",
            password,
            "https://merchant.example",
        )
        .unwrap()
    }

    #[test]
    fn dorsa_binding_includes_terminal_and_base_and_survives_credential_rotation() {
        let a = NamedDorsa::new(
            "one",
            "terminal-id",
            config(DorsaEndpoint::Dorsa1, 123, "old"),
        )
        .unwrap();
        let b = NamedDorsa::new(
            "alias",
            "terminal-id",
            config(DorsaEndpoint::Dorsa1, 123, "new"),
        )
        .unwrap();
        let c = NamedDorsa::new(
            "one",
            "terminal-id",
            config(DorsaEndpoint::Dorsa2, 123, "old"),
        )
        .unwrap();
        let d = NamedDorsa::new(
            "one",
            "terminal-id",
            config(DorsaEndpoint::Dorsa1, 124, "old"),
        )
        .unwrap();
        assert_eq!(a.binding, b.binding);
        assert_ne!(a.binding, c.binding);
        assert_ne!(a.binding, d.binding);
    }

    #[tokio::test]
    async fn named_dorsa_terminals_register_with_required_settlement_and_no_sandbox() {
        let env = Env::from_iter([
            ("PAYMENT_DORSA_GATEWAYS", "d1,d2"),
            ("PAYMENT_D1_ENVIRONMENT", "production"),
            ("PAYMENT_D1_ACCOUNT_ID", "terminal-a"),
            ("PAYMENT_D1_ENDPOINT", "dorsa1"),
            ("PAYMENT_D1_TERMINAL_NUMBER", "12345678"),
            ("PAYMENT_D1_USERNAME", "offline-user-a"),
            ("PAYMENT_D1_PASSWORD", "offline-password-a"),
            ("PAYMENT_D1_MERCHANT_ORIGIN", "https://merchant.example"),
            ("PAYMENT_D2_ENVIRONMENT", "production"),
            ("PAYMENT_D2_ACCOUNT_ID", "terminal-b"),
            ("PAYMENT_D2_ENDPOINT", "dorsa2"),
            ("PAYMENT_D2_TERMINAL_NUMBER", "12345679"),
            ("PAYMENT_D2_ENABLE_REVERSAL", "true"),
            ("PAYMENT_D2_USERNAME", "offline-user-b"),
            ("PAYMENT_D2_PASSWORD", "offline-password-b"),
            ("PAYMENT_D2_MERCHANT_ORIGIN", "https://merchant.example"),
            ("PAYMENT_DEFAULT_GATEWAY", "d2"),
        ]);
        let parsed = PaymentConfig::from_env(&env).unwrap();
        assert_eq!(parsed.dorsa.len(), 2);
        assert_ne!(parsed.dorsa[0].binding, parsed.dorsa[1].binding);
        assert!(!format!("{parsed:?}").contains("offline-password"));
        assert_eq!(parsed.default_gateway.as_deref(), Some("d2"));
        let database = crate::test_database::TestDatabase::new().await;
        let db = database.config.clone();
        let app = Application::configure()
            .replace_env(env)
            .with_providers(|providers| {
                providers.add(PaymentServiceProvider::default());
            })
            .with_config(move |cfg, _| {
                cfg.database.add_connection("payments", db);
                cfg.database.default = "payments".to_owned();
            })
            .create();
        app.boot().await.unwrap();
        let manager = app.resolve::<PaymentManager>().await;
        for name in ["d1", "d2"] {
            let operations = manager.gateways().operations(name).unwrap();
            assert!(operations.settle && operations.settlement_required && operations.inquiry);
            assert!(!operations.cancel && !operations.refund);
            assert_eq!(operations.reverse, name == "d2");
            assert!(
                manager
                    .gateways()
                    .capabilities(name)
                    .unwrap()
                    .repeatable_verification
            );
        }
        let sandbox = Env::from_iter([
            ("PAYMENT_DORSA_GATEWAYS", "d1"),
            ("PAYMENT_D1_ENVIRONMENT", "sandbox"),
            ("PAYMENT_D1_ACCOUNT_ID", "terminal-a"),
            ("PAYMENT_D1_ENDPOINT", "dorsa1"),
            ("PAYMENT_D1_TERMINAL_NUMBER", "12345678"),
            ("PAYMENT_D1_USERNAME", "offline-user"),
            ("PAYMENT_D1_PASSWORD", "offline-password"),
            ("PAYMENT_D1_MERCHANT_ORIGIN", "https://merchant.example"),
        ]);
        assert!(PaymentConfig::from_env(&sandbox).is_err());
    }
}

#[cfg(test)]
#[test]
fn unverified_direct_psp_configuration_is_blocked() {
    for name in [
        "PAYMENT_SEP_GATEWAYS",
        "PAYMENT_SADAD_GATEWAYS",
        "PAYMENT_BEHPARDAKHT_GATEWAYS",
        "PAYMENT_MELLAT_GATEWAYS",
        "PAYMENT_PARSIAN_GATEWAYS",
        "PAYMENT_SEPEHR_GATEWAYS",
    ] {
        let env = Env::from_iter([(name, "blocked")]);
        assert!(matches!(
            PaymentConfig::from_env(&env),
            Err(PaymentError::Gateway(DriverError::Core(
                crate::GatewayError::ProviderContractUnverified
            )))
        ));
    }
}
