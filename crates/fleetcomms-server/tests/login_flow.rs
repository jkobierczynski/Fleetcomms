//! End-to-end test of the org server's HTTP API against a fake Discord.

use axum::Router;
use axum::body::Body;
use axum::extract::Path;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use ed25519_dalek::{Signer, SigningKey};
use fleetcomms_proto::*;
use fleetcomms_server::config::{Config, DiscordConfig, LiveKitConfig, RoleMapping};
use fleetcomms_server::{AppState, discord::Discord, routes};
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// Roles the fake Discord reports for user 42, changeable mid-test.
type Roles = Arc<Mutex<Option<Vec<&'static str>>>>;

async fn fake_discord(roles: Roles) -> String {
    let r1 = roles.clone();
    let r2 = roles.clone();
    let member = |roles: &Roles| match roles.lock().unwrap().clone() {
        // An empty role list stands in for "Discord is misconfigured or broken".
        Some(rs) if rs.is_empty() => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"message": "Unknown Guild", "code": 10004})),
        ),
        Some(rs) => (
            StatusCode::OK,
            axum::Json(json!({
                "user": {"id": "42", "username": "ace", "global_name": "Ace"},
                "nick": "Ace Pilot",
                "roles": rs,
            })),
        ),
        None => (
            StatusCode::NOT_FOUND,
            axum::Json(json!({"message": "Unknown Member", "code": 10007})),
        ),
    };
    let app = Router::new()
        .route(
            "/oauth2/token",
            post(|| async { axum::Json(json!({"access_token": "user-token"})) }),
        )
        .route(
            "/users/@me/guilds/{g}/member",
            get(move |Path(_g): Path<String>| {
                let r = r1.clone();
                async move { member(&r) }
            }),
        )
        .route(
            "/guilds/{g}/members/{u}",
            get(move |Path((_g, _u)): Path<(String, String)>| {
                let r = r2.clone();
                async move { member(&r) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config() -> Config {
    Config {
        public_url: "https://comms.test".into(),
        bind: "127.0.0.1:0".into(),
        // A file, not :memory:, so every pooled connection sees the same database.
        database_url: format!(
            "sqlite://{}",
            std::env::temp_dir()
                .join(format!("fleetcomms-test-{}.db", rand::random::<u64>()))
                .display()
        ),
        token_secret: "t".repeat(40),
        access_token_ttl_secs: 600,
        refresh_token_ttl_days: 30,
        discord: DiscordConfig {
            client_id: "cid".into(),
            client_secret: "csecret".into(),
            bot_token: "bot".into(),
            guild_id: "777".into(),
            unmapped_role: None,
            roles: vec![
                RoleMapping {
                    discord_role_id: "1".into(),
                    name: None,
                    app_role: AppRole::OrgAdmin,
                },
                RoleMapping {
                    discord_role_id: "2".into(),
                    name: None,
                    app_role: AppRole::Member,
                },
            ],
        },
        livekit: LiveKitConfig {
            url: "wss://lk.test".into(),
            // Nothing listens here; kicks are best effort and just log.
            api_url: Some("http://127.0.0.1:9".into()),
            api_key: "lkkey".into(),
            api_secret: "lksecret-lksecret-lksecret-lksecret".into(),
            token_ttl_secs: 600,
        },
    }
}

struct Api {
    app: Router,
}

impl Api {
    async fn webhook(
        &self,
        body: &str,
        auth: Option<&str>,
    ) -> (StatusCode, Vec<u8>, Option<String>) {
        let mut req = Request::builder().method("POST").uri("/livekit/webhook");
        if let Some(a) = auth {
            req = req.header(header::AUTHORIZATION, a);
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        (resp.status(), vec![], None)
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Vec<u8>, Option<String>) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req = match body {
            Some(b) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes, location)
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> T {
        let (status, bytes, _) = self.call(method, uri, token, body).await;
        assert!(
            status.is_success(),
            "{method} {uri}: {status} {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn query_param(url: &str, key: &str) -> String {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == key)
        .unwrap()
        .1
        .into_owned()
}

fn proof(key: &SigningKey, code: &str) -> (String, String) {
    (
        b64(key.verifying_key().as_bytes()),
        b64(&key.sign(&proof_message(code)).to_bytes()),
    )
}

async fn setup(roles: Roles) -> Api {
    let base = fake_discord(roles).await;
    let mut state = AppState::new(config()).await.unwrap();
    state.discord =
        Discord::new(state.cfg.discord.clone(), state.cfg.redirect_uri()).with_api_base(base);
    Api {
        app: routes::router(state),
    }
}

async fn discord_login(api: &Api, key: &SigningKey) -> SessionResponse {
    // 1. Client opens the browser at /auth/discord/start; server redirects to Discord.
    let (status, _, loc) = api
        .call(
            "GET",
            "/auth/discord/start?port=53682&state=client-xyz",
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let loc = loc.unwrap();
    assert!(loc.starts_with("https://discord.com/oauth2/authorize"));
    assert_eq!(query_param(&loc, "scope"), "identify guilds.members.read");
    let state = query_param(&loc, "state");

    // 2. Discord calls back; server checks membership and bounces to the loopback listener.
    let (status, body, loc) = api
        .call(
            "GET",
            &format!("/auth/discord/callback?code=dc&state={state}"),
            None,
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let loc = loc.unwrap();
    assert!(loc.starts_with("http://127.0.0.1:53682/callback?"));
    assert_eq!(query_param(&loc, "state"), "client-xyz");
    let code = query_param(&loc, "code");

    // 3. Client exchanges the one-time code, proving it holds the device key.
    let (pk, sig) = proof(key, &code);
    let session: SessionResponse = api
        .json(
            "POST",
            "/auth/exchange",
            None,
            Some(json!({"code": code, "device_public_key": pk, "signature": sig})),
        )
        .await;
    // The code is single use.
    let (status, _, _) = api
        .call(
            "POST",
            "/auth/exchange",
            None,
            Some(json!({"code": code, "device_public_key": pk, "signature": sig})),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    session
}

#[tokio::test]
async fn discord_login_channels_voice_invites_and_removal() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let api = setup(roles.clone()).await;
    let key = SigningKey::from_bytes(&[9u8; 32]);

    let session = discord_login(&api, &key).await;
    assert_eq!(session.user.id, "discord:42");
    assert_eq!(session.user.display_name, "Ace Pilot");
    assert_eq!(session.user.role, AppRole::OrgAdmin);
    assert_eq!(
        session.user.key_fingerprint,
        Some(key_fingerprint(key.verifying_key().as_bytes()))
    );
    let admin = session.access_token.as_str();

    // Org admin creates a channel and two groups.
    let ch: Channel = api
        .json(
            "POST",
            "/channels",
            Some(admin),
            Some(json!({"name": "Op Night"})),
        )
        .await;
    let cmd: Group = api
        .json(
            "POST",
            &format!("/channels/{}/groups", ch.id),
            Some(admin),
            Some(json!({"name": "Command net"})),
        )
        .await;
    let _wing: Group = api
        .json(
            "POST",
            &format!("/channels/{}/groups", ch.id),
            Some(admin),
            Some(json!({"name": "Wing Alpha"})),
        )
        .await;
    let (status, _, _) = api
        .call(
            "POST",
            "/channels",
            Some(admin),
            Some(json!({"name": "Op Night"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let chans: Vec<Channel> = api.json("GET", "/channels", Some(admin), None).await;
    assert_eq!(chans[0].groups.len(), 2);

    // Voice token for a group.
    let vt: VoiceTokenResponse = api
        .json(
            "POST",
            "/voice/token",
            Some(admin),
            Some(json!({"group_id": cmd.id})),
        )
        .await;
    assert_eq!(vt.access, VoiceAccess::Talk);
    assert_eq!(vt.url, "wss://lk.test");
    assert_eq!(vt.room, format!("fc_{}", cmd.id));

    // Invite a guest; guests get listen-only.
    let inv: InviteResponse = api
        .json(
            "POST",
            "/invites",
            Some(admin),
            Some(json!({"role": "guest"})),
        )
        .await;
    let guest_key = SigningKey::from_bytes(&[3u8; 32]);
    let typed = inv.code.to_lowercase(); // codes are case-insensitive
    let (pk, sig) = proof(&guest_key, &typed);
    let guest: SessionResponse = api
        .json(
            "POST",
            "/auth/invite",
            None,
            Some(json!({"code": typed, "display_name": "Ally Bob", "device_public_key": pk, "signature": sig})),
        )
        .await;
    assert_eq!(guest.user.role, AppRole::Guest);
    assert!(guest.user.id.starts_with("local:"));
    let vt: VoiceTokenResponse = api
        .json(
            "POST",
            "/voice/token",
            Some(&guest.access_token),
            Some(json!({"group_id": cmd.id})),
        )
        .await;
    assert_eq!(vt.access, VoiceAccess::Listen);
    // Guests cannot create channels, issue invites, or read the audit log.
    let (s1, _, _) = api
        .call(
            "POST",
            "/channels",
            Some(&guest.access_token),
            Some(json!({"name": "x"})),
        )
        .await;
    let (s2, _, _) = api
        .call(
            "POST",
            "/invites",
            Some(&guest.access_token),
            Some(json!({"role": "guest"})),
        )
        .await;
    let (s3, _, _) = api
        .call("GET", "/admin/audit", Some(&guest.access_token), None)
        .await;
    assert_eq!(
        (s1, s2, s3),
        (
            StatusCode::FORBIDDEN,
            StatusCode::FORBIDDEN,
            StatusCode::FORBIDDEN
        )
    );
    // The invite is single use.
    let (pk, sig) = proof(&guest_key, &inv.code);
    let (status, _, _) = api
        .call(
            "POST",
            "/auth/invite",
            None,
            Some(json!({"code": inv.code, "display_name": "Again", "device_public_key": pk, "signature": sig})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Demoted in Discord: refresh picks up the new role and rotates the refresh token.
    *roles.lock().unwrap() = Some(vec!["2"]);
    let refreshed: SessionResponse = api
        .json(
            "POST",
            "/auth/refresh",
            None,
            Some(json!({"refresh_token": session.refresh_token})),
        )
        .await;
    assert_eq!(refreshed.user.role, AppRole::Member);
    let (status, _, _) = api
        .call("GET", "/me", Some(&session.access_token), None)
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "an access token minted for the old role must stop working"
    );
    let (status, _, _) = api
        .call("GET", "/me", Some(&refreshed.access_token), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = api
        .call(
            "POST",
            "/auth/refresh",
            None,
            Some(json!({"refresh_token": session.refresh_token})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "old refresh token must not work twice"
    );

    // A broken Discord setup ("Unknown Guild") must not look like everyone leaving:
    // refresh keeps working on the last role snapshot.
    *roles.lock().unwrap() = Some(vec![]);
    let refreshed: SessionResponse = api
        .json(
            "POST",
            "/auth/refresh",
            None,
            Some(json!({"refresh_token": refreshed.refresh_token})),
        )
        .await;
    assert_eq!(refreshed.user.role, AppRole::Member);

    // Left the Discord server: refresh fails and the access token stops working at once.
    *roles.lock().unwrap() = None;
    let (status, _, _) = api
        .call(
            "POST",
            "/auth/refresh",
            None,
            Some(json!({"refresh_token": refreshed.refresh_token})),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = api
        .call("GET", "/me", Some(&refreshed.access_token), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // LiveKit reports the removed account joining with an older grant: the
    // webhook is accepted and the account is pulled from the room.
    let body = json!({
        "event": "participant_joined",
        "id": "ev1",
        "room": {"name": "fc_x"},
        "participant": {"identity": "discord:42"},
    })
    .to_string();
    // No LiveKit runs in this test, so the removal call fails: that must surface
    // as an error (LiveKit retries the webhook), not as a silent success.
    let (status, _, _) = api.webhook(&body, Some(&signed_webhook(&body))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    // An enabled account joining is left alone without calling LiveKit.
    let ok_body = json!({
        "event": "participant_joined",
        "id": "ev2",
        "room": {"name": "fc_x"},
        "participant": {"identity": guest.user.id},
    })
    .to_string();
    let (status, _, _) = api.webhook(&ok_body, Some(&signed_webhook(&ok_body))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = api.webhook(&body, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = api.webhook(&body, Some(&signed_webhook("{}"))).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "body must match the signed hash"
    );
}

fn signed_webhook(body: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    let hash =
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(body.as_bytes()));
    livekit_api::access_token::AccessToken::with_api_key(
        "lkkey",
        "lksecret-lksecret-lksecret-lksecret",
    )
    .with_sha256(&hash)
    .to_jwt()
    .unwrap()
}

#[tokio::test]
async fn members_without_a_mapped_role_are_refused() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["999"])));
    let api = setup(roles).await;
    let (_, _, loc) = api
        .call("GET", "/auth/discord/start?port=53682&state=s", None, None)
        .await;
    let state = query_param(&loc.unwrap(), "state");
    let (status, body, loc) = api
        .call(
            "GET",
            &format!("/auth/discord/callback?code=c&state={state}"),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(loc.is_none());
    assert!(String::from_utf8_lossy(&body).contains("No access yet"));
}

#[tokio::test]
async fn bad_device_proof_is_rejected() {
    let api = setup(Arc::new(Mutex::new(Some(vec!["2"])))).await;
    let key = SigningKey::from_bytes(&[1u8; 32]);
    let (pk, _) = proof(&key, "x");
    let (_, wrong_sig) = proof(&SigningKey::from_bytes(&[2u8; 32]), "x");
    let (status, _, _) = api
        .call(
            "POST",
            "/auth/exchange",
            None,
            Some(json!({"code": "x", "device_public_key": pk, "signature": wrong_sig})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
