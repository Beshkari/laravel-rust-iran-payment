use laravel_rust_iran_payment::zarinpal::{Environment, Zarinpal, ZarinpalConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = ZarinpalConfig::sandbox("00000000-0000-4000-8000-000000000001")?;
    assert_eq!(config.environment(), Environment::Sandbox);
    let _gateway = Zarinpal::new(config)?;
    println!("Sandbox client configured");
    Ok(())
}
