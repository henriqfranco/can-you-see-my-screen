//! Remembers the last name used, so nobody has to type it every time the app opens.

use std::{fs, path::PathBuf};

use anyhow::{Context as _, Result};

fn folder() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("this system has no settings folder")?.join(env!("CARGO_PKG_NAME")))
}

/// Empty when no name was saved yet.
pub fn load() -> String {
    folder().and_then(|folder| Ok(fs::read_to_string(folder.join("name.txt"))?)).unwrap_or_default()
}

pub fn save(name: &str) -> Result<()> {
    let folder = folder()?;
    fs::create_dir_all(&folder)?;
    Ok(fs::write(folder.join("name.txt"), name)?)
}
