//! Sign-in: Discord via the browser and a temporary 127.0.0.1 listener, or an invite code.

use crate::api::Api;
use crate::store;
use anyhow::{Context, Result, bail};
use ed25519_dalek::Signer;
use fleetcomms_proto::*;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const DONE_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Fleetcomms</title>\
<body style=\"font-family:system-ui;background:#0b1220;color:#dbe4f0;padding:3rem\">\
<h1>Signed in</h1><p>You can close this tab and go back to Fleetcomms.</p></body>";

fn proof(code: &str) -> Result<(String, String)> {
    let key = store::device_key()?;
    let sig = key.sign(&proof_message(code));
    Ok((b64(key.verifying_key().as_bytes()), b64(&sig.to_bytes())))
}

/// Log in with Discord. Opens the browser at the org server, which sends it on
/// to Discord and finally back to our loopback listener with a one-time code.
pub async fn discord(server: &str) -> Result<UserInfo> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("opening loopback listener")?;
    let port = listener.local_addr()?.port();
    let state = {
        let mut b = [0u8; 24];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut b);
        b64(&b)
    };
    let mut start = url::Url::parse(&format!(
        "{}/auth/discord/start",
        server.trim_end_matches('/')
    ))
    .context("invalid server URL")?;
    start
        .query_pairs_mut()
        .append_pair("port", &port.to_string())
        .append_pair("state", &state);

    println!("Opening your browser to sign in with Discord...");
    println!("If it does not open, visit:\n  {start}");
    let _ = open::that(start.as_str());

    let code = tokio::time::timeout(Duration::from_secs(300), wait_for_code(&listener, &state))
        .await
        .context("timed out waiting for the browser sign-in")??;

    let (pk, sig) = proof(&code)?;
    let mut api = Api::new(server);
    let session: SessionResponse = api
        .post_public(
            "/auth/exchange",
            &ExchangeRequest {
                code,
                device_public_key: pk,
                signature: sig,
            },
        )
        .await?;
    let user = session.user.clone();
    api.adopt(session)?;
    Ok(user)
}

async fn wait_for_code(listener: &TcpListener, expected_state: &str) -> Result<String> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await?;
        let req = String::from_utf8_lossy(&buf[..n]);
        let Some(target) = req.lines().next().and_then(|l| l.split_whitespace().nth(1)) else {
            continue;
        };
        let Ok(u) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
            continue;
        };
        if u.path() != "/callback" {
            let _ = sock
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        }
        let get = |k: &str| {
            u.query_pairs()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.into_owned())
        };
        let (Some(code), Some(state)) = (get("code"), get("state")) else {
            continue;
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            DONE_PAGE.len(),
            DONE_PAGE
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        if state != expected_state {
            bail!("sign-in state did not match; try again");
        }
        return Ok(code);
    }
}

/// Redeem an invite code for a local account (no Discord needed).
pub async fn invite(server: &str, code: &str, display_name: &str) -> Result<UserInfo> {
    let (pk, sig) = proof(code)?;
    let mut api = Api::new(server);
    let session: SessionResponse = api
        .post_public(
            "/auth/invite",
            &RedeemInviteRequest {
                code: code.into(),
                display_name: display_name.into(),
                device_public_key: pk,
                signature: sig,
            },
        )
        .await?;
    let user = session.user.clone();
    api.adopt(session)?;
    Ok(user)
}
