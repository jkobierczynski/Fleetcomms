//! The updater: looks for a newer release, checks its signed description
//! against the release key built into this program, downloads it, checks
//! size and SHA-256, and only then swaps it in. The running program is moved
//! aside (Windows allows renaming a running .exe) and removed on the next
//! start.

use anyhow::{Context, Result, bail};
use fleetcomms_proto::update::{self, Manifest};
use std::path::{Path, PathBuf};

/// The release key's public half, given to the build by the release workflow.
/// Builds without it (local builds) cannot update themselves.
pub const PUBLIC_KEY: Option<&str> = option_env!("FLEETCOMMS_UPDATE_KEY");

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// Where releases are published.
const REPO: &str = env!("CARGO_PKG_REPOSITORY");

/// The largest program the updater accepts.
const MAX_SIZE: u64 = 300 * 1024 * 1024;

fn http() -> Result<reqwest::Client> {
    // GitHub sends release downloads on to its file servers; follow only
    // HTTPS hops to GitHub's own hosts.
    let policy = reqwest::redirect::Policy::custom(|a| {
        let ok = a.url().scheme() == "https"
            && a.url().host_str().is_some_and(|h| {
                h == "github.com"
                    || h.ends_with(".github.com")
                    || h.ends_with(".githubusercontent.com")
            });
        if a.previous().len() > 5 || !ok {
            a.stop()
        } else {
            a.follow()
        }
    });
    Ok(reqwest::Client::builder()
        .user_agent(concat!("fleetcomms-updater/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(300))
        .redirect(policy)
        .build()?)
}

async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetching {url}"))?;
    if !resp.status().is_success() {
        bail!("{url}: {}", resp.status());
    }
    Ok(resp.bytes().await?.to_vec())
}

/// The newest signed release, if it is newer than this program.
pub async fn check() -> Result<Option<Manifest>> {
    let Some(key) = PUBLIC_KEY else {
        bail!(
            "this build has no release key, so it cannot update itself; download new versions by hand"
        );
    };
    let client = http()?;
    let base = format!("{}/releases/latest/download", REPO.trim_end_matches('/'));
    let json = get(&client, &format!("{base}/latest.json")).await?;
    let sig = get(&client, &format!("{base}/latest.json.sig")).await?;
    let m = update::verify(&json, &String::from_utf8_lossy(&sig), key)?;
    Ok(update::is_newer(&m.version, CURRENT).then_some(m))
}

/// Download, check and swap in a release. Takes effect on the next start.
pub async fn install(m: &Manifest) -> Result<()> {
    if m.size > MAX_SIZE {
        bail!("the update is unexpectedly large ({} bytes)", m.size);
    }
    let url = format!(
        "{}/releases/download/v{}/{}",
        REPO.trim_end_matches('/'),
        m.version,
        m.file
    );
    let bytes = get(&http()?, &url).await?;
    update::check_file(m, &bytes)?;
    let exe = std::env::current_exe().context("finding this program")?;
    tokio::task::spawn_blocking(move || swap(&exe, &bytes)).await?
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_file_name("fleetcomms.old.exe")
}

/// Put `bytes` where `exe` is, keeping the old program until the next start.
fn swap(exe: &Path, bytes: &[u8]) -> Result<()> {
    let new = exe.with_file_name("fleetcomms.new.exe");
    let old = old_path(exe);
    std::fs::write(&new, bytes).with_context(|| format!("writing {}", new.display()))?;
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(e).with_context(|| format!("moving {} aside", exe.display()));
    }
    if let Err(e) = std::fs::rename(&new, exe) {
        // Put the running program back where it was.
        let _ = std::fs::rename(&old, exe);
        let _ = std::fs::remove_file(&new);
        return Err(e).with_context(|| format!("putting the update at {}", exe.display()));
    }
    Ok(())
}

/// Remove the program an earlier update replaced.
pub fn clean_up() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(old_path(&exe));
    }
}

/// Start the program again (after an update) as a new process.
pub fn restart() -> Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_replaces_and_keeps_the_old_one() {
        let dir = std::env::temp_dir().join(format!("fc-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("fleetcomms.exe");
        std::fs::write(&exe, b"old").unwrap();
        swap(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(old_path(&exe)).unwrap(), b"old");
        assert!(!dir.join("fleetcomms.new.exe").exists());
        // A second update replaces the leftover old program.
        swap(&exe, b"newer").unwrap();
        assert_eq!(std::fs::read(old_path(&exe)).unwrap(), b"new");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
