//! Real PostgreSQL integration tests. Run explicitly against a dedicated test DB:
//! TEST_DATABASE_URL=postgresql://... cargo test --test database -- --ignored --nocapture
//! Every test owns a newly generated schema; no public/existing schema is modified.
use anyhow::{Context, Result};
use bot_telegram_rust::db::{Db, NewAccount};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    db: Db,
    admin: PgPool,
    schema: String,
}
impl Fixture {
    async fn new(legacy: bool) -> Result<Self> {
        let url = std::env::var("TEST_DATABASE_URL")
            .context("Set TEST_DATABASE_URL to a disposable PostgreSQL database before running ignored integration tests")?;
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let schema = format!(
            "bot_test_{}_{}_{}",
            std::process::id(),
            suffix,
            NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed)
        );
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .after_connect(move |conn, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query(&format!("SET search_path TO {search_path}"))
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query("SET statement_timeout = '15s'")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        let db = Db { pool };
        if legacy {
            sqlx::raw_sql(include_str!("legacy_schema.sql"))
                .execute(&db.pool)
                .await?;
        }
        db.migrate().await?;
        Ok(Self { db, admin, schema })
    }
    async fn finish(self) -> Result<()> {
        self.db.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(&self.admin)
            .await?;
        self.admin.close().await;
        Ok(())
    }
}

fn imported(email: &str, token: &str) -> NewAccount {
    NewAccount {
        email: email.into(),
        refresh_token: token.into(),
        client_id: "client-a".into(),
        tenant_id: "consumers".into(),
        raw_input: format!("{email}|fixture-password|{token}|client-a"),
    }
}

// Assertions use form semantics instead of translated copy or attribute order.
fn input_value(html: &str, wanted_name: &str) -> Option<String> {
    let inputs = regex::Regex::new(r"(?is)<input\b[^>]*>").unwrap();
    let attributes =
        regex::Regex::new(r#"(?is)\b(name|value)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#)
            .unwrap();
    for input in inputs.find_iter(html) {
        let mut name = None;
        let mut value = String::new();
        for attribute in attributes.captures_iter(input.as_str()) {
            let text = attribute
                .get(2)
                .or_else(|| attribute.get(3))
                .or_else(|| attribute.get(4))
                .unwrap()
                .as_str();
            if attribute[1].eq_ignore_ascii_case("name") {
                name = Some(text);
            } else {
                value = text.to_owned();
            }
        }
        if name == Some(wanted_name) {
            return Some(value);
        }
    }
    None
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; creates and removes an isolated schema"]
async fn migration_preserves_legacy_ids_duplicates_and_settings() -> Result<()> {
    let f = Fixture::new(true).await?;
    f.db.migrate().await?; // Safe to restart/re-run.
    assert_eq!(f.db.count_accounts(1200).await?, 2);
    for (id, token) in [(4001, "old-token-a"), (4002, "old-token-b")] {
        let a =
            f.db.account(1200, id)
                .await?
                .context("legacy account retained")?;
        assert_eq!(a.refresh_token, token);
        assert!(a.note.is_empty() && a.raw_input.is_empty());
    }
    assert_eq!(
        f.db.setting("MAX_MAIL_WORKERS").await?.as_deref(),
        Some("7")
    );
    assert!(!f.db.allowed(1200, "readmail").await?);
    let bots = f.db.active_bots().await?;
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0].id, 44);
    let user = f.db.ensure_user(202600, Some("new"), None).await?;
    assert!(user.id > 1200);
    f.db.import_accounts(user.id, &[imported("new@example.test", "new-token")])
        .await?;
    assert!(f.db.account_by_index(user.id, 1).await?.unwrap().id > 4002);
    // Two copies of the old account remain addressable by their original IDs.
    f.db.import_accounts(1200, &[imported("duplicate@example.test", "replacement")])
        .await?;
    assert_eq!(f.db.count_accounts(1200).await?, 2);
    assert!(f.db.account(1200, 4001).await?.is_some());
    assert!(f.db.account(1200, 4002).await?.is_some());
    f.finish().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; creates and removes an isolated schema"]
async fn imports_are_atomic_deduplicated_and_serialized_per_user() -> Result<()> {
    let f = Fixture::new(false).await?;
    let u = f.db.ensure_user(101, None, None).await?;
    let stats =
        f.db.import_accounts(
            u.id,
            &[
                imported("A@Example.test", "first"),
                imported("a@example.test", "last"),
                imported("b@example.test", "second"),
            ],
        )
        .await?;
    assert_eq!((stats.added, stats.updated), (2, 0));
    assert_eq!(f.db.count_accounts(u.id).await?, 2);
    let a = f.db.account_by_index(u.id, 1).await?.unwrap();
    assert_eq!(a.email, "a@example.test");
    assert_eq!(a.refresh_token, "last");
    let bad = imported("not-an-email", "invalid");
    assert!(
        f.db.import_accounts(u.id, &[imported("rollback@example.test", "x"), bad])
            .await
            .is_err()
    );
    assert_eq!(f.db.count_accounts(u.id).await?, 2);
    // A DB-side failure must also leave the whole batch unchanged.
    sqlx::query("ALTER TABLE mail_accounts ADD CONSTRAINT fixture_reject CHECK(email <> 'db-reject@example.test')")
        .execute(&f.db.pool).await?;
    assert!(
        f.db.import_accounts(
            u.id,
            &[
                imported("db-ok@example.test", "x"),
                imported("db-reject@example.test", "y")
            ]
        )
        .await
        .is_err()
    );
    assert_eq!(f.db.count_accounts(u.id).await?, 2);
    let left = [imported("concurrent@example.test", "left")];
    let right = [imported("CONCURRENT@example.test", "right")];
    let (l, r) = tokio::join!(
        f.db.import_accounts(u.id, &left),
        f.db.import_accounts(u.id, &right)
    );
    let (l, r) = (l?, r?);
    assert_eq!(l.added + r.added, 1);
    assert_eq!(l.updated + r.updated, 1);
    assert_eq!(f.db.count_accounts(u.id).await?, 3);
    f.finish().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; creates and removes an isolated schema"]
async fn telegram_append_preserves_duplicate_rows_order_raw_and_existing_notes() -> Result<()> {
    let f = Fixture::new(true).await?;
    f.db.set_note(1200, 4001, "Ghi chú cũ giữ nguyên").await?;
    let batch = [
        imported("duplicate@example.test", "first-new"),
        imported("Duplicate@example.test", "second-new"),
        imported("duplicate@example.test", "third-new"),
    ];
    let stats = f.db.append_accounts(1200, &batch).await?;
    assert_eq!((stats.added, stats.updated), (3, 0));
    assert_eq!(f.db.count_accounts(1200).await?, 5);
    let old = f.db.account(1200, 4001).await?.unwrap();
    assert_eq!(old.refresh_token, "old-token-a");
    assert_eq!(old.note, "Ghi chú cũ giữ nguyên");
    assert!(old.raw_input.is_empty());
    for (offset, input) in batch.iter().enumerate() {
        let row =
            f.db.account_by_index(1200, offset as i64 + 3)
                .await?
                .unwrap();
        assert_eq!(row.email, input.email);
        assert_eq!(row.refresh_token, input.refresh_token);
        assert_eq!(row.raw_input, input.raw_input);
        assert!(row.note.is_empty());
    }
    let stranger = f.db.ensure_user(202699, None, None).await?;
    f.db.append_accounts(stranger.id, &batch[..1]).await?;
    assert_eq!(f.db.count_accounts(stranger.id).await?, 1);
    assert_eq!(f.db.count_accounts(1200).await?, 5);

    // Validate first; a malformed row and a database rejection both roll back all rows.
    assert!(
        f.db.append_accounts(
            1200,
            &[
                imported("ok@example.test", "ok"),
                imported("invalid", "bad")
            ]
        )
        .await
        .is_err()
    );
    sqlx::query("ALTER TABLE mail_accounts ADD CONSTRAINT fixture_reject_append CHECK(email <> 'reject@example.test')")
        .execute(&f.db.pool).await?;
    assert!(
        f.db.append_accounts(
            1200,
            &[
                imported("ok@example.test", "ok"),
                imported("reject@example.test", "bad")
            ]
        )
        .await
        .is_err()
    );
    assert_eq!(f.db.count_accounts(1200).await?, 5);

    // Repeated and concurrent imports each append, without overwriting old credentials.
    let (left, right) = tokio::join!(
        f.db.append_accounts(1200, &batch),
        f.db.append_accounts(1200, &batch)
    );
    let (left, right) = (left?, right?);
    assert_eq!(
        (left.added + right.added, left.updated + right.updated),
        (6, 0)
    );
    assert_eq!(f.db.count_accounts(1200).await?, 11);
    let rows = f.db.accounts_after(1200, 4002, 100).await?;
    for group in rows.chunks_exact(3) {
        assert_eq!(group[0].refresh_token, "first-new");
        assert_eq!(group[1].refresh_token, "second-new");
        assert_eq!(group[2].refresh_token, "third-new");
    }
    f.finish().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; creates and removes an isolated schema"]
async fn public_url_prefers_nonempty_database_setting_then_environment() -> Result<()> {
    let f = Fixture::new(false).await?;
    sqlx::query("UPDATE bot_settings SET value='  https://admin.example.test/  ' WHERE key='PUBLIC_BASE_URL'")
        .execute(&f.db.pool).await?;
    assert_eq!(
        f.db.effective_public_base_url("https://env.example.test/")
            .await?,
        "https://admin.example.test"
    );
    sqlx::query("UPDATE bot_settings SET value='  ' WHERE key='PUBLIC_BASE_URL'")
        .execute(&f.db.pool)
        .await?;
    assert_eq!(
        f.db.effective_public_base_url(" https://env.example.test/ ")
            .await?,
        "https://env.example.test"
    );
    sqlx::query("DELETE FROM bot_settings WHERE key='PUBLIC_BASE_URL'")
        .execute(&f.db.pool)
        .await?;
    assert_eq!(f.db.effective_public_base_url("").await?, "");
    f.finish().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; verifies repeatable startup initialization"]
async fn startup_recreates_missing_defaults_without_resetting_existing_configuration() -> Result<()>
{
    let f = Fixture::new(true).await?;
    sqlx::query("UPDATE bot_settings SET description='custom description',is_secret=TRUE WHERE key='MAX_MAIL_WORKERS'").execute(&f.db.pool).await?;
    sqlx::query("UPDATE bot_settings SET value='' WHERE key='PUBLIC_BASE_URL'")
        .execute(&f.db.pool)
        .await?;
    f.db.ensure_defaults("https://env.example.test/").await?;
    assert_eq!(
        f.db.setting("MAX_MAIL_WORKERS").await?.as_deref(),
        Some("7")
    );
    let existing: (String, bool) = sqlx::query_as(
        "SELECT description,is_secret FROM bot_settings WHERE key='MAX_MAIL_WORKERS'",
    )
    .fetch_one(&f.db.pool)
    .await?;
    assert_eq!(existing, ("custom description".into(), true));
    assert_eq!(f.db.setting("PUBLIC_BASE_URL").await?.as_deref(), Some(""));
    let feature: (String, bool) =
        sqlx::query_as("SELECT description,enabled FROM features WHERE name='readmail'")
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(feature, ("Existing description".into(), false));
    // Simulate the next startup after a registered feature/setting was removed.
    sqlx::query("DELETE FROM bot_features WHERE feature_id='readmail'")
        .execute(&f.db.pool)
        .await?;
    sqlx::query("DELETE FROM user_permissions WHERE feature_id='readmail'")
        .execute(&f.db.pool)
        .await?;
    sqlx::query("DELETE FROM features WHERE name='readmail'")
        .execute(&f.db.pool)
        .await?;
    sqlx::query(
        "DELETE FROM bot_settings WHERE key IN ('TOKEN_EXCHANGE_CONCURRENCY','PUBLIC_BASE_URL')",
    )
    .execute(&f.db.pool)
    .await?;
    f.db.migrate().await?; // Recorded migration does not reseed removed rows itself.
    assert!(f.db.setting("TOKEN_EXCHANGE_CONCURRENCY").await?.is_none());
    f.db.ensure_defaults("https://env.example.test/").await?;
    f.db.ensure_defaults("https://different.example.test")
        .await?;
    assert_eq!(
        f.db.setting("TOKEN_EXCHANGE_CONCURRENCY").await?.as_deref(),
        Some("4")
    );
    assert_eq!(
        f.db.setting("PUBLIC_BASE_URL").await?.as_deref(),
        Some("https://env.example.test")
    );
    assert_eq!(
        f.db.setting("MAX_MAIL_WORKERS").await?.as_deref(),
        Some("7")
    );
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT enabled FROM features WHERE name='readmail'")
            .fetch_one(&f.db.pool)
            .await?
    );
    assert_eq!(f.db.count_accounts(1200).await?, 2);
    assert!(f.db.account(1200, 4001).await?.is_some());
    f.finish().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; creates and removes an isolated schema"]
async fn ownership_permissions_and_refresh_cas_are_enforced() -> Result<()> {
    let f = Fixture::new(false).await?;
    let owner = f.db.ensure_user(201, None, None).await?;
    let stranger = f.db.ensure_user(202, None, None).await?;
    f.db.import_accounts(owner.id, &[imported("owner@example.test", "original")])
        .await?;
    let a = f.db.account_by_index(owner.id, 1).await?.unwrap();
    assert!(f.db.account(stranger.id, a.id).await?.is_none());
    assert!(f.db.account_by_index(stranger.id, 1).await?.is_none());
    assert!(f.db.accounts_page(stranger.id, 0, 20).await?.is_empty());
    f.db.set_note(stranger.id, a.id, "foreign write").await?;
    f.db.update_refresh_token(stranger.id, a.id, "original", "foreign")
        .await?;
    assert!(!f.db.delete_account(stranger.id, a.id).await?);
    assert_eq!(f.db.delete_all_accounts(stranger.id).await?, 0);
    let unchanged = f.db.account(owner.id, a.id).await?.unwrap();
    assert!(unchanged.note.is_empty());
    assert_eq!(unchanged.refresh_token, "original");
    f.db.update_refresh_token(owner.id, a.id, "original", "rotated")
        .await?;
    f.db.update_refresh_token(owner.id, a.id, "original", "stale-result")
        .await?;
    assert_eq!(
        f.db.account(owner.id, a.id).await?.unwrap().refresh_token,
        "rotated"
    );
    f.db.import_accounts(owner.id, &[imported("owner@example.test", "new-import")])
        .await?;
    f.db.update_refresh_token(owner.id, a.id, "rotated", "late-refresh")
        .await?;
    assert_eq!(
        f.db.account(owner.id, a.id).await?.unwrap().refresh_token,
        "new-import"
    );
    assert!(f.db.allowed(owner.id, "readmail").await?);
    assert!(!f.db.allowed(owner.id, "missing-feature").await?);
    assert!(!f.db.allowed(9999999, "readmail").await?);
    sqlx::query(
        "INSERT INTO user_permissions(user_id,feature_id,allowed) VALUES($1,'readmail',FALSE)",
    )
    .bind(owner.id)
    .execute(&f.db.pool)
    .await?;
    assert!(!f.db.allowed(owner.id, "readmail").await?);
    sqlx::query("UPDATE user_permissions SET allowed=TRUE WHERE user_id=$1")
        .bind(owner.id)
        .execute(&f.db.pool)
        .await?;
    assert!(f.db.allowed(owner.id, "readmail").await?);
    sqlx::query("UPDATE telegram_users SET is_banned=TRUE WHERE id=$1")
        .bind(owner.id)
        .execute(&f.db.pool)
        .await?;
    assert!(!f.db.allowed(owner.id, "readmail").await?);
    sqlx::query("UPDATE telegram_users SET is_banned=FALSE WHERE id=$1")
        .bind(owner.id)
        .execute(&f.db.pool)
        .await?;
    sqlx::query("UPDATE features SET enabled=FALSE WHERE name='readmail'")
        .execute(&f.db.pool)
        .await?;
    assert!(!f.db.allowed(owner.id, "readmail").await?);
    f.finish().await
}

fn plan_has_index(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(plan_has_index),
        Value::Object(map) => {
            map.get("Node Type")
                .and_then(Value::as_str)
                .is_some_and(|n| n.contains("Index"))
                || map.values().any(plan_has_index)
        }
        _ => false,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; creates 10,000 synthetic accounts"]
async fn ten_thousand_accounts_use_bounded_pages_and_indexed_lookup() -> Result<()> {
    let f = Fixture::new(false).await?;
    let u = f.db.ensure_user(301, None, None).await?;
    let mut previous = 0i64;
    for total in [10i64, 1_000, 10_000] {
        sqlx::query("INSERT INTO mail_accounts(user_id,email,refresh_token,client_id,tenant_id,raw_input,note,added_at) SELECT $1,'mail'||n||'@example.test',repeat('x',1000),'client-a','consumers',repeat('y',1100),'',now() FROM generate_series($2::bigint,$3::bigint) AS n")
            .bind(u.id).bind(previous + 1).bind(total).execute(&f.db.pool).await?;
        previous = total;
        sqlx::query("ANALYZE mail_accounts")
            .execute(&f.db.pool)
            .await?;
        let id = f.db.account_by_index(u.id, 1).await?.unwrap().id;
        let start = Instant::now();
        for _ in 0..10 {
            assert!(f.db.account(u.id, id).await?.is_some());
        }
        let point = start.elapsed();
        let start = Instant::now();
        for _ in 0..10 {
            let old_style = sqlx::query("SELECT * FROM mail_accounts WHERE user_id=$1 ORDER BY id")
                .bind(u.id)
                .fetch_all(&f.db.pool)
                .await?;
            assert_eq!(old_style.len(), total as usize);
        }
        let full = start.elapsed();
        eprintln!(
            "DB-only local comparison: accounts={total}; 10 direct lookups={point:?}; 10 full credential-list loads={full:?}; credential text per full load={} bytes (excludes Python ORM, network providers and Telegram)",
            total * 2100
        );
    }
    assert_eq!(f.db.count_accounts(u.id).await?, 10_000);
    let page = f.db.accounts_page(u.id, 9800, 20).await?;
    assert_eq!(page.len(), 20);
    assert_eq!(page.first().unwrap().email, "mail9801@example.test");
    assert_eq!(f.db.accounts_page(u.id, 0, 100000).await?.len(), 100);
    let encoded = serde_json::to_value(&page)?;
    for row in encoded.as_array().unwrap() {
        let row = row.as_object().unwrap();
        assert_eq!(row.len(), 4);
        assert!(row.contains_key("id") && row.contains_key("email") && row.contains_key("note"));
        assert!(row.contains_key("tenant_id"));
    }
    let target = page[0].id;
    let plan: Value = sqlx::query_scalar("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) SELECT id,user_id,email,refresh_token,client_id,tenant_id,raw_input,note FROM mail_accounts WHERE user_id=$1 AND id=$2")
        .bind(u.id).bind(target).fetch_one(&f.db.pool).await?;
    assert!(
        plan_has_index(&plan),
        "single-account lookup must use an index with 10,000 rows: {plan}"
    );
    assert_eq!(plan[0]["Plan"]["Actual Rows"].as_i64(), Some(1));
    let start = Instant::now();
    for _ in 0..100 {
        assert!(f.db.account(u.id, target).await?.is_some());
    }
    eprintln!(
        "10,000 accounts: 100 indexed account lookups {:?}; PostgreSQL plan {}",
        start.elapsed(),
        plan
    );
    let after = f.db.accounts_after(u.id, target, 20).await?;
    assert_eq!(after.len(), 20);
    assert!(after.iter().all(|a| a.id > target));
    f.finish().await
}

#[tokio::test]
#[cfg(debug_assertions)]
#[ignore = "requires TEST_DATABASE_URL; tests admin HTTP routes against a legacy schema"]
async fn admin_auth_csrf_and_legacy_forms_work() -> Result<()> {
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use bot_telegram_rust::{config::Config, web};
    use http_body_util::BodyExt;
    use std::{net::SocketAddr, sync::Arc};
    use tower::ServiceExt;

    let f = Fixture::new(true).await?;
    let mock = MockMicrosoft::new().await?;
    let config = Arc::new(Config {
        database_url: String::new(),
        bind: "127.0.0.1:0".parse()?,
        admin_password: "Demo@1234".into(),
        signing_secret: "fixture-signing-secret-32-bytes-minimum".into(),
        public_base_url: "https://bot.example.test".into(),
        bot_token: None,
        db_connections: 4,
    });
    let app = web::router(f.db.clone(), Arc::new(mock.service()?), config.clone());
    let response = app
        .clone()
        .oneshot(Request::builder().uri("/admin").body(Body::empty())?)
        .await?;
    assert!(response.status().is_redirection());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/action")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("action=feature&enabled=on"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/login")
                .extension(ConnectInfo("127.0.0.1:45678".parse::<SocketAddr>()?))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("password=Demo%401234"))?,
        )
        .await?;
    assert!(response.status().is_redirection());
    let cookie = response.headers()["set-cookie"].to_str()?.to_owned();
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Strict")
            && cookie.contains("Secure")
    );
    // Existing deployments commonly keep PUBLIC_BASE_URL only in their DB.
    // A blank environment override must still produce Secure admin cookies.
    sqlx::query("UPDATE bot_settings SET value='https://db-config.example.test' WHERE key='PUBLIC_BASE_URL'")
        .execute(&f.db.pool).await?;
    let mut fallback_config = (*config).clone();
    fallback_config.public_base_url.clear();
    let fallback_app = web::router(
        f.db.clone(),
        Arc::new(mock.service()?),
        Arc::new(fallback_config),
    );
    let fallback_response = fallback_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/login")
                .extension(ConnectInfo("127.0.0.1:45678".parse::<SocketAddr>()?))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("password=Demo%401234"))?,
        )
        .await?;
    assert!(fallback_response.status().is_redirection());
    assert!(
        fallback_response.headers()["set-cookie"]
            .to_str()?
            .contains("; Secure")
    );
    let cookie = cookie.split(';').next().unwrap().to_owned();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
    assert!(!html.contains("fixture-token"));
    let csrf = input_value(&html, "csrf").context("CSRF field")?;
    assert!(!csrf.is_empty());
    for tab in ["bots", "users", "accounts", "settings"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/admin?tab={tab}"))
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "admin tab {tab}");
        let html = String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(!html.contains("old-token-a") && !html.contains("old-token-b"));
    }
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("action", "feature"),
            ("enabled", "on"),
            ("csrf", "invalid"),
        ])
        .finish();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/action")
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let forms: Vec<Vec<(&str, &str)>> = vec![
        vec![
            ("action", "bot"),
            ("id", "0"),
            ("name", "Second bot"),
            ("token", "fixture:second"),
            ("active", "on"),
            ("enabled", "on"),
        ],
        vec![("action", "user"), ("id", "1200"), ("allowed", "on")],
        vec![("action", "feature"), ("enabled", "on")],
        vec![
            ("action", "account"),
            ("user", "1200"),
            ("email", "admin@example.test"),
            ("refresh_token", "admin-refresh"),
            ("client_id", "client-admin"),
            ("tenant_id", "consumers"),
        ],
    ];
    for mut fields in forms {
        fields.push(("csrf", &csrf));
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .finish();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/action")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))?,
            )
            .await?;
        assert!(
            response.status().is_redirection(),
            "admin action {} returned {}",
            fields[0].1,
            response.status()
        );
    }
    assert!(f.db.allowed(1200, "readmail").await?);
    assert_eq!(f.db.active_bots().await?.len(), 2);
    let created =
        f.db.account_by_index(1200, 3)
            .await?
            .context("admin-created account")?;
    assert_eq!(
        created.raw_input, "admin@example.test||admin-refresh|client-admin|consumers",
        "export must remain re-importable"
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/mail/view/?t=forged")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    f.finish().await
}

#[cfg(debug_assertions)]
struct MockMicrosoft {
    base: String,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}
#[cfg(debug_assertions)]
impl MockMicrosoft {
    async fn new() -> Result<Self> {
        use axum::{
            Form, Json, Router,
            extract::State,
            routing::{get, post},
        };
        use std::sync::{Arc, atomic::AtomicUsize};
        async fn token(
            State(calls): State<Arc<AtomicUsize>>,
            Form(form): Form<std::collections::HashMap<String, String>>,
        ) -> (axum::http::StatusCode, Json<Value>) {
            calls.fetch_add(1, Ordering::SeqCst);
            let refresh = form.get("refresh_token").map(String::as_str).unwrap_or("");
            if refresh == "invalid-fixture-secret" {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(
                        serde_json::json!({"error":"invalid_grant","error_description":"invalid-fixture-secret MUST NEVER APPEAR IN ADMIN HTML","error_codes":[70000]}),
                    ),
                );
            }
            if refresh == "throttled-fixture-secret" {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(
                        serde_json::json!({"error":"temporarily_unavailable","error_description":"throttled-fixture-secret"}),
                    ),
                );
            }
            let rotated = match refresh {
                "rotate-fixture-input" => "rotate-fixture-output",
                "style-Rt!*$+/-_123" => "style-rotated!*$+/-_123",
                _ => refresh,
            };
            (
                axum::http::StatusCode::OK,
                Json(
                    serde_json::json!({"access_token":"fixture-access","refresh_token":rotated,"scope":"Mail.Read","expires_in":3600}),
                ),
            )
        }
        async fn messages(State(calls): State<Arc<AtomicUsize>>) -> Json<Value> {
            calls.fetch_add(1, Ordering::SeqCst);
            Json(serde_json::json!({"value":[]}))
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/{tenant}/oauth2/v2.0/token", post(token))
            .route("/graph/messages", get(messages))
            .route("/outlook/messages", get(messages))
            .route("/outlook/Messages", get(messages))
            .with_state(calls.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Ok(Self {
            base,
            calls,
            server,
        })
    }
    fn service(&self) -> Result<bot_telegram_rust::mail::MailService> {
        use bot_telegram_rust::mail::{MailOptions, MailService};
        MailService::with_test_endpoints(
            MailOptions::default(),
            &self.base,
            &format!("{}/graph/", self.base),
            &format!("{}/outlook/", self.base),
        )
    }
}
#[cfg(debug_assertions)]
impl Drop for MockMicrosoft {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[cfg(debug_assertions)]
struct AdminClient {
    app: axum::Router,
    cookie: String,
    csrf: String,
    mock: MockMicrosoft,
}
#[cfg(debug_assertions)]
impl AdminClient {
    async fn new(db: Db) -> Result<Self> {
        use axum::{body::Body, extract::ConnectInfo, http::Request};
        use bot_telegram_rust::{config::Config, web};
        use std::{net::SocketAddr, sync::Arc};
        use tower::ServiceExt;
        let mock = MockMicrosoft::new().await?;
        let app = web::router(
            db,
            Arc::new(mock.service()?),
            Arc::new(Config {
                database_url: String::new(),
                bind: "127.0.0.1:0".parse()?,
                admin_password: "Demo@1234".into(),
                signing_secret: "fixture-signing-secret-32-bytes-minimum".into(),
                public_base_url: "https://admin.example.test".into(),
                bot_token: None,
                db_connections: 4,
            }),
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/login")
                    .extension(ConnectInfo("127.0.0.1:43210".parse::<SocketAddr>()?))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("password=Demo%401234"))?,
            )
            .await?;
        assert!(response.status().is_redirection());
        let cookie = response.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let mut client = Self {
            app,
            cookie,
            csrf: String::new(),
            mock,
        };
        client.csrf = input_value(&client.get("/admin").await?, "csrf").context("CSRF field")?;
        Ok(client)
    }
    async fn get(&self, path: &str) -> Result<String> {
        use axum::{body::Body, http::Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("cookie", &self.cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK, "GET {path}");
        Ok(String::from_utf8(
            response.into_body().collect().await?.to_bytes().to_vec(),
        )?)
    }
    async fn post(
        &self,
        fields: &[(&str, &str)],
        status: axum::http::StatusCode,
    ) -> Result<String> {
        use axum::{body::Body, http::Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.extend_pairs(fields.iter().copied())
            .append_pair("csrf", &self.csrf);
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/action")
                    .header("cookie", &self.cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form.finish()))?,
            )
            .await?;
        assert_eq!(response.status(), status, "admin action {}", fields[0].1);
        Ok(String::from_utf8(
            response.into_body().collect().await?.to_bytes().to_vec(),
        )?)
    }
}

#[tokio::test]
#[cfg(debug_assertions)]
#[ignore = "requires TEST_DATABASE_URL; verifies full admin CRUD with Django foreign keys"]
async fn admin_v1_management_crud_matrix_filters_and_secret_preservation() -> Result<()> {
    use axum::http::StatusCode;
    let f = Fixture::new(true).await?;
    sqlx::query("UPDATE bots SET created_at='2020-01-02 03:04:05+00'")
        .execute(&f.db.pool)
        .await?;
    sqlx::query("UPDATE telegram_users SET created_at='2020-01-02 03:04:05+00',last_active='2020-02-03 04:05:06+00'").execute(&f.db.pool).await?;
    sqlx::query("UPDATE mail_accounts SET added_at='2020-01-02 03:04:05+00'")
        .execute(&f.db.pool)
        .await?;
    let client = AdminClient::new(f.db.clone()).await?;
    let ok = StatusCode::SEE_OTHER;
    for tab in [
        "bots",
        "users",
        "accounts",
        "features",
        "permissions",
        "settings",
    ] {
        let html = client.get(&format!("/admin?tab={tab}")).await?;
        assert!(!html.contains("old-token-a") && !html.contains("fixture-token"));
        if matches!(tab, "bots" | "users" | "accounts") {
            assert!(
                html.contains("02/01/2020 10:04:05 +07:00"),
                "{tab} must show legacy timestamp in v1 timezone"
            );
            assert!(
                !html.contains("name='created_at'") && !html.contains("name='added_at'"),
                "timestamps remain read-only"
            );
        }
        if tab == "users" {
            assert!(html.contains("03/02/2020 11:05:06 +07:00"));
        }
    }
    client
        .post(
            &[
                ("action", "feature_save"),
                ("name", "extra"),
                ("description", "<script>feature fixture</script>"),
                ("enabled", "on"),
            ],
            ok,
        )
        .await?;
    client
        .post(
            &[
                ("action", "bot_feature"),
                ("id", "44"),
                ("feature", "extra"),
                ("enabled", "on"),
            ],
            ok,
        )
        .await?;
    client
        .post(
            &[
                ("action", "permission"),
                ("user", "1200"),
                ("feature", "extra"),
            ],
            ok,
        )
        .await?;
    assert!(!f.db.allowed(1200, "extra").await?);
    client
        .post(
            &[
                ("action", "feature_save"),
                ("original", "extra"),
                ("name", "extra-renamed"),
                ("description", "renamed"),
                ("enabled", "on"),
            ],
            ok,
        )
        .await?;
    let attached: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bot_features WHERE feature_id='extra-renamed'")
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(attached, 1);
    let permission: i64 = sqlx::query_scalar(
        "SELECT id FROM user_permissions WHERE user_id=1200 AND feature_id='extra-renamed'",
    )
    .fetch_one(&f.db.pool)
    .await?;
    client
        .post(
            &[
                ("action", "permission"),
                ("id", &permission.to_string()),
                ("user", "1200"),
                ("feature", "extra-renamed"),
                ("allowed", "on"),
            ],
            ok,
        )
        .await?;
    assert!(f.db.allowed(1200, "extra-renamed").await?);
    client
        .post(&[("action", "feature"), ("enabled", "on")], ok)
        .await?;
    client
        .post(
            &[
                ("action", "permission_matrix"),
                ("row_1200", "on"),
                ("permission_1200_readmail", "on"),
            ],
            ok,
        )
        .await?;
    assert!(f.db.allowed(1200, "readmail").await?);
    assert!(!f.db.allowed(1200, "extra-renamed").await?);
    client
        .post(
            &[
                ("action", "user"),
                ("id", "1200"),
                ("telegram_id", "101200"),
                ("username", "edited-user"),
                ("first_name", "Đã sửa"),
                ("is_admin", "on"),
                ("allowed", "on"),
            ],
            ok,
        )
        .await?;
    let existing: (String, bool) =
        sqlx::query_as("SELECT username,is_admin FROM telegram_users WHERE id=1200")
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(existing, ("edited-user".into(), true));
    client
        .post(
            &[
                ("action", "user"),
                ("telegram_id", "992011"),
                ("username", "new-owner"),
                ("allowed", "on"),
            ],
            ok,
        )
        .await?;
    let uid: i64 = sqlx::query_scalar("SELECT id FROM telegram_users WHERE telegram_id=992011")
        .fetch_one(&f.db.pool)
        .await?;
    client
        .post(
            &[
                ("action", "create_account"),
                ("user", "1200"),
                ("email", "duplicate@example.test"),
                ("refresh_token", "new-fixture-token"),
                ("client_id", "new-client"),
                ("tenant_id", "consumers"),
                ("note", "original-note"),
                ("raw_input", "fixture-original-combo"),
            ],
            ok,
        )
        .await?;
    assert_eq!(f.db.count_accounts(1200).await?, 3);
    let account = f.db.account_by_index(1200, 3).await?.unwrap();
    client
        .post(
            &[
                ("action", "edit_account"),
                ("id", &account.id.to_string()),
                ("user", &uid.to_string()),
                ("email", "moved@example.test"),
                ("refresh_token", "rotated-admin-fixture"),
                ("client_id", "edited-client"),
                ("tenant_id", "organizations"),
                ("note", "find-this-note"),
                ("raw_input", ""),
            ],
            ok,
        )
        .await?;
    let moved = f.db.account(uid, account.id).await?.unwrap();
    assert_eq!(moved.refresh_token, "rotated-admin-fixture");
    assert_eq!(moved.raw_input, "fixture-original-combo");
    assert_eq!(
        f.db.account(1200, 4001).await?.unwrap().refresh_token,
        "old-token-a"
    );
    let html = client
        .get("/admin?tab=accounts&q=find-this-note&tenant=organizations")
        .await?;
    assert!(html.contains("moved@example.test"));
    assert!(!html.contains("duplicate@example.test"));
    assert!(!html.contains("rotated-admin-fixture"));
    assert!(html.contains(&format!("tab=users&amp;user={uid}")));
    let owner_page = client.get(&format!("/admin?tab=users&user={uid}")).await?;
    assert!(owner_page.contains("new-owner"));
    assert!(!owner_page.contains("edited-user"));
    client
        .post(
            &[
                ("action", "edit_account"),
                ("id", &account.id.to_string()),
                ("user", &uid.to_string()),
                ("email", "moved@example.test"),
                ("refresh_token", ""),
                ("client_id", "edited-client"),
                ("tenant_id", "organizations"),
                ("note", "retained-token"),
                ("clear_raw", "on"),
            ],
            ok,
        )
        .await?;
    let moved = f.db.account(uid, account.id).await?.unwrap();
    assert_eq!(moved.refresh_token, "rotated-admin-fixture");
    assert!(moved.raw_input.is_empty());
    client
        .post(
            &[
                ("action", "setting_save"),
                ("key", "PRIVATE_FIXTURE"),
                ("category", "general"),
                ("description", "test secret"),
                ("value", "private-fixture-value"),
                ("is_secret", "on"),
            ],
            ok,
        )
        .await?;
    assert!(
        !client
            .get("/admin?tab=settings&secret=true")
            .await?
            .contains("private-fixture-value")
    );
    client
        .post(
            &[
                ("action", "setting_save"),
                ("original", "PRIVATE_FIXTURE"),
                ("key", "PRIVATE_RENAMED"),
                ("category", "mail"),
                ("description", "keep blank"),
                ("value", ""),
                ("is_secret", "on"),
            ],
            ok,
        )
        .await?;
    assert_eq!(
        f.db.setting("PRIVATE_RENAMED").await?.as_deref(),
        Some("private-fixture-value")
    );
    let workers = f.db.setting("MAX_MAIL_WORKERS").await?;
    client
        .post(
            &[
                ("action", "setting"),
                ("key", "MAX_MAIL_WORKERS"),
                ("value", "0"),
            ],
            StatusCode::BAD_REQUEST,
        )
        .await?;
    assert_eq!(f.db.setting("MAX_MAIL_WORKERS").await?, workers);
    client
        .post(
            &[
                ("action", "setting"),
                ("key", "PUBLIC_BASE_URL"),
                ("value", "http://public.example.test"),
            ],
            StatusCode::BAD_REQUEST,
        )
        .await?;
    client
        .post(
            &[
                ("action", "setting"),
                ("key", "PUBLIC_BASE_URL"),
                ("value", "http://127.0.0.1:8080"),
            ],
            ok,
        )
        .await?;
    let selected = format!("pick_{uid}");
    client
        .post(
            &[
                ("action", "bulk"),
                ("entity", "users"),
                ("operation", "grant_all"),
                (&selected, "on"),
                ("confirm", "on"),
            ],
            ok,
        )
        .await?;
    assert!(f.db.allowed(uid, "extra-renamed").await?);
    client
        .post(
            &[
                ("action", "bulk"),
                ("entity", "users"),
                ("operation", "revoke_all"),
                (&selected, "on"),
                ("confirm", "on"),
            ],
            ok,
        )
        .await?;
    assert!(!f.db.allowed(uid, "extra-renamed").await?);
    // Delete follows Django's application-level cascades even without SQL ON DELETE CASCADE.
    client
        .post(
            &[
                ("action", "delete_user"),
                ("id", &uid.to_string()),
                ("confirm", "on"),
            ],
            ok,
        )
        .await?;
    assert_eq!(f.db.count_accounts(uid).await?, 0);
    client
        .post(
            &[
                ("action", "delete_feature"),
                ("name", "extra-renamed"),
                ("confirm", "on"),
            ],
            ok,
        )
        .await?;
    let links: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bot_features WHERE feature_id='extra-renamed'")
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(links, 0);
    client
        .post(
            &[("action", "delete_bot"), ("id", "44"), ("confirm", "on")],
            ok,
        )
        .await?;
    assert!(f.db.active_bots().await?.is_empty());
    client
        .post(
            &[
                ("action", "delete_setting"),
                ("key", "PRIVATE_RENAMED"),
                ("confirm", "on"),
            ],
            ok,
        )
        .await?;
    assert!(f.db.setting("PRIVATE_RENAMED").await?.is_none());
    f.finish().await
}

#[tokio::test]
#[cfg(debug_assertions)]
#[ignore = "requires TEST_DATABASE_URL; mailbox checks use only an isolated loopback mock"]
async fn admin_validates_mail_before_writes_and_keeps_failed_credentials_private() -> Result<()> {
    use axum::http::StatusCode;
    use bot_telegram_rust::import_validation::AccountValidationError;
    let f = Fixture::new(true).await?;
    let client = AdminClient::new(f.db.clone()).await?;
    let ok = StatusCode::SEE_OTHER;
    let bad = StatusCode::BAD_REQUEST;
    for action in ["create_account", "account"] {
        let html = client
            .post(
                &[
                    ("action", action),
                    ("user", "1200"),
                    ("email", "duplicate@example.test"),
                    ("refresh_token", "invalid-fixture-secret"),
                    ("client_id", "fixture-client"),
                    ("tenant_id", "consumers"),
                    ("raw_input", "private-raw-must-not-render"),
                    ("note", "must-not-be-saved"),
                ],
                bad,
            )
            .await?;
        assert!(html.contains(&AccountValidationError::Credentials.to_string()));
        assert!(!html.contains("invalid-fixture-secret"));
        assert!(!html.contains("private-raw-must-not-render"));
        assert!(!html.contains("MUST NEVER APPEAR"));
        assert_eq!(f.db.count_accounts(1200).await?, 2);
        assert_eq!(
            f.db.account(1200, 4001).await?.unwrap().refresh_token,
            "old-token-a"
        );
        assert_eq!(
            f.db.account(1200, 4002).await?.unwrap().refresh_token,
            "old-token-b"
        );
    }
    let html = client
        .post(
            &[
                ("action", "edit_account"),
                ("id", "4001"),
                ("user", "1200"),
                ("email", "unpersisted@example.test"),
                ("refresh_token", "invalid-fixture-secret"),
                ("client_id", "changed-client"),
                ("tenant_id", "consumers"),
                ("note", "must-not-be-saved"),
                ("raw_input", "private-edit-raw"),
            ],
            bad,
        )
        .await?;
    assert!(html.contains(&AccountValidationError::Credentials.to_string()));
    assert!(
        !html.contains("invalid-fixture-secret")
            && !html.contains("unpersisted@example.test")
            && !html.contains("private-edit-raw")
    );
    let old = f.db.account(1200, 4001).await?.unwrap();
    assert_eq!(old.email, "duplicate@example.test");
    assert_eq!(old.client_id, "client-a");
    assert_eq!(old.refresh_token, "old-token-a");
    assert!(old.note.is_empty() && old.raw_input.is_empty());
    let html = client
        .post(
            &[
                ("action", "create_account"),
                ("user", "1200"),
                ("email", "throttled@example.test"),
                ("refresh_token", "throttled-fixture-secret"),
                ("client_id", "fixture-client"),
                ("tenant_id", "consumers"),
            ],
            bad,
        )
        .await?;
    assert!(html.contains(&AccountValidationError::Throttled.to_string()));
    assert!(!html.contains("throttled-fixture-secret"));
    assert_eq!(f.db.count_accounts(1200).await?, 2);

    // An empty mailbox is valid; persist the rotated token while keeping the raw input.
    client
        .post(
            &[
                ("action", "create_account"),
                ("user", "1200"),
                ("email", "empty@example.test"),
                ("refresh_token", "rotate-fixture-input"),
                ("client_id", "fixture-client"),
                ("tenant_id", "consumers"),
                ("raw_input", "original-combo-stays-original"),
            ],
            ok,
        )
        .await?;
    let added = f.db.account_by_index(1200, 3).await?.unwrap();
    assert_eq!(added.refresh_token, "rotate-fixture-output");
    assert_eq!(added.raw_input, "original-combo-stays-original");
    let owner = f.db.ensure_user(993011, None, None).await?;
    let calls = client.mock.calls.load(Ordering::SeqCst);
    client
        .post(
            &[
                ("action", "edit_account"),
                ("id", &added.id.to_string()),
                ("user", &owner.id.to_string()),
                ("email", "empty@example.test"),
                ("refresh_token", ""),
                ("client_id", "fixture-client"),
                ("tenant_id", "consumers"),
                ("note", "metadata-only"),
            ],
            ok,
        )
        .await?;
    assert_eq!(
        client.mock.calls.load(Ordering::SeqCst),
        calls,
        "notes/owner-only edits must not contact Microsoft"
    );
    let moved = f.db.account(owner.id, added.id).await?.unwrap();
    assert_eq!(moved.refresh_token, "rotate-fixture-output");
    assert_eq!(moved.note, "metadata-only");
    assert_eq!(moved.raw_input, "original-combo-stays-original");
    // Credential replacement also validates and stores rotation, but never changes raw implicitly.
    client
        .post(
            &[
                ("action", "edit_account"),
                ("id", &added.id.to_string()),
                ("user", &owner.id.to_string()),
                ("email", "empty@example.test"),
                ("refresh_token", "rotate-fixture-input"),
                ("client_id", "second-fixture-client"),
                ("tenant_id", "consumers"),
                ("note", "validated-edit"),
            ],
            ok,
        )
        .await?;
    assert!(client.mock.calls.load(Ordering::SeqCst) > calls);
    let edited = f.db.account(owner.id, added.id).await?.unwrap();
    assert_eq!(edited.client_id, "second-fixture-client");
    assert_eq!(edited.refresh_token, "rotate-fixture-output");
    assert_eq!(edited.raw_input, "original-combo-stays-original");
    client
        .post(
            &[
                ("action", "account"),
                ("user", "1200"),
                ("email", "duplicate@example.test"),
                ("refresh_token", "rotate-fixture-input"),
                ("client_id", "fixture-client"),
                ("tenant_id", "consumers"),
                ("raw_input", "upsert-original"),
            ],
            ok,
        )
        .await?;
    assert_eq!(f.db.count_accounts(1200).await?, 2);
    for id in [4001, 4002] {
        let account = f.db.account(1200, id).await?.unwrap();
        assert_eq!(account.refresh_token, "rotate-fixture-output");
        assert_eq!(account.raw_input, "upsert-original");
    }
    f.finish().await
}

#[tokio::test]
#[cfg(debug_assertions)]
#[ignore = "requires TEST_DATABASE_URL; styled credential checks use loopback Microsoft only"]
async fn admin_normalizes_styled_credentials_before_check_compare_and_store_preserving_raw()
-> Result<()> {
    use axum::http::StatusCode;
    fn styled(value: &str, mode: u32) -> String {
        value
            .chars()
            .map(|c| {
                if mode == 2 && ('!'..='~').contains(&c) {
                    return char::from_u32(c as u32 + 0xfee0).unwrap();
                }
                let lower = if mode == 0 { 0x1d41a } else { 0x1d44e };
                let upper = if mode == 0 { 0x1d400 } else { 0x1d434 };
                if mode == 1 && c == 'h' {
                    return '\u{210e}';
                }
                if c.is_ascii_lowercase() {
                    char::from_u32(lower + c as u32 - 'a' as u32).unwrap()
                } else if c.is_ascii_uppercase() {
                    char::from_u32(upper + c as u32 - 'A' as u32).unwrap()
                } else {
                    c
                }
            })
            .collect()
    }
    let f = Fixture::new(true).await?;
    let client = AdminClient::new(f.db.clone()).await?;
    let ok = StatusCode::SEE_OTHER;
    let email = styled("styled@example.test", 0);
    let token = styled("style-Rt!*$+/-_123", 1);
    let canonical_client = "c".repeat(100);
    let client_id = styled(&canonical_client, 0); // 400 UTF-8 bytes before normalization; valid 100 after it.
    let tenant = styled("consumers", 2);
    let note = "𝐆𝐡𝐢 chú không đổi !*$";
    let fallback_raw = format!("{email}||{token}|{client_id}|{tenant}");
    client
        .post(
            &[
                ("action", "create_account"),
                ("user", "1200"),
                ("email", &email),
                ("refresh_token", &token),
                ("client_id", &client_id),
                ("tenant_id", &tenant),
                ("note", note),
            ],
            ok,
        )
        .await?;
    let added = f.db.account_by_index(1200, 3).await?.unwrap();
    assert_eq!(added.email, "styled@example.test");
    assert_eq!(added.client_id, canonical_client);
    assert_eq!(added.tenant_id, "consumers");
    assert_eq!(
        added.refresh_token, "style-rotated!*$+/-_123",
        "all token punctuation must reach the mock unchanged"
    );
    assert_eq!(added.raw_input, fallback_raw);
    assert_eq!(added.note, note);

    let calls = client.mock.calls.load(Ordering::SeqCst);
    let same_token = styled("style-rotated!*$+/-_123", 2);
    client
        .post(
            &[
                ("action", "edit_account"),
                ("id", &added.id.to_string()),
                ("user", "1200"),
                ("email", &styled("styled@example.test", 1)),
                ("refresh_token", &same_token),
                ("client_id", &styled(&canonical_client, 1)),
                ("tenant_id", &styled("consumers", 0)),
                ("note", "𝒏𝒐𝒕𝒆 !*$ unchanged"),
            ],
            ok,
        )
        .await?;
    assert_eq!(
        client.mock.calls.load(Ordering::SeqCst),
        calls,
        "styled aliases of unchanged credentials must not revalidate"
    );
    let unchanged = f.db.account(1200, added.id).await?.unwrap();
    assert_eq!(unchanged.raw_input, fallback_raw);
    assert_eq!(unchanged.note, "𝒏𝒐𝒕𝒆 !*$ unchanged");

    let explicit_raw = format!(
        "{}|private-password!*$|{}|{}|{}",
        styled("styled@example.test", 2),
        token,
        styled("updated-client", 1),
        tenant
    );
    client
        .post(
            &[
                ("action", "account"),
                ("user", "1200"),
                ("email", &styled("styled@example.test", 2)),
                ("refresh_token", &token),
                ("client_id", &styled("updated-client", 1)),
                ("tenant_id", &tenant),
                ("raw_input", &explicit_raw),
            ],
            ok,
        )
        .await?;
    assert_eq!(
        f.db.count_accounts(1200).await?,
        3,
        "styled email upsert must identify existing canonical email"
    );
    let updated = f.db.account(1200, added.id).await?.unwrap();
    assert_eq!(updated.client_id, "updated-client");
    assert_eq!(updated.refresh_token, "style-rotated!*$+/-_123");
    assert_eq!(updated.raw_input, explicit_raw);

    client
        .post(
            &[
                ("action", "edit_account"),
                ("id", &added.id.to_string()),
                ("user", "1200"),
                ("email", &styled("edited@example.test", 0)),
                ("refresh_token", &token),
                ("client_id", &styled("edited-client", 2)),
                ("tenant_id", &tenant),
                ("note", note),
            ],
            ok,
        )
        .await?;
    let edited = f.db.account(1200, added.id).await?.unwrap();
    assert_eq!(edited.email, "edited@example.test");
    assert_eq!(edited.client_id, "edited-client");
    assert_eq!(edited.refresh_token, "style-rotated!*$+/-_123");
    assert_eq!(edited.raw_input, explicit_raw);

    // Compare against canonical legacy credentials, without bulk-normalizing old rows.
    let legacy_email = styled("legacy@example.test", 0);
    let legacy_client = styled("legacy-client", 1);
    let legacy_token = styled("legacy-Rt!*$", 2);
    sqlx::query(
        "UPDATE mail_accounts SET email=$2,client_id=$3,refresh_token=$4,tenant_id=$5 WHERE id=$1",
    )
    .bind(4001i64)
    .bind(&legacy_email)
    .bind(&legacy_client)
    .bind(&legacy_token)
    .bind(&tenant)
    .execute(&f.db.pool)
    .await?;
    let calls = client.mock.calls.load(Ordering::SeqCst);
    client
        .post(
            &[
                ("action", "edit_account"),
                ("id", "4001"),
                ("user", "1200"),
                ("email", "legacy@example.test"),
                ("refresh_token", ""),
                ("client_id", "legacy-client"),
                ("tenant_id", "consumers"),
                ("note", "metadata only"),
            ],
            ok,
        )
        .await?;
    assert_eq!(client.mock.calls.load(Ordering::SeqCst), calls);
    let legacy = f.db.account(1200, 4001).await?.unwrap();
    assert_eq!(legacy.email, legacy_email);
    assert_eq!(legacy.refresh_token, legacy_token);
    assert_eq!(legacy.note, "metadata only");
    f.finish().await
}

#[tokio::test]
#[cfg(debug_assertions)]
#[ignore = "requires TEST_DATABASE_URL; mail-link failures must not contact a provider"]
async fn mail_view_distinguishes_missing_account_and_revoked_permission_before_network()
-> Result<()> {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use bot_telegram_rust::web::make_mail_token;
    use tower::ServiceExt;
    let f = Fixture::new(true).await?;
    let client = AdminClient::new(f.db.clone()).await?;
    let key = "fixture-signing-secret-32-bytes-minimum";
    let foreign = f.db.ensure_user(994022, None, None).await?;
    let cases = [
        (String::new(), StatusCode::BAD_REQUEST),
        ("invalid".into(), StatusCode::FORBIDDEN),
        (
            make_mail_token(key, 1200, 999999, "fixture-message"),
            StatusCode::NOT_FOUND,
        ),
        (
            make_mail_token(key, foreign.id, 4001, "fixture-message"),
            StatusCode::NOT_FOUND,
        ),
        (
            make_mail_token(key, 1200, 4001, "fixture-message"),
            StatusCode::FORBIDDEN,
        ),
    ];
    for (token, status) in cases {
        let response = client
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/mail/view/?t={token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status);
    }
    // A previously issued link becomes 404 after deletion, even with permissions enabled.
    sqlx::query("UPDATE features SET enabled=TRUE WHERE name='readmail'")
        .execute(&f.db.pool)
        .await?;
    sqlx::query("UPDATE user_permissions SET allowed=TRUE WHERE user_id=1200")
        .execute(&f.db.pool)
        .await?;
    let deleted_token = make_mail_token(key, 1200, 4001, "fixture-message");
    f.db.delete_account(1200, 4001).await?;
    let response = client
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/mail/view/?t={deleted_token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    sqlx::query("UPDATE telegram_users SET is_banned=TRUE WHERE id=1200")
        .execute(&f.db.pool)
        .await?;
    let denied = make_mail_token(key, 1200, 4002, "fixture-message");
    let response = client
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/mail/view/?t={denied}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        client.mock.calls.load(Ordering::SeqCst),
        0,
        "rejected mail links must not make OAuth or mailbox requests"
    );
    f.finish().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; tests login form, URL aliases and password rotation"]
async fn admin_login_handles_symbols_aliases_errors_and_password_rotation() -> Result<()> {
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use bot_telegram_rust::{
        config::Config,
        mail::{MailOptions, MailService},
        web,
    };
    use http_body_util::BodyExt;
    use std::{net::SocketAddr, sync::Arc};
    use tower::ServiceExt;

    let f = Fixture::new(false).await?;
    let config = Config {
        database_url: String::new(),
        bind: "127.0.0.1:0".parse()?,
        admin_password: "Demo@1234".into(),
        signing_secret: "fixture-signing-secret-32-bytes-minimum".into(),
        public_base_url: "https://bot.example.test".into(),
        bot_token: None,
        db_connections: 4,
    };
    let mail = Arc::new(MailService::new(MailOptions::default())?);
    let app = web::router(f.db.clone(), mail.clone(), Arc::new(config.clone()));
    let alert = regex::Regex::new(r#"\brole\s*=\s*["']alert["']"#)?;
    let mut cookie = String::new();
    for path in ["/admin/login", "/admin/login/"] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "login GET alias {path}");
        let html = String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(html.contains("login-form"));
        assert_eq!(input_value(&html, "password").as_deref(), Some(""));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .extension(ConnectInfo("127.0.0.1:45678".parse::<SocketAddr>()?))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("password=wrong-credential-marker"))?,
            )
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "incorrect password at {path}"
        );
        let html = String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(
            html.contains("login-form") && alert.is_match(&html),
            "error must stay beside the retry form"
        );
        assert_eq!(input_value(&html, "password").as_deref(), Some(""));
        assert!(!html.contains("wrong-credential-marker") && !html.contains("Demo@1234"));
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("password", "Demo@1234")
            .finish();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .extension(ConnectInfo("127.0.0.1:45678".parse::<SocketAddr>()?))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "correct symbol-containing password at {path}"
        );
        cookie = response.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin")
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let mut rotated_config = config.clone();
    rotated_config.admin_password = "Next@1234".into();
    let rotated = web::router(f.db.clone(), mail.clone(), Arc::new(rotated_config));
    let response = rotated
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert!(
        response.status().is_redirection(),
        "changing admin password must invalidate old sessions"
    );
    for (password, expected) in [
        ("Demo@1234", StatusCode::UNAUTHORIZED),
        ("Next@1234", StatusCode::SEE_OTHER),
    ] {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("password", password)
            .finish();
        let response = rotated
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/login")
                    .extension(ConnectInfo("127.0.0.1:45678".parse::<SocketAddr>()?))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(
            response.status(),
            expected,
            "password rotation must apply exactly"
        );
    }
    let limited = web::router(f.db.clone(), mail, Arc::new(config));
    for attempt in 0..9 {
        let response = limited
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/login")
                    .extension(ConnectInfo("192.0.2.10:45678".parse::<SocketAddr>()?))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("password=wrong-credential-marker"))?,
            )
            .await?;
        if attempt == 8 {
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            let html =
                String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
            assert!(html.contains("login-form") && alert.is_match(&html));
        } else {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }
    f.finish().await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL; exercises actual binary startup password validation"]
async fn nine_character_admin_password_with_symbol_passes_startup_validation() -> Result<()> {
    let f = Fixture::new(false).await?;
    let mut url = url::Url::parse(&std::env::var("TEST_DATABASE_URL")?)?;
    url.query_pairs_mut()
        .append_pair("options", &format!("-c search_path={}", f.schema));
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_bot-telegram-rust"))
        .arg("--migrate-only")
        .env_clear()
        .env("DATABASE_URL", url.as_str())
        .env("ADMIN_PASSWORD", "Demo@1234")
        .env("SIGNING_SECRET", "fixture-signing-secret-32-bytes-minimum")
        .env("RUST_LOG", "off")
        .output()
        .await?;
    assert!(
        output.status.success(),
        "binary must accept the configured 9-character password; status={}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    f.finish().await
}
