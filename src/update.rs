//! Finds a newer version on the releases page and puts it in this program's place.

use std::{env, fs, io::Read as _, path::Path, process::Command, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use flate2::read::GzDecoder;
use tokio::sync::watch;

const RELEASES: &str = "https://github.com/henriqfranco/can-you-see-my-screen/releases";

/// Where the program that was replaced stays until the next start: Windows doesn't delete a program that is open.
const REPLACED: &str = "replaced";

/// Returns the newest version's tag, if it is newer than this program.
pub async fn check() -> Result<Option<String>> {
    fs::remove_file(env::current_exe()?.with_extension(REPLACED)).ok();
    Ok(Some(newest().await?).filter(|tag| is_newer(tag, env!("CARGO_PKG_VERSION"))))
}

/// Downloads that version, puts it in this program's place and opens it. `progress` is the download's, up to 100.
pub async fn install(tag: &str, progress: watch::Sender<u8>) -> Result<()> {
    let program = download(tag, &progress).await.context("the download failed")?;
    let path = env::current_exe()?;
    replace(&path, &program).context("the program's folder can't be changed")?;
    Command::new(path).spawn().context("the new version didn't open")?;
    Ok(())
}

async fn newest() -> Result<String> {
    // This address redirects to the newest version's page, which ends in its tag.
    let page = client()?.head(format!("{RELEASES}/latest")).send().await?.error_for_status()?;
    Ok(page.url().path().rsplit('/').next().unwrap_or_default().to_string())
}

async fn download(tag: &str, progress: &watch::Sender<u8>) -> Result<Vec<u8>> {
    let file = format!("{RELEASES}/download/{tag}/update-{}-{}.gz", env::consts::OS, env::consts::ARCH);
    let mut answer = client()?.get(file).send().await?.error_for_status()?;
    // Without a size, the progress just stays at zero.
    let size = answer.content_length().unwrap_or(u64::MAX).max(1);
    let mut packed = Vec::new();
    while let Some(part) = answer.chunk().await? {
        packed.extend_from_slice(&part);
        progress.send_replace((packed.len() as u64 * 100 / size) as u8);
    }
    let mut program = Vec::new();
    GzDecoder::new(&packed[..]).read_to_end(&mut program)?;
    Ok(program)
}

fn client() -> Result<reqwest::Client> {
    // reqwest comes without encryption of its own here. Fails when already installed, which is fine.
    Arc::unwrap_or_clone(iroh::tls::default_provider()).install_default().ok();
    let limit = Duration::from_secs(20);
    Ok(reqwest::Client::builder().connect_timeout(limit).read_timeout(limit).build()?)
}

fn is_newer(tag: &str, current: &str) -> bool {
    let numbers = |version: &str| version.split('.').map(|n| n.parse::<u32>().ok()).collect::<Option<Vec<_>>>();
    // Anything that isn't a version becomes `None`, which is lower than every version.
    numbers(tag.trim_start_matches('v')) > numbers(current)
}

fn replace(path: &Path, program: &[u8]) -> Result<()> {
    let (new, old) = (path.with_extension("new"), path.with_extension(REPLACED));
    fs::write(&new, program)?;
    fs::set_permissions(&new, fs::metadata(path)?.permissions())?;
    // Windows doesn't overwrite a program that is open, but lets it be renamed.
    fs::rename(path, &old)?;
    fs::rename(&new, path).inspect_err(|_| _ = fs::rename(&old, path))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_higher_version_is_an_update() {
        assert!(is_newer("v0.4.1", "0.4.0") && is_newer("v0.10.0", "0.9.9") && is_newer("v1.0.0", "0.9.9"));
        for tag in ["v0.4.0", "v0.3.9", "releases", "v0.5.0-beta", ""] {
            assert!(!is_newer(tag, "0.4.0"), "{tag}");
        }
    }

    #[test]
    fn replacing_keeps_the_program_usable() {
        let folder = env::temp_dir().join(format!("can-you-see-my-screen-test-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("app.exe");
        fs::copy(env::current_exe().unwrap(), &path).unwrap();
        let permissions = fs::metadata(&path).unwrap().permissions();
        replace(&path, b"version 2").unwrap();
        replace(&path, b"version 3").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"version 3");
        assert_eq!(fs::read(folder.join("app.replaced")).unwrap(), b"version 2");
        assert_eq!(fs::metadata(&path).unwrap().permissions(), permissions);
        assert!(!folder.join("app.new").exists());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[tokio::test]
    #[ignore = "needs internet"]
    async fn finds_the_newest_release() {
        let tag = newest().await.unwrap();
        assert!(is_newer(&tag, "0.0.0"), "{tag}");
    }
}
