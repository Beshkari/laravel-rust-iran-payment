fn main() {
    println!("cargo:rerun-if-changed=database/migrations");
    println!("cargo:rerun-if-changed=database/payment_migrations");
}
