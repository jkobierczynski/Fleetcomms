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
/// The largest manifest or signature it reads.
const MAX_SMALL: u64 = 64 * 1024;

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

async fn open(client: &reqwest::Client, url: &str, limit: u64) -> Result<reqwest::Response> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetching {url}"))?;
    if !resp.status().is_success() {
        bail!("{url}: {}", resp.status());
    }
    if resp.content_length().is_some_and(|n| n > limit) {
        bail!("{url} is larger than expected");
    }
    Ok(resp)
}

/// A small file (manifest, signature), read up to `MAX_SMALL` bytes.
async fn get_small(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let mut resp = open(client, url, MAX_SMALL).await?;
    let mut out = Vec::new();
    while let Some(piece) = resp.chunk().await? {
        if out.len() + piece.len() > MAX_SMALL as usize {
            bail!("{url} is larger than expected");
        }
        out.extend_from_slice(&piece);
    }
    Ok(out)
}

/// Writes a download to `file`, checking it against the manifest as it
/// comes: refuses the first byte past the expected size. Dropped without
/// `finish`, or failing, it removes the file.
struct Sink<'a> {
    m: &'a Manifest,
    file: PathBuf,
    out: Option<std::fs::File>,
    check: update::Download,
}

impl<'a> Sink<'a> {
    fn new(m: &'a Manifest, file: &Path) -> Result<Self> {
        let out =
            std::fs::File::create(file).with_context(|| format!("writing {}", file.display()))?;
        Ok(Self {
            m,
            file: file.to_path_buf(),
            out: Some(out),
            check: update::Download::default(),
        })
    }

    fn add(&mut self, piece: &[u8]) -> Result<()> {
        use std::io::Write;
        self.check.add(self.m, piece)?;
        self.out.as_mut().expect("open").write_all(piece)?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        let out = self.out.take().expect("open");
        out.sync_all()?;
        drop(out);
        std::mem::take(&mut self.check).finish(self.m)?;
        // Checked: keep the file.
        self.file = PathBuf::new();
        Ok(())
    }
}

impl Drop for Sink<'_> {
    fn drop(&mut self) {
        self.out.take();
        if !self.file.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.file);
        }
    }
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
    let json = get_small(&client, &format!("{base}/latest.json")).await?;
    let sig = get_small(&client, &format!("{base}/latest.json.sig")).await?;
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
    let exe = std::env::current_exe().context("finding this program")?;
    let new = new_path(&exe);
    let mut resp = open(&http()?, &url, m.size).await?;
    let mut sink = Sink::new(m, &new)?;
    while let Some(piece) = resp.chunk().await? {
        sink.add(&piece)?;
    }
    sink.finish()?;
    tokio::task::spawn_blocking(move || swap(&exe)).await?
}

fn new_path(exe: &Path) -> PathBuf {
    exe.with_file_name("fleetcomms.new.exe")
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_file_name("fleetcomms.old.exe")
}

/// Put the checked download where `exe` is, keeping the old program until
/// the next start.
fn swap(exe: &Path) -> Result<()> {
    let new = new_path(exe);
    let old = old_path(exe);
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
        std::fs::write(new_path(&exe), b"new").unwrap();
        swap(&exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(old_path(&exe)).unwrap(), b"old");
        assert!(!dir.join("fleetcomms.new.exe").exists());
        // A second update replaces the leftover old program.
        std::fs::write(new_path(&exe), b"newer").unwrap();
        swap(&exe).unwrap();
        assert_eq!(std::fs::read(old_path(&exe)).unwrap(), b"new");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn manifest(body: &[u8]) -> Manifest {
        Manifest {
            version: "9.9.9".into(),
            file: "fleetcomms.exe".into(),
            size: body.len() as u64,
            sha256: update::sha256_hex(body),
        }
    }

    fn run(m: &Manifest, pieces: &[&[u8]], file: &Path) -> Result<usize> {
        let mut sink = Sink::new(m, file)?;
        for (i, p) in pieces.iter().enumerate() {
            if sink.add(p).is_err() {
                return Ok(i);
            }
        }
        sink.finish()?;
        Ok(pieces.len())
    }

    #[test]
    fn downloads_are_checked_while_they_stream() {
        let dir = std::env::temp_dir().join(format!("fc-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("fleetcomms.new.exe");
        let m = manifest(b"hello world");
        assert_eq!(run(&m, &[b"hello ", b"world"], &file).unwrap(), 2);
        assert_eq!(std::fs::read(&file).unwrap(), b"hello world");
        // Too long: refused at the piece that goes past the size, file removed.
        let big = vec![0u8; 1 << 20];
        assert_eq!(run(&m, &[b"hello ", b"world!", &big], &file).unwrap(), 1);
        assert!(!file.exists());
        // Too short, and changed bytes.
        assert!(run(&m, &[b"hello"], &file).is_err());
        assert!(run(&m, &[b"hello there"], &file).is_err());
        assert!(!file.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
