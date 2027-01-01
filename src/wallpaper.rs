//! The picture behind the window, if the user has chosen one.
//!
//! A copy of it is kept beside the config, so the original can go. Only this
//! client ever sees it.

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::picture::{self, Pixels};

/// Without an extension: it is a JPEG or a PNG, whichever suits the picture,
/// and is read by what is in it.
fn path() -> PathBuf {
    crate::config::config_dir().join("wallpaper")
}

/// Keeps the picture in `file` as the wallpaper, and hands back its pixels.
pub fn choose(file: &std::path::Path) -> Result<Pixels> {
    let (bytes, pixels) = picture::prepare_wallpaper(&picture::read_file(file)?)?;
    let target = path();
    let failed = || tr!("could not write {}", "не удалось записать {}", "не вдалося записати {}", "nije moguće upisati {}", target.display());
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).with_context(failed)?;
    }
    // Beside it first, so a write cut short does not cost the old one.
    let fresh = target.with_extension("tmp");
    std::fs::write(&fresh, bytes)
        .and_then(|()| std::fs::rename(&fresh, &target))
        .with_context(failed)?;
    Ok(pixels)
}

/// The wallpaper from the last run. `None` if there is none.
pub fn load() -> Option<Pixels> {
    picture::decode_wallpaper(&std::fs::read(path()).ok()?)
}

pub fn remove() -> std::io::Result<()> {
    match std::fs::remove_file(path()) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}
