use std::path::Path;

fn main() {
    embed_admin_key();
    let config = slint_build::CompilerConfiguration::new().with_style("material".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile Slint UI");
}

/// Bakes the admin authority's private key into the binary, if this checkout
/// has one.
///
/// This is what the whole admin story rests on: the Admin panel is in the
/// build that holds the key and in no other, and a build without it cannot
/// sign an order anybody else will obey (see `src/admin.rs`). So the key
/// file is kept out of git, and a checkout without it simply builds the
/// ordinary client.
fn embed_admin_key() {
    println!("cargo:rerun-if-changed=admin_key.hex");
    println!("cargo:rerun-if-env-changed=CDB_ADMIN_SECRET_KEY");

    // The environment wins, so a release can be built from a key that never
    // touches the working tree.
    let from_env = std::env::var("CDB_ADMIN_SECRET_KEY").ok();
    let key = match from_env {
        Some(key) => key,
        None => match std::fs::read_to_string(Path::new("admin_key.hex")) {
            Ok(key) => key,
            // No key: an ordinary client, with no panel and no authority.
            Err(_) => return,
        },
    };
    let key = key.trim();
    if key.is_empty() {
        return;
    }
    if key.len() != 64 || !key.chars().all(|c| c.is_ascii_hexdigit()) {
        panic!("admin_key.hex must hold a 32-byte ed25519 secret key as 64 hex characters");
    }
    println!("cargo:rustc-env=CDB_ADMIN_SECRET_KEY={key}");
}
