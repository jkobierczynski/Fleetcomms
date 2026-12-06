//! Ordering of membership observations: an older Discord check must never
//! undo a newer removal, re-enable, or role change.

use fleetcomms_proto::AppRole;
use fleetcomms_server::db;

async fn temp_db() -> (db::Db, tempfile_path::Guard) {
    let guard = tempfile_path::Guard::new();
    let pool = db::connect(&format!("sqlite://{}", guard.path))
        .await
        .unwrap();
    (pool, guard)
}

mod tempfile_path {
    pub struct Guard {
        pub path: String,
    }
    impl Guard {
        pub fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!(
                    "fc-order-{}.db",
                    fleetcomms_server::db::random_secret()
                ))
                .to_string_lossy()
                .into_owned();
            Guard { path }
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.path));
            }
        }
    }
}

#[test]
fn stamps_never_tie() {
    let mut last = db::stamp();
    for _ in 0..10_000 {
        let next = db::stamp();
        assert!(next > last);
        last = next;
    }
}

#[tokio::test]
async fn older_check_cannot_undo_newer_removal_or_reenable() {
    let (pool, _g) = temp_db().await;

    let t1 = db::stamp();
    let user = db::upsert_discord_user(&pool, "7", "Pilot", AppRole::Member, t1)
        .await
        .unwrap()
        .expect("first login");

    // A login check starts, then the member is removed before it finishes.
    let slow_check = db::stamp();
    db::disable_user(&pool, &user.id).await.unwrap();
    assert!(
        db::upsert_discord_user(&pool, "7", "Pilot", AppRole::Member, slow_check)
            .await
            .unwrap()
            .is_none(),
        "a check that began before the removal is stale"
    );

    // The member rejoins and a fresh check re-enables the account ...
    let fresh = db::stamp();
    let back = db::upsert_discord_user(&pool, "7", "Pilot", AppRole::GroupLead, fresh)
        .await
        .unwrap()
        .expect("fresh check re-enables");
    assert!(!back.disabled);
    assert_eq!(back.role, AppRole::GroupLead);

    // ... and the stale check finishing afterwards is still refused, rather than
    // slipping through because the account is enabled again.
    assert!(
        db::upsert_discord_user(&pool, "7", "Pilot", AppRole::OrgAdmin, slow_check)
            .await
            .unwrap()
            .is_none()
    );

    // An older role observation never overwrites a newer one.
    let older = db::stamp();
    let newer = db::stamp();
    db::upsert_discord_user(&pool, "7", "Pilot", AppRole::Member, newer)
        .await
        .unwrap()
        .unwrap();
    let after = db::upsert_discord_user(&pool, "7", "Pilot", AppRole::OrgAdmin, older)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.role, AppRole::Member);
}

#[tokio::test]
async fn newer_login_updates_role() {
    let (pool, _g) = temp_db().await;
    db::upsert_discord_user(&pool, "8", "P", AppRole::Guest, db::stamp())
        .await
        .unwrap()
        .unwrap();
    let u = db::upsert_discord_user(&pool, "8", "P", AppRole::OrgAdmin, db::stamp())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(u.role, AppRole::OrgAdmin);
}
