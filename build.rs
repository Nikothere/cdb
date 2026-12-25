use std::path::Path;

fn main() {
    record_target();
    embed_admin_key();
    let config = slint_build::CompilerConfiguration::new().with_style("material".into())
        // Compiled in rather than read from disk: the app is one file.
        .with_bundled_translations("lang")
        // The catalogue is keyed by the English text alone.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile Slint UI");
}

/// Bakes the root's private key into the binary - but only when asked to,
/// explicitly.
///
/// This is what the whole admin story rests on: root authority is in the
/// build that holds the key and in no other, and a build without it cannot
/// sign an order anybody else will obey (see `src/admin.rs`). Root authority
/// also cannot be revoked, so a binary that carries the key by accident
/// cannot be taken back - it has already made every one of its users the
/// root, permanently.
///
/// That is not a hypothetical: it happened. An ordinary
/// `cargo build --release --target x86_64-pc-windows-gnu` picked the key out
/// of `admin_key.hex`, the resulting .exe went into a public release, and
/// the only remedy was to generate a new root key and make every older
/// build unable to speak the protocol.
///
/// So the default is now the safe one: a plain build is the ordinary client,
/// whether or not `admin_key.hex` is sitting right there, and the key goes
/// in only when `CDB_ROOT_BUILD=1` says it should. Forgetting that flag
/// costs a rebuild; forgetting the old opt-out cost a root key.
fn embed_admin_key() {
    println!("cargo:rerun-if-changed=admin_key.hex");
    println!("cargo:rerun-if-env-changed=CDB_ADMIN_SECRET_KEY");
    println!("cargo:rerun-if-env-changed=CDB_ROOT_BUILD");

    if std::env::var("CDB_ROOT_BUILD").as_deref() != Ok("1") {
        if Path::new("admin_key.hex").exists() {
            // Said out loud, so a root build that was meant to be one is not
            // quietly shipped as a client either.
            println!(
                "cargo:warning=admin_key.hex is present but ignored: \
                 set CDB_ROOT_BUILD=1 to build the root binary"
            );
        }
        return;
    }

    // The environment wins, so a root build can be made from a key that
    // never touches the working tree.
    let from_env = std::env::var("CDB_ADMIN_SECRET_KEY").ok().filter(|k| !k.trim().is_empty());
    let key = match from_env {
        Some(key) => key,
        None => match std::fs::read_to_string(Path::new("admin_key.hex")) {
            Ok(key) => key,
            Err(_) => panic!(
                "CDB_ROOT_BUILD=1 was set but there is no key: put the root secret in \
                 admin_key.hex or in CDB_ADMIN_SECRET_KEY"
            ),
        },
    };
    let key = key.trim();
    if key.is_empty() {
        panic!("CDB_ROOT_BUILD=1 was set but the root key is empty");
    }
    if key.len() != 64 || !key.chars().all(|c| c.is_ascii_hexdigit()) {
        panic!("admin_key.hex must hold a 32-byte ed25519 secret key as 64 hex characters");
    }
    println!("cargo:rustc-env=CDB_ADMIN_SECRET_KEY={key}");
}

/// Records which platform this binary was built for, so the updater can ask
/// GitHub for the asset that matches it (see `update::asset_names`).
///
/// `TARGET` is only set while the build script runs, which is why it is
/// turned into a compiled-in string here rather than read at startup: a
/// Windows build cross-compiled on this machine has to look for the Windows
/// asset, not for whatever the running machine happens to be.
fn record_target() {
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".into());
    println!("cargo:rustc-env=CDB_TARGET={target}");
}
