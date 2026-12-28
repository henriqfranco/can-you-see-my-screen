//! Small text files that keep the person's choices from one time to the next.

use std::{fs, path::PathBuf};

use anyhow::{Context as _, Result};

pub const NAME: &str = "name.txt";
/// One app per line.
pub const LEFT_OUT: &str = "left-out.txt";

fn folder() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("this system has no settings folder")?.join(env!("CARGO_PKG_NAME")))
}

/// Empty when nothing was saved yet.
pub fn load(file: &str) -> String {
    folder().and_then(|folder| Ok(fs::read_to_string(folder.join(file))?)).unwrap_or_default()
}

pub fn save(file: &str, text: &str) -> Result<()> {
    let folder = folder()?;
    fs::create_dir_all(&folder)?;
    Ok(fs::write(folder.join(file), text)?)
}
