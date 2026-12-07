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
        // Discord down.
        Some(rs) if rs == ["down"] => (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({"message": "down", "code": 0})),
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
        limits: Default::default(),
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

    /// A request with a binary body; returns status, body and content type.
    async fn raw(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>, Option<String>) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(body))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes, ct)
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
            Some(json!({"name": "Command net", "kind": "command"})),
        )
        .await;
    assert_eq!(cmd.kind, GroupKind::Command);
    let wing: Group = api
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

    // An Org admin runs every channel: command net and broadcast, both talk.
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(admin),
            Some(json!({"channel_id": ch.id})),
        )
        .await;
    assert_eq!(plan.url, "wss://lk.test");
    let nets: Vec<_> = plan.grants.iter().map(|g| (g.net, g.access)).collect();
    assert_eq!(
        nets,
        vec![
            (Net::Command, VoiceAccess::Talk),
            (Net::Broadcast, VoiceAccess::Talk)
        ]
    );
    assert_eq!(plan.grants[0].room, format!("fc_{}", cmd.id));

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
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(&guest.access_token),
            Some(json!({"channel_id": ch.id, "join_group": wing.id})),
        )
        .await;
    let nets: Vec<_> = plan.grants.iter().map(|g| (g.net, g.access)).collect();
    assert_eq!(
        nets,
        vec![
            (Net::Primary, VoiceAccess::Listen),
            (Net::Broadcast, VoiceAccess::Listen)
        ]
    );
    // Guests may not monitor, and nobody self-joins the command net.
    let (s1, _, _) = api
        .call(
            "POST",
            "/voice/plan",
            Some(&guest.access_token),
            Some(json!({"channel_id": ch.id, "monitor": [cmd.id]})),
        )
        .await;
    let (s2, _, _) = api
        .call(
            "POST",
            "/voice/plan",
            Some(&guest.access_token),
            Some(json!({"channel_id": ch.id, "join_group": cmd.id})),
        )
        .await;
    assert_eq!((s1, s2), (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN));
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
    // An account joining a room it may be in, without talk rights it lacks, is
    // left alone without calling LiveKit.
    let ok_body = json!({
        "event": "participant_joined",
        "id": "ev2",
        "room": {"name": format!("fc_{}", wing.id)},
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

/// A local account made from an invite code.
async fn invited(api: &Api, admin: &str, role: &str, name: &str, seed: u8) -> SessionResponse {
    let inv: InviteResponse = api
        .json("POST", "/invites", Some(admin), Some(json!({"role": role})))
        .await;
    let key = SigningKey::from_bytes(&[seed; 32]);
    let (pk, sig) = proof(&key, &inv.code);
    api.json(
        "POST",
        "/auth/invite",
        None,
        Some(json!({"code": inv.code, "display_name": name, "device_public_key": pk, "signature": sig})),
    )
    .await
}

fn nets(plan: &VoicePlan) -> Vec<(Net, String, VoiceAccess)> {
    plan.grants
        .iter()
        .map(|g| (g.net, g.name.clone(), g.access))
        .collect()
}

#[tokio::test]
async fn groups_leads_commanders_kicks_mutes_and_templates() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let api = setup(roles).await;
    let admin = discord_login(&api, &SigningKey::from_bytes(&[9u8; 32]))
        .await
        .access_token;
    let admin = admin.as_str();
    let fc = invited(&api, admin, "fleet_command", "Fleet Fay", 11).await;
    let ann = invited(&api, admin, "member", "Ann", 12).await;
    let ben = invited(&api, admin, "member", "Ben", 13).await;
    let (fc_t, ann_t, ben_t) = (
        fc.access_token.as_str(),
        ann.access_token.as_str(),
        ben.access_token.as_str(),
    );

    // A template stamps the groups onto a new channel.
    let t: Template = api
        .json(
            "POST",
            "/templates",
            Some(admin),
            Some(json!({"name": "Mining op", "groups": [
                {"name": "Command net", "kind": "command"},
                {"name": "Escort"}, {"name": "Mining"}
            ]})),
        )
        .await;
    let ch: Channel = api
        .json(
            "POST",
            "/channels",
            Some(admin),
            Some(json!({"name": "Op"})),
        )
        .await;
    let added: Vec<Group> = api
        .json(
            "POST",
            &format!("/channels/{}/apply-template", ch.id),
            Some(admin),
            Some(json!({"template_id": t.id})),
        )
        .await;
    assert_eq!(added.len(), 3);
    // Applying it again adds nothing.
    let again: Vec<Group> = api
        .json(
            "POST",
            &format!("/channels/{}/apply-template", ch.id),
            Some(admin),
            Some(json!({"template_id": t.id})),
        )
        .await;
    assert!(again.is_empty());
    let (escort, mining) = (&added[1], &added[2]);
    // A second command net is refused.
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/groups", ch.id),
            Some(admin),
            Some(json!({"name": "Cmd 2", "kind": "command"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Fleet command does not run the channel until an Org admin appoints them.
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/assign", ch.id),
            Some(fc_t),
            Some(json!({"user_id": ann.user.id, "group_id": escort.id})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/commanders", ch.id),
            Some(fc_t),
            Some(json!({"user_id": fc.user.id})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Members cannot run channels.
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/commanders", ch.id),
            Some(admin),
            Some(json!({"user_id": ann.user.id})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/commanders", ch.id),
            Some(admin),
            Some(json!({"user_id": fc.user.id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Now Fleet command assigns Ann to Escort, makes her lead, and locks Mining.
    for (uri, body) in [
        (
            "assign",
            json!({"user_id": ann.user.id, "group_id": escort.id}),
        ),
        ("leads", json!({"user_id": ann.user.id})),
    ] {
        let (status, b, _) = api
            .call(
                "POST",
                &format!("/channels/{}/{uri}", ch.id),
                Some(fc_t),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    }
    let locked: Group = api
        .json(
            "PATCH",
            &format!("/groups/{}", mining.id),
            Some(fc_t),
            Some(json!({"locked": true})),
        )
        .await;
    assert!(locked.locked);

    // Ann, a lead: own group, command net, broadcast (listen).
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(ann_t),
            Some(json!({"channel_id": ch.id})),
        )
        .await;
    assert_eq!(
        nets(&plan),
        vec![
            (Net::Primary, "Escort".into(), VoiceAccess::Talk),
            (Net::Command, "Command net".into(), VoiceAccess::Talk),
            (Net::Broadcast, "Op broadcast".into(), VoiceAccess::Listen),
        ]
    );
    // Fleet command put her there, so she cannot move herself.
    let (status, _, _) = api
        .call(
            "POST",
            "/voice/plan",
            Some(ann_t),
            Some(json!({"channel_id": ch.id, "join_group": mining.id})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Ben must pick a group; Mining is locked, Escort is open. He may monitor Mining.
    let (status, _, _) = api
        .call(
            "POST",
            "/voice/plan",
            Some(ben_t),
            Some(json!({"channel_id": ch.id})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = api
        .call(
            "POST",
            "/voice/plan",
            Some(ben_t),
            Some(json!({"channel_id": ch.id, "join_group": mining.id})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(ben_t),
            Some(json!({"channel_id": ch.id, "join_group": escort.id, "monitor": [mining.id]})),
        )
        .await;
    assert_eq!(
        nets(&plan),
        vec![
            (Net::Primary, "Escort".into(), VoiceAccess::Talk),
            (Net::Broadcast, "Op broadcast".into(), VoiceAccess::Listen),
            (Net::Monitor, "Mining".into(), VoiceAccess::Listen),
        ]
    );

    // Roster shows both, lead first.
    let roster: Roster = api
        .json(
            "GET",
            &format!("/channels/{}/roster", ch.id),
            Some(ben_t),
            None,
        )
        .await;
    let names: Vec<_> = roster
        .members
        .iter()
        .map(|m| (m.display_name.as_str(), m.is_lead))
        .collect();
    assert_eq!(names, vec![("Ann", true), ("Ben", false)]);
    assert_eq!(roster.commanders, vec![fc.user.id.clone()]);

    // Ann (lead) mutes Ben: he only listens. Ben cannot mute Ann.
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/mute", ch.id),
            Some(ben_t),
            Some(json!({"user_id": ann.user.id})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/mute", ch.id),
            Some(ann_t),
            Some(json!({"user_id": ben.user.id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(ben_t),
            Some(json!({"channel_id": ch.id})),
        )
        .await;
    assert_eq!(plan.grants[0].access, VoiceAccess::Listen);
    let roster: Roster = api
        .json(
            "GET",
            &format!("/channels/{}/roster", ch.id),
            Some(ann_t),
            None,
        )
        .await;
    assert!(
        roster
            .members
            .iter()
            .any(|m| m.display_name == "Ben" && m.muted)
    );

    // Fleet command kicks Ben: no plan, no self-join, until assigned again.
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/kick", ch.id),
            Some(fc_t),
            Some(json!({"user_id": ben.user.id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = api
        .call(
            "POST",
            "/voice/plan",
            Some(ben_t),
            Some(json!({"channel_id": ch.id, "join_group": escort.id})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/assign", ch.id),
            Some(fc_t),
            Some(json!({"user_id": ben.user.id, "group_id": mining.id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(ben_t),
            Some(json!({"channel_id": ch.id})),
        )
        .await;
    assert_eq!(plan.grants[0].name, "Mining");

    // Dissolving a group unassigns its members.
    let (status, _, _) = api
        .call(
            "DELETE",
            &format!("/groups/{}", mining.id),
            Some(fc_t),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = api
        .call(
            "POST",
            "/voice/plan",
            Some(ben_t),
            Some(json!({"channel_id": ch.id})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Every admin action is in the audit log.
    let log: Vec<Value> = api.json("GET", "/admin/audit", Some(admin), None).await;
    let actions: Vec<_> = log.iter().map(|e| e["action"].as_str().unwrap()).collect();
    for a in [
        "template_saved",
        "template_applied",
        "commander_appointed",
        "member_assigned",
        "lead_appointed",
        "group_updated",
        "joined_group",
        "muted",
        "kicked",
        "group_dissolved",
    ] {
        assert!(actions.contains(&a), "missing {a} in {actions:?}");
    }
}

fn room<'a>(rooms: &'a [ChatRoom], name: &str) -> &'a ChatRoom {
    rooms
        .iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("no room {name} in {rooms:?}"))
}

fn names(rooms: &[ChatRoom]) -> Vec<&str> {
    rooms.iter().map(|r| r.name.as_str()).collect()
}

#[tokio::test]
async fn chat_rooms_follow_voice_and_admin_tools_work() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let api = setup(roles).await;
    let admin = discord_login(&api, &SigningKey::from_bytes(&[9u8; 32]))
        .await
        .access_token;
    let admin = admin.as_str();
    let fc = invited(&api, admin, "fleet_command", "Fay", 21).await;
    let ann = invited(&api, admin, "member", "Ann", 22).await;
    let ben = invited(&api, admin, "member", "Ben", 23).await;
    let cara = invited(&api, admin, "member", "Cara", 24).await;
    let guest = invited(&api, admin, "guest", "Gil", 25).await;
    let (fc_t, ann_t, ben_t, cara_t, guest_t) = (
        fc.access_token.as_str(),
        ann.access_token.as_str(),
        ben.access_token.as_str(),
        cara.access_token.as_str(),
        guest.access_token.as_str(),
    );

    let ch: Channel = api
        .json(
            "POST",
            "/channels",
            Some(admin),
            Some(json!({"name": "Op"})),
        )
        .await;
    let mut groups = Vec::new();
    for (name, kind) in [
        ("Command net", "command"),
        ("Escort", "squad"),
        ("Mining", "squad"),
    ] {
        let g: Group = api
            .json(
                "POST",
                &format!("/channels/{}/groups", ch.id),
                Some(admin),
                Some(json!({"name": name, "kind": kind})),
            )
            .await;
        groups.push(g);
    }
    let (escort, mining) = (&groups[1], &groups[2]);
    for (user, group) in [(&ann, escort), (&cara, escort), (&ben, mining)] {
        let (status, _, _) = api
            .call(
                "POST",
                &format!("/channels/{}/assign", ch.id),
                Some(admin),
                Some(json!({"user_id": user.user.id, "group_id": group.id})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/channels/{}/leads", ch.id),
            Some(admin),
            Some(json!({"user_id": ann.user.id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let _: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(guest_t),
            Some(json!({"channel_id": ch.id, "join_group": escort.id})),
        )
        .await;

    // Who sees which rooms.
    let ann_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(ann_t), None).await;
    assert_eq!(
        names(&ann_rooms),
        vec![
            "Announcements",
            "Org chat",
            "Op",
            "Op command",
            "Op / Escort"
        ]
    );
    assert!(
        room(&ann_rooms, "Op / Escort").access.admin,
        "the lead runs the group chat"
    );
    assert!(!room(&ann_rooms, "Announcements").access.post);
    let guest_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(guest_t), None).await;
    assert_eq!(names(&guest_rooms), vec!["Op"]);
    let admin_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(admin), None).await;
    assert!(names(&admin_rooms).contains(&"Op / Mining"));

    // Posting, and reading only what you may.
    let ben_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(ben_t), None).await;
    let mining_chat = room(&ben_rooms, "Op / Mining").id.clone();
    let m: ChatMessage = api
        .json(
            "POST",
            &format!("/chat/rooms/{mining_chat}/messages"),
            Some(ben_t),
            Some(json!({"body": "  rocks found  "})),
        )
        .await;
    assert_eq!(
        (m.body.as_str(), m.author_name.as_str()),
        ("rocks found", "Ben")
    );
    let (status, _, _) = api
        .call(
            "GET",
            &format!("/chat/rooms/{mining_chat}/messages"),
            Some(ann_t),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = api
        .call(
            "POST",
            "/chat/rooms/announcements/messages",
            Some(ann_t),
            Some(json!({"body": "hi all"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let _: ChatMessage = api
        .json(
            "POST",
            "/chat/rooms/announcements/messages",
            Some(fc_t),
            Some(json!({"body": "Op at 20:00"})),
        )
        .await;
    let (status, _, _) = api
        .call(
            "POST",
            "/chat/rooms/org/messages",
            Some(guest_t),
            Some(json!({"body": "x"})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The lead sets slow mode and mutes; pins a message.
    let escort_chat = room(&ann_rooms, "Op / Escort").id.clone();
    let _: ChatRoom = api
        .json(
            "PATCH",
            &format!("/chat/rooms/{escort_chat}"),
            Some(ann_t),
            Some(json!({"slow_mode_secs": 60})),
        )
        .await;
    let first: ChatMessage = api
        .json(
            "POST",
            &format!("/chat/rooms/{escort_chat}/messages"),
            Some(cara_t),
            Some(json!({"body": "one"})),
        )
        .await;
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/chat/rooms/{escort_chat}/messages"),
            Some(cara_t),
            Some(json!({"body": "two"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "slow mode");
    let (status, _, _) = api
        .call(
            "PATCH",
            &format!("/chat/rooms/{escort_chat}"),
            Some(cara_t),
            Some(json!({"slow_mode_secs": 0})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/chat/rooms/{escort_chat}/mute"),
            Some(ann_t),
            Some(json!({"user_id": cara.user.id, "minutes": 10})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let _: ChatRoom = api
        .json(
            "PATCH",
            &format!("/chat/rooms/{escort_chat}"),
            Some(ann_t),
            Some(json!({"slow_mode_secs": 0})),
        )
        .await;
    let (status, body, _) = api
        .call(
            "POST",
            &format!("/chat/rooms/{escort_chat}/messages"),
            Some(cara_t),
            Some(json!({"body": "three"})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/chat/messages/{}/pin", first.id),
            Some(ann_t),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let pinned: Vec<ChatMessage> = api
        .json(
            "GET",
            &format!("/chat/rooms/{escort_chat}/messages?pinned=true"),
            Some(cara_t),
            None,
        )
        .await;
    assert_eq!(pinned.len(), 1);
    assert!(pinned[0].pinned);

    // Ad-hoc groups and direct chats.
    let wing: String = api
        .json(
            "POST",
            "/chat/adhoc",
            Some(ben_t),
            Some(json!({"name": "Wingmen", "members": [cara.user.id]})),
        )
        .await;
    let cara_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(cara_t), None).await;
    assert!(names(&cara_rooms).contains(&"Wingmen"));
    let ann_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(ann_t), None).await;
    assert!(!names(&ann_rooms).contains(&"Wingmen"));
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/chat/rooms/{wing}/members"),
            Some(cara_t),
            Some(json!({"user_id": guest.user.id})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "guests cannot join ad-hoc groups"
    );
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/chat/rooms/{wing}/members"),
            Some(cara_t),
            Some(json!({"user_id": ben.user.id, "on": false})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "only the creator removes others"
    );
    let dm: String = api
        .json(
            "POST",
            "/chat/direct",
            Some(ann_t),
            Some(json!({"user_id": ben.user.id})),
        )
        .await;
    let again: String = api
        .json(
            "POST",
            "/chat/direct",
            Some(ben_t),
            Some(json!({"user_id": ann.user.id})),
        )
        .await;
    assert_eq!(dm, again, "one direct chat per pair");
    let ben_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(ben_t), None).await;
    assert_eq!(room(&ben_rooms, "Ann").kind, ChatKind::Direct);
    let (status, _, _) = api
        .call(
            "GET",
            &format!("/chat/rooms/{dm}/messages"),
            Some(admin),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "direct chats are private");

    // A dissolved group takes its chat with it.
    let (status, _, _) = api
        .call(
            "DELETE",
            &format!("/groups/{}", mining.id),
            Some(admin),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let admin_rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(admin), None).await;
    assert!(!names(&admin_rooms).contains(&"Op / Mining"));
}

/// A tiny PNG-looking payload of `len` bytes (the server only sniffs the header).
fn png(len: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.resize(len.max(8), 7);
    v
}

#[tokio::test]
async fn chat_pictures_and_member_rules() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let api = setup(roles).await;
    let admin = discord_login(&api, &SigningKey::from_bytes(&[9u8; 32]))
        .await
        .access_token;
    let admin = admin.as_str();
    let ann = invited(&api, admin, "member", "Ann", 31).await;
    let ann_t = ann.access_token.as_str();

    let rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(ann_t), None).await;
    let org = room(&rooms, "Org chat");
    assert!(
        org.access.post && !org.access.pictures,
        "members: text only"
    );
    assert!(org.members_may_post && !org.members_may_post_pictures);
    assert_eq!(org.max_picture_kb, DEFAULT_PICTURE_KB);

    // Admins post pictures; the type comes from the bytes.
    let (status, body, _) = api
        .raw(
            "POST",
            "/chat/rooms/org/pictures?caption=Route",
            admin,
            png(3000),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let pic: ChatMessage = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        pic.picture,
        Some(ChatPicture {
            mime: "image/png".into(),
            bytes: 3000
        })
    );
    assert_eq!(pic.body, "Route");
    let (status, _, _) = api
        .raw(
            "POST",
            "/chat/rooms/org/pictures",
            admin,
            b"<svg onload=x>".to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no SVG or unknown types");
    let (status, _, _) = api
        .raw("POST", "/chat/rooms/org/pictures", ann_t, png(100))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "members need permission");

    // Everyone who reads the chat gets the picture, with its own type.
    let (status, bytes, ct) = api
        .raw("GET", &format!("/chat/pictures/{}", pic.id), ann_t, vec![])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, png(3000));
    assert_eq!(ct.as_deref(), Some("image/png"));
    let history: Vec<ChatMessage> = api
        .json("GET", "/chat/rooms/org/messages", Some(ann_t), None)
        .await;
    assert_eq!(history[0].picture.as_ref().unwrap().bytes, 3000);

    // Pictures for members, at most 2 KB.
    let _: ChatRoom = api
        .json(
            "PATCH",
            "/chat/rooms/org",
            Some(admin),
            Some(json!({"members_may_post_pictures": true, "max_picture_kb": 2})),
        )
        .await;
    let (status, _, _) = api
        .raw("POST", "/chat/rooms/org/pictures", ann_t, png(2048))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _) = api
        .raw("POST", "/chat/rooms/org/pictures", ann_t, png(2049))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("up to 2 KB"));
    let (status, _, _) = api
        .call(
            "PATCH",
            "/chat/rooms/org",
            Some(admin),
            Some(json!({"max_picture_kb": MAX_PICTURE_KB + 1})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = api
        .call(
            "PATCH",
            "/chat/rooms/org",
            Some(ann_t),
            Some(json!({"members_may_post_pictures": false})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "members do not set the rules"
    );

    // Only admins write.
    let _: ChatRoom = api
        .json(
            "PATCH",
            "/chat/rooms/org",
            Some(admin),
            Some(json!({"members_may_post": false})),
        )
        .await;
    let rooms: Vec<ChatRoom> = api.json("GET", "/chat/rooms", Some(ann_t), None).await;
    let org = room(&rooms, "Org chat");
    assert!(org.access.read && !org.access.post && !org.access.pictures);
    let (status, body, _) = api
        .call(
            "POST",
            "/chat/rooms/org/messages",
            Some(ann_t),
            Some(json!({"body": "hello?"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("only the chat's admins write"));
    let _: ChatMessage = api
        .json(
            "POST",
            "/chat/rooms/org/messages",
            Some(admin),
            Some(json!({"body": "Briefing at 20:00"})),
        )
        .await;

    // Clearing the pictures keeps the text; clearing all empties the chat.
    let (status, _, _) = api
        .call(
            "POST",
            "/chat/rooms/org/clear",
            Some(ann_t),
            Some(json!({"pictures_only": true})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let n: u64 = api
        .json(
            "POST",
            "/chat/rooms/org/clear",
            Some(admin),
            Some(json!({"pictures_only": true})),
        )
        .await;
    assert_eq!(n, 2);
    let history: Vec<ChatMessage> = api
        .json("GET", "/chat/rooms/org/messages", Some(admin), None)
        .await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].body, "Briefing at 20:00");
    let (status, _, _) = api
        .raw("GET", &format!("/chat/pictures/{}", pic.id), admin, vec![])
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the picture went with it");
    let n: u64 = api
        .json(
            "POST",
            "/chat/rooms/org/clear",
            Some(admin),
            Some(json!({})),
        )
        .await;
    assert_eq!(n, 1);
}

#[tokio::test]
async fn voice_activation_rule_and_away_status() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let api = setup(roles).await;
    let admin = discord_login(&api, &SigningKey::from_bytes(&[9u8; 32]))
        .await
        .access_token;
    let admin = admin.as_str();
    let ann = invited(&api, admin, "member", "Ann", 41).await;
    let ann_t = ann.access_token.as_str();
    let ch: Channel = api
        .json(
            "POST",
            "/channels",
            Some(admin),
            Some(json!({"name": "Op"})),
        )
        .await;
    assert!(!ch.voice_activation, "push-to-talk only by default");
    let g: Group = api
        .json(
            "POST",
            &format!("/channels/{}/groups", ch.id),
            Some(admin),
            Some(json!({"name": "Escort", "kind": "squad"})),
        )
        .await;
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(ann_t),
            Some(json!({"channel_id": ch.id, "join_group": g.id})),
        )
        .await;
    assert!(!plan.voice_activation);

    let (status, _, _) = api
        .call(
            "PATCH",
            &format!("/channels/{}", ch.id),
            Some(ann_t),
            Some(json!({"voice_activation": true})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "members do not set it");
    let ch: Channel = api
        .json(
            "PATCH",
            &format!("/channels/{}", ch.id),
            Some(admin),
            Some(json!({"voice_activation": true})),
        )
        .await;
    assert!(ch.voice_activation);
    let plan: VoicePlan = api
        .json(
            "POST",
            "/voice/plan",
            Some(ann_t),
            Some(json!({"channel_id": ch.id})),
        )
        .await;
    assert!(plan.voice_activation);

    let (status, _, _) = api
        .call(
            "PUT",
            "/me/status",
            Some(ann_t),
            Some(json!({"away": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let roster: Roster = api
        .json(
            "GET",
            &format!("/channels/{}/roster", ch.id),
            Some(admin),
            None,
        )
        .await;
    assert!(
        roster
            .members
            .iter()
            .any(|m| m.display_name == "Ann" && m.away)
    );
    let users: Vec<UserSummary> = api.json("GET", "/users", Some(admin), None).await;
    assert!(users.iter().any(|u| u.display_name == "Ann" && u.away));
    let (status, _, _) = api
        .call(
            "PUT",
            "/me/status",
            Some(ann_t),
            Some(json!({"away": false})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let users: Vec<UserSummary> = api.json("GET", "/users", Some(admin), None).await;
    assert!(users.iter().all(|u| !u.away));
}

/// One test device: its MLS state and session.
struct Dev {
    mls: fleetcomms_mls::Device,
    token: String,
}

impl Dev {
    fn new(session: &SessionResponse, seed: u8) -> Self {
        let identity = mls::device_identity(
            &session.user.id,
            session.user.key_fingerprint.as_deref().unwrap(),
        );
        Dev {
            mls: fleetcomms_mls::Device::open(&identity, &[seed; 32], None).unwrap(),
            token: session.access_token.clone(),
        }
    }

    async fn upload(&self, api: &Api, n: usize) -> mls::KeyPackageCount {
        let kps: Vec<String> = (0..n)
            .map(|_| b64(&self.mls.key_package().unwrap()))
            .collect();
        api.json(
            "POST",
            "/mls/key-packages",
            Some(&self.token),
            Some(json!({ "key_packages": kps })),
        )
        .await
    }

    async fn status(&self, api: &Api, room: &str) -> Option<mls::MlsRoomState> {
        let mut out: Vec<mls::MlsRoomState> = api
            .json(
                "POST",
                "/mls/status",
                Some(&self.token),
                Some(json!({ "rooms": [room] })),
            )
            .await;
        out.pop()
    }

    /// Commit what the server says is pending; returns the new state.
    async fn commit_pending(&mut self, api: &Api, room: &str) -> Option<mls::MlsRoomState> {
        let p: mls::MlsPending = api
            .json(
                "GET",
                &format!("/mls/rooms/{room}/pending"),
                Some(&self.token),
                None,
            )
            .await;
        if p.is_empty() {
            return None;
        }
        let kps: Vec<Vec<u8>> = p.adds.iter().map(|a| unb64(&a.key_package)).collect();
        let c = self.mls.commit(&p.group, &kps, &p.removes).unwrap();
        let st: mls::MlsRoomState = api
            .json(
                "POST",
                &format!("/mls/rooms/{room}/commit"),
                Some(&self.token),
                Some(json!({
                    "group": p.group,
                    "epoch": c.epoch,
                    "commit": b64(&c.commit),
                    "welcome": c.welcome.as_deref().map(b64),
                    "adds": p.adds.iter().map(|a| a.key_package_id).collect::<Vec<_>>(),
                    "removes": p.removes,
                })),
            )
            .await;
        self.mls.confirm(&p.group).unwrap();
        Some(st)
    }

    async fn catch_up(&mut self, api: &Api, room: &str, group: &str) {
        let since = self.mls.epoch(group).unwrap();
        let commits: Vec<mls::MlsCommitEntry> = api
            .json(
                "GET",
                &format!(
                    "/mls/rooms/{room}/commits?group={}&since={since}",
                    enc(group)
                ),
                Some(&self.token),
                None,
            )
            .await;
        for c in commits {
            self.mls.process(group, &unb64(&c.commit)).unwrap();
        }
    }

    async fn take_welcomes(&mut self, api: &Api) -> Vec<String> {
        let ws: Vec<mls::MlsWelcome> = api
            .json("GET", "/mls/welcomes", Some(&self.token), None)
            .await;
        let mut joined = Vec::new();
        for w in ws {
            let (group, epoch) = self.mls.join(&unb64(&w.welcome)).unwrap();
            assert_eq!((group.as_str(), epoch), (w.group.as_str(), w.epoch));
            api.call(
                "DELETE",
                &format!("/mls/welcomes/{}", w.id),
                Some(&self.token),
                None,
            )
            .await;
            joined.push(group);
        }
        joined
    }
}

fn unb64(s: &str) -> Vec<u8> {
    fleetcomms_proto::unb64(s).unwrap()
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[tokio::test]
async fn encryption_groups_follow_who_may_read() {
    use fleetcomms_mls::Purpose;
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let api = setup(roles).await;
    let admin = discord_login(&api, &SigningKey::from_bytes(&[9u8; 32]))
        .await
        .access_token;
    let ann = invited(&api, &admin, "member", "Ann", 41).await;
    let ben = invited(&api, &admin, "member", "Ben", 42).await;
    let mut a = Dev::new(&ann, 41);
    let mut b = Dev::new(&ben, 42);

    // Key packages must be this device's.
    let (status, _, _) = api
        .call(
            "POST",
            "/mls/key-packages",
            Some(&a.token),
            Some(json!({ "key_packages": [b64(&b.mls.key_package().unwrap())] })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(a.upload(&api, 3).await.available, 3);
    assert_eq!(b.upload(&api, 3).await.available, 3);

    // Ann starts the org room's group.
    let st = a.status(&api, "org").await.unwrap();
    assert_eq!(
        (st.group.as_deref(), st.next_group.as_str()),
        (None, "org#0")
    );
    a.mls.create("org#0").unwrap();
    let a_info = b64(&a.mls.group_info("org#0").unwrap());
    // The group info must be this device's: Ben cannot start it with Ann's.
    let (status, _, _) = api
        .call(
            "POST",
            "/mls/rooms/org/create",
            Some(&b.token),
            Some(json!({"group": "org#0", "group_info": a_info})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let st: mls::MlsRoomState = api
        .json(
            "POST",
            "/mls/rooms/org/create",
            Some(&a.token),
            Some(json!({"group": "org#0", "group_info": a_info})),
        )
        .await;
    assert!(st.member && st.epoch == 0);
    // A second creation of the same generation fails.
    let (status, _, _) = api
        .call(
            "POST",
            "/mls/rooms/org/create",
            Some(&b.token),
            Some(json!({"group": "org#0", "group_info": a_info})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Plain text is refused once the room is encrypted.
    let (status, _, _) = api
        .call(
            "POST",
            "/chat/rooms/org/messages",
            Some(&a.token),
            Some(json!({"body": "hi"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Ben asks; Ann adds him; he joins from the welcome.
    let _: mls::MlsRoomState = api
        .json("POST", "/mls/rooms/org/request", Some(&b.token), None)
        .await;
    let (status, _, _) = api
        .call("GET", "/mls/rooms/org/pending", Some(&b.token), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only members commit");
    let st = a.commit_pending(&api, "org").await.unwrap();
    assert_eq!(st.epoch, 1);
    assert_eq!(b.take_welcomes(&api).await, ["org#0"]);
    assert!(b.status(&api, "org").await.unwrap().member);
    assert!(
        a.commit_pending(&api, "org").await.is_none(),
        "nothing left"
    );
    let (epoch, key) = a.mls.key("org#0", Purpose::Chat).unwrap();
    assert_eq!(b.mls.key("org#0", Purpose::Chat).unwrap(), (epoch, key));
    assert_eq!(b.upload(&api, 0).await.available, 2, "one key package used");

    // A sealed message goes through and comes back as sealed.
    let sealed = mls::Sealed {
        group: "org#0".into(),
        epoch,
    };
    let body = b64(&fleetcomms_mls::seal::seal(
        &key,
        b"o7",
        &mls::sealed_aad("org", &sealed, "message"),
    ));
    let m: ChatMessage = api
        .json(
            "POST",
            "/chat/rooms/org/messages",
            Some(&b.token),
            Some(json!({"body": body, "sealed": sealed})),
        )
        .await;
    let hist: Vec<ChatMessage> = api
        .json("GET", "/chat/rooms/org/messages", Some(&a.token), None)
        .await;
    let got = hist.iter().find(|x| x.id == m.id).unwrap();
    assert_eq!(got.sealed.as_ref(), Some(&sealed));
    let plain = fleetcomms_mls::seal::open(
        &key,
        &unb64(&got.body),
        &mls::sealed_aad("org", &sealed, "message"),
    )
    .unwrap();
    assert_eq!(plain, b"o7");
    // A key from a future epoch is refused.
    let (status, _, _) = api
        .call(
            "POST",
            "/chat/rooms/org/messages",
            Some(&b.token),
            Some(json!({"body": body, "sealed": {"group": "org#0", "epoch": 9}})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // A stale commit is refused.
    let c = b.mls.commit("org#0", &[], &[]).unwrap();
    let (status, _, _) = api
        .call(
            "POST",
            "/mls/rooms/org/commit",
            Some(&b.token),
            Some(json!({"group": "org#0", "epoch": 0, "commit": b64(&c.commit)})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    b.mls.discard("org#0").unwrap();

    // The server reads what a commit really does: a request whose lists
    // differ from the commit is refused, and so is someone else's commit.
    let post_commit = |token: String, body: serde_json::Value| {
        let api = &api;
        async move {
            api.call("POST", "/mls/rooms/org/commit", Some(&token), Some(body))
                .await
                .0
        }
    };
    let b_identity = b.mls.identity().to_string();
    let update = a.mls.commit("org#0", &[], &[]).unwrap();
    let says_removal = json!({"group": "org#0", "epoch": 1, "commit": b64(&update.commit),
        "removes": [b_identity]});
    assert_eq!(
        post_commit(a.token.clone(), says_removal).await,
        StatusCode::BAD_REQUEST,
        "a removal the commit does not make"
    );
    a.mls.discard("org#0").unwrap();
    let removal = a
        .mls
        .commit("org#0", &[], std::slice::from_ref(&b_identity))
        .unwrap();
    let hides_removal = json!({"group": "org#0", "epoch": 1, "commit": b64(&removal.commit)});
    assert_eq!(
        post_commit(a.token.clone(), hides_removal).await,
        StatusCode::BAD_REQUEST,
        "a removal the request leaves out"
    );
    assert_eq!(
        post_commit(
            b.token.clone(),
            json!({"group": "org#0", "epoch": 1, "commit": b64(&removal.commit),
                "removes": [b_identity]})
        )
        .await,
        StatusCode::BAD_REQUEST,
        "Ann's commit sent by Ben"
    );
    a.mls.discard("org#0").unwrap();
    let stranger = fleetcomms_mls::Device::open("x/1", &[77u8; 32], None).unwrap();
    let sneaky = a
        .mls
        .commit("org#0", &[stranger.key_package().unwrap()], &[])
        .unwrap();
    assert_eq!(
        post_commit(
            a.token.clone(),
            json!({"group": "org#0", "epoch": 1, "commit": b64(&sneaky.commit)})
        )
        .await,
        StatusCode::BAD_REQUEST,
        "an add the request leaves out"
    );
    a.mls.discard("org#0").unwrap();
    // A commit whose signature was altered is refused. The message ends with
    // the signature (64 bytes), confirmation tag and membership tag (32
    // bytes each), each after a one-byte length.
    let update = a.mls.commit("org#0", &[], &[]).unwrap();
    let mut forged = update.commit.clone();
    let n = forged.len();
    forged[n - 66 - 10] ^= 1;
    assert_eq!(
        post_commit(
            a.token.clone(),
            json!({"group": "org#0", "epoch": 1, "commit": b64(&forged)})
        )
        .await,
        StatusCode::BAD_REQUEST,
        "an altered signature"
    );
    a.mls.discard("org#0").unwrap();
    // A commit Ann really signed, but made from another state of the group
    // (same name and epoch, different tree): the signature covers the group
    // context, so it does not verify against the real group.
    let mut fork = fleetcomms_mls::Device::open(a.mls.identity(), &[41u8; 32], None).unwrap();
    fork.create("org#0").unwrap();
    fork.commit("org#0", &[], &[]).unwrap();
    fork.confirm("org#0").unwrap();
    let forked = fork.commit("org#0", &[], &[]).unwrap();
    assert_eq!(
        post_commit(
            a.token.clone(),
            json!({"group": "org#0", "epoch": 1, "commit": b64(&forked.commit)})
        )
        .await,
        StatusCode::BAD_REQUEST,
        "a commit from a forked group state"
    );
    let st = a.status(&api, "org").await.unwrap();
    assert_eq!((st.epoch, st.member), (1, true), "nothing changed");

    // Once the key changes, the old one seals no new messages.
    let update = a.mls.commit("org#0", &[], &[]).unwrap();
    assert!(
        post_commit(
            a.token.clone(),
            json!({"group": "org#0", "epoch": 1, "commit": b64(&update.commit)})
        )
        .await
        .is_success()
    );
    a.mls.confirm("org#0").unwrap();
    let (status, _, _) = api
        .call(
            "POST",
            "/chat/rooms/org/messages",
            Some(&b.token),
            Some(json!({"body": body, "sealed": sealed})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a message sealed with an old key"
    );
    b.catch_up(&api, "org", "org#0").await;
    let (epoch2, key2) = b.mls.key("org#0", Purpose::Chat).unwrap();
    assert_eq!(epoch2, 2);
    let sealed2 = mls::Sealed {
        group: "org#0".into(),
        epoch: 2,
    };
    let body2 = b64(&fleetcomms_mls::seal::seal(
        &key2,
        b"o7",
        &mls::sealed_aad("org", &sealed2, "message"),
    ));
    let _: ChatMessage = api
        .json(
            "POST",
            "/chat/rooms/org/messages",
            Some(&b.token),
            Some(json!({"body": body2, "sealed": sealed2})),
        )
        .await;

    // An ad-hoc chat: Ben leaves it, and the next commit takes his device out.
    let wing: String = api
        .json(
            "POST",
            "/chat/adhoc",
            Some(&a.token),
            Some(json!({"name": "Wing", "members": [ben.user.id]})),
        )
        .await;
    let group = mls::group_name(&wing, 0);
    a.mls.create(&group).unwrap();
    let _: mls::MlsRoomState = api
        .json(
            "POST",
            &format!("/mls/rooms/{wing}/create"),
            Some(&a.token),
            Some(json!({"group": group, "group_info": b64(&a.mls.group_info(&group).unwrap())})),
        )
        .await;
    let _: mls::MlsRoomState = api
        .json(
            "POST",
            &format!("/mls/rooms/{wing}/request"),
            Some(&b.token),
            None,
        )
        .await;
    a.commit_pending(&api, &wing).await.unwrap();
    assert_eq!(b.take_welcomes(&api).await, std::slice::from_ref(&group));
    let (status, _, _) = api
        .call(
            "POST",
            &format!("/chat/rooms/{wing}/members"),
            Some(&a.token),
            Some(json!({"user_id": ben.user.id, "on": false})),
        )
        .await;
    assert!(status.is_success());
    assert!(
        b.status(&api, &wing).await.is_none(),
        "not his room any more"
    );
    let p: mls::MlsPending = api
        .json(
            "GET",
            &format!("/mls/rooms/{wing}/pending"),
            Some(&a.token),
            None,
        )
        .await;
    let b_identity = b.mls.identity().to_string();
    assert_eq!(p.removes, [b_identity]);
    a.commit_pending(&api, &wing).await.unwrap();
    let (status, _, _) = api
        .call(
            "GET",
            &format!("/mls/rooms/{wing}/commits?group={}&since=1", enc(&group)),
            Some(&b.token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Ben loses his org state; with nobody else connected he starts a new
    // generation, and Ann then has to ask to be added to it.
    b.catch_up(&api, "org", "org#0").await;
    b.mls.forget("org#0").unwrap();
    let st = b.status(&api, "org").await.unwrap();
    assert!(st.member && st.may_reset, "nobody is connected in a test");
    assert_eq!(st.next_group, "org#1");
    b.mls.create("org#1").unwrap();
    let _: mls::MlsRoomState = api
        .json(
            "POST",
            "/mls/rooms/org/create",
            Some(&b.token),
            Some(json!({"group": "org#1", "group_info": b64(&b.mls.group_info("org#1").unwrap())})),
        )
        .await;
    let st = a.status(&api, "org").await.unwrap();
    assert_eq!((st.group.as_deref(), st.member), (Some("org#1"), false));
    // Ann is not in the new group: she cannot post under its key.
    let (status, _, _) = api
        .call(
            "POST",
            "/chat/rooms/org/messages",
            Some(&a.token),
            Some(json!({"body": body, "sealed": {"group": "org#1", "epoch": 0}})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Old sealed messages keep their group name, so Ann can still open them.
    let hist: Vec<ChatMessage> = api
        .json("GET", "/chat/rooms/org/messages", Some(&a.token), None)
        .await;
    assert!(hist.iter().any(|x| x.sealed.as_ref() == Some(&sealed)));
}

/// A server without a bot token, and its database.
async fn setup_without_bot(roles: Roles) -> (Api, fleetcomms_server::db::Db) {
    let base = fake_discord(roles).await;
    let mut cfg = config();
    cfg.discord.bot_token = String::new();
    let mut state = AppState::new(cfg).await.unwrap();
    state.discord =
        Discord::new(state.cfg.discord.clone(), state.cfg.redirect_uri()).with_api_base(base);
    let db = state.db.clone();
    (
        Api {
            app: routes::router(state),
        },
        db,
    )
}

/// Pretend the roles were last confirmed this many minutes ago.
async fn roles_checked_ago(db: &fleetcomms_server::db::Db, minutes: i64) {
    sqlx::query("UPDATE users SET role_checked_at = ? WHERE id = 'discord:42'")
        .bind(fleetcomms_server::db::stamp() - minutes * 60 * 1000)
        .execute(db)
        .await
        .unwrap();
}

async fn refresh(api: &Api, token: &str) -> (StatusCode, Option<SessionResponse>) {
    let (status, body, _) = api
        .call(
            "POST",
            "/auth/refresh",
            None,
            Some(json!({"refresh_token": token})),
        )
        .await;
    (status, serde_json::from_slice(&body).ok())
}

#[tokio::test]
async fn without_a_bot_roles_are_rechecked_with_the_sign_in_token() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let (api, db) = setup_without_bot(roles.clone()).await;
    let s = discord_login(&api, &SigningKey::from_bytes(&[5u8; 32])).await;
    assert_eq!(s.user.role, AppRole::OrgAdmin);

    // Within 15 minutes nothing is asked: a demotion waits.
    *roles.lock().unwrap() = Some(vec!["2"]);
    let (status, s2) = refresh(&api, &s.refresh_token).await;
    assert_eq!(status, StatusCode::OK);
    let s2 = s2.unwrap();
    assert_eq!(s2.user.role, AppRole::OrgAdmin);
    // After 15 minutes the stored token asks Discord again.
    roles_checked_ago(&db, 16).await;
    let (_, s3) = refresh(&api, &s2.refresh_token).await;
    let s3 = s3.unwrap();
    assert_eq!(s3.user.role, AppRole::Member);

    // Discord down: the last roles hold for a day...
    *roles.lock().unwrap() = Some(vec!["down"]);
    roles_checked_ago(&db, 60).await;
    let (status, s4) = refresh(&api, &s3.refresh_token).await;
    assert_eq!(status, StatusCode::OK);
    // ...and not longer.
    roles_checked_ago(&db, 25 * 60).await;
    let (status, _) = refresh(&api, &s4.unwrap().refresh_token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Signing in again works; leaving the Discord server ends access.
    *roles.lock().unwrap() = Some(vec!["2"]);
    let s5 = discord_login(&api, &SigningKey::from_bytes(&[5u8; 32])).await;
    *roles.lock().unwrap() = None;
    roles_checked_ago(&db, 16).await;
    let (status, _) = refresh(&api, &s5.refresh_token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn chat_posts_are_rate_limited() {
    let roles: Roles = Arc::new(Mutex::new(Some(vec!["1"])));
    let api = setup(roles).await;
    let admin = discord_login(&api, &SigningKey::from_bytes(&[9u8; 32]))
        .await
        .access_token;
    let mut limited = 0;
    for i in 0..25 {
        let (status, _, _) = api
            .call(
                "POST",
                "/chat/rooms/announcements/messages",
                Some(&admin),
                Some(json!({"body": format!("m{i}")})),
            )
            .await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            limited += 1;
        }
    }
    assert!(
        limited >= 4,
        "the burst is 20 messages; {limited} were refused"
    );
}
