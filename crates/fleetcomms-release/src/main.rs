//! Release signing for the auto-updater.
//!
//! - `keygen` makes the release key pair once. The private half goes into the
//!   repository's secret `FLEETCOMMS_UPDATE_SIGNING_KEY`, the public half into
//!   the variable `FLEETCOMMS_UPDATE_KEY`, which builds put into the client.
//! - `sign` writes `latest.json` and `latest.json.sig` for a built program.
//! - `verify` checks them the way the client does.

use anyhow::{Context, Result, bail};
use base64::Engine;
use clap::{Parser, Subcommand};
use fleetcomms_proto::update;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "fleetcomms-release")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Make a new release key pair.
    Keygen,
    /// Describe and sign a built program.
    Sign {
        /// The program, e.g. target/release/fleetcomms.exe.
        program: PathBuf,
        /// Its version, e.g. 0.2.0.
        #[arg(long)]
        version: String,
        /// Where latest.json and latest.json.sig go.
        #[arg(long, default_value = ".")]
        out: PathBuf,
        /// The base64 private key.
        #[arg(long, env = "FLEETCOMMS_UPDATE_SIGNING_KEY", hide_env_values = true)]
        key: String,
    },
    /// Check latest.json, its signature and the program.
    Verify {
        program: PathBuf,
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// The base64 public key.
        #[arg(long, env = "FLEETCOMMS_UPDATE_KEY")]
        public_key: String,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Keygen => {
            let key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
            let private = base64::engine::general_purpose::STANDARD.encode(key.as_bytes());
            println!(
                "Private key (repository secret FLEETCOMMS_UPDATE_SIGNING_KEY, keep it nowhere else):"
            );
            println!("  {private}");
            println!("Public key (repository variable FLEETCOMMS_UPDATE_KEY):");
            println!("  {}", update::public_key(&private)?);
        }
        Cmd::Sign {
            program,
            version,
            out,
            key,
        } => {
            if update::parse_version(&version).is_none() {
                bail!("the version must look like 0.2.0");
            }
            let bytes = std::fs::read(&program)
                .with_context(|| format!("reading {}", program.display()))?;
            let file = program
                .file_name()
                .and_then(|f| f.to_str())
                .context("program file name")?
                .to_string();
            let manifest = update::Manifest {
                version: version.trim_start_matches('v').to_string(),
                file,
                size: bytes.len() as u64,
                sha256: update::sha256_hex(&bytes),
            };
            let json = serde_json::to_vec_pretty(&manifest)?;
            let sig = update::sign(&json, &key)?;
            std::fs::create_dir_all(&out)?;
            std::fs::write(out.join("latest.json"), &json)?;
            std::fs::write(out.join("latest.json.sig"), &sig)?;
            println!(
                "Signed {} {} ({} bytes, sha256 {}).",
                manifest.file, manifest.version, manifest.size, manifest.sha256
            );
        }
        Cmd::Verify {
            program,
            dir,
            public_key,
        } => {
            let json = std::fs::read(dir.join("latest.json"))?;
            let sig = std::fs::read_to_string(dir.join("latest.json.sig"))?;
            let m = update::verify(&json, &sig, &public_key)?;
            update::check_file(&m, &std::fs::read(&program)?)?;
            println!(
                "OK: {} {} matches its signed description.",
                m.file, m.version
            );
        }
    }
    Ok(())
}
