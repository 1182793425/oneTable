use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let ts = std::env::var("ONETABLE_BUILD_TS").unwrap_or_else(|_| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string()
    });
    println!("cargo:rustc-env=ONETABLE_BUILD_TS={ts}");
    println!("cargo:rerun-if-env-changed=ONETABLE_BUILD_TS");
    println!("cargo:rerun-if-changed=Cargo.toml");
}
