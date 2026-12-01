use crate::mail::MailCredentials;
use anyhow::Result;
use serde::Serialize;
use sqlx::{FromRow, PgPool, postgres::PgPoolOptions};
use std::time::Duration;

#[derive(Clone)]
pub struct Db {
    pub pool: PgPool,
}

#[derive(Clone, FromRow)]
pub struct BotConfig {
    pub id: i64,
    pub name: String,
    pub token: String,
    pub readmail_enabled: bool,
}

#[derive(Clone, FromRow, Serialize)]
pub struct User {
    pub id: i64,
    pub telegram_id: i64,
    pub is_banned: bool,
    pub is_admin: bool,
}

#[derive(Clone, FromRow, Serialize)]
pub struct AccountSummary {
    pub id: i64,
    pub email: String,
    pub note: String,
    pub tenant_id: String,
}

// No Debug/Serialize on credentials: accidental structured logs must not reveal them.
#[derive(Clone, FromRow)]
pub struct MailAccount {
    pub id: i64,
    pub user_id: i64,
    pub email: String,
    pub refresh_token: String,
    pub client_id: String,
    pub tenant_id: String,
    pub raw_input: String,
    pub note: String,
}
impl MailAccount {
    pub fn credentials(&self) -> MailCredentials {
        MailCredentials {
            account_id: self.id,
            email: self.email.clone(),
            refresh_token: self.refresh_token.clone(),
            client_id: self.client_id.clone(),
            tenant_id: self.tenant_id.clone(),
            password: None,
            imap_host: None,
            imap_port: 993,
        }
    }
}

pub struct NewAccount {
    pub email: String,
    pub refresh_token: String,
    pub client_id: String,
    pub tenant_id: String,
    pub raw_input: String,
}
#[derive(Default, Debug, Serialize)]
pub struct ImportStats {
    pub added: usize,
    pub updated: usize,
}

fn validate_accounts(items: &[NewAccount]) -> Result<()> {
    anyhow::ensure!(
        items.len() <= 10_000,
        "Tối đa 10.000 tài khoản mỗi lần nhập"
    );
    for a in items {
        anyhow::ensure!(
            a.email.contains('@')
                && a.email.len() <= 320
                && !a.refresh_token.is_empty()
                && !a.client_id.is_empty()
                && a.client_id.len() <= 255
                && a.tenant_id.len() <= 255,
            "Dữ liệu tài khoản không hợp lệ"
        );
    }
    Ok(())
}

impl Db {
    pub async fn connect(url: &str, max: u32) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max)
            .acquire_timeout(Duration::from_secs(5))
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET statement_timeout = '15s'")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(url)
            .await?;
        Ok(Self { pool })
    }
    pub async fn migrate(&self) -> Result<()> {
        sqlx::migrate!().run(&self.pool).await?;
        Ok(())
    }
    /// V1 recreates missing registered features/settings at every startup.
    /// Preserve all existing values, including disabled features and blank URLs.
    pub async fn ensure_defaults(&self, public_base_url: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO features(name,description,enabled) VALUES('readmail','Đọc mail Hotmail/Outlook',TRUE) ON CONFLICT(name) DO NOTHING")
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO bot_settings(key,value,category,description,is_secret) VALUES ('MAX_MAIL_WORKERS','16','mail','Số tác vụ mail đồng thời (cập nhật tự động khoảng 30 giây)',FALSE),('TOKEN_EXCHANGE_CONCURRENCY','4','mail','Số yêu cầu đổi token đồng thời (cập nhật tự động khoảng 30 giây)',FALSE),('BOT_CHECK_INTERVAL','10','general','Chu kỳ cập nhật danh sách bot, giây',FALSE),('PUBLIC_BASE_URL',$1,'general','URL HTTPS công khai',FALSE) ON CONFLICT(key) DO NOTHING")
            .bind(public_base_url.trim().trim_end_matches('/')).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn ensure_user(
        &self,
        telegram_id: i64,
        username: Option<&str>,
        first_name: Option<&str>,
    ) -> Result<User> {
        // Skip frequent last_active writes when metadata is unchanged.
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO telegram_users(telegram_id,username,first_name,is_admin,is_banned,created_at,last_active) VALUES($1,$2,$3,FALSE,FALSE,now(),now()) ON CONFLICT(telegram_id) DO UPDATE SET username=EXCLUDED.username, first_name=EXCLUDED.first_name,last_active=now() WHERE telegram_users.last_active < now()-interval '60 seconds' OR telegram_users.username IS DISTINCT FROM EXCLUDED.username OR telegram_users.first_name IS DISTINCT FROM EXCLUDED.first_name")
            .bind(telegram_id).bind(username).bind(first_name).execute(&mut *tx).await?;
        let user = sqlx::query_as(
            "SELECT id,telegram_id,is_banned,is_admin FROM telegram_users WHERE telegram_id=$1",
        )
        .bind(telegram_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(user)
    }
    pub async fn allowed(&self, user_id: i64, feature: &str) -> Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM telegram_users u JOIN features f ON f.name=$2 LEFT JOIN user_permissions p ON p.user_id=u.id AND p.feature_id=f.name WHERE u.id=$1 AND NOT u.is_banned AND f.enabled AND COALESCE(p.allowed,TRUE))")
            .bind(user_id).bind(feature).fetch_one(&self.pool).await?)
    }
    pub async fn accounts_page(
        &self,
        user_id: i64,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<AccountSummary>> {
        Ok(sqlx::query_as("SELECT id,email,note,tenant_id FROM mail_accounts WHERE user_id=$1 ORDER BY id LIMIT $2 OFFSET $3")
            .bind(user_id).bind(limit.clamp(1,100)).bind(offset.max(0)).fetch_all(&self.pool).await?)
    }
    pub async fn count_accounts(&self, user_id: i64) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM mail_accounts WHERE user_id=$1")
                .bind(user_id)
                .fetch_one(&self.pool)
                .await?,
        )
    }
    pub async fn account(&self, user_id: i64, id: i64) -> Result<Option<MailAccount>> {
        Ok(sqlx::query_as("SELECT id,user_id,email,refresh_token,client_id,tenant_id,raw_input,note FROM mail_accounts WHERE user_id=$1 AND id=$2")
            .bind(user_id).bind(id).fetch_optional(&self.pool).await?)
    }
    pub async fn account_by_index(&self, user_id: i64, index: i64) -> Result<Option<MailAccount>> {
        if index < 1 {
            return Ok(None);
        }
        Ok(sqlx::query_as("SELECT id,user_id,email,refresh_token,client_id,tenant_id,raw_input,note FROM mail_accounts WHERE user_id=$1 ORDER BY id OFFSET $2 LIMIT 1")
            .bind(user_id).bind(index-1).fetch_optional(&self.pool).await?)
    }
    pub async fn accounts_after(
        &self,
        user_id: i64,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<MailAccount>> {
        Ok(sqlx::query_as("SELECT id,user_id,email,refresh_token,client_id,tenant_id,raw_input,note FROM mail_accounts WHERE user_id=$1 AND id>$2 ORDER BY id LIMIT $3")
            .bind(user_id).bind(after_id).bind(limit.clamp(1,100)).fetch_all(&self.pool).await?)
    }
    /// Telegram /them preserves v1 semantics: every input row creates a new account.
    /// One ordered batch avoids a database round trip per mailbox, including duplicates.
    pub async fn append_accounts(&self, user_id: i64, items: &[NewAccount]) -> Result<ImportStats> {
        validate_accounts(items)?;
        if items.is_empty() {
            return Ok(ImportStats::default());
        }
        let mut tx = self.pool.begin().await?;
        // Keep each user's concurrent Telegram/admin imports contiguous and ordered.
        sqlx::query("SELECT id FROM telegram_users WHERE id=$1 FOR UPDATE")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        let emails: Vec<_> = items.iter().map(|a| a.email.trim()).collect();
        let refresh: Vec<_> = items.iter().map(|a| a.refresh_token.as_str()).collect();
        let clients: Vec<_> = items.iter().map(|a| a.client_id.as_str()).collect();
        let tenants: Vec<_> = items.iter().map(|a| a.tenant_id.as_str()).collect();
        let raw: Vec<_> = items.iter().map(|a| a.raw_input.as_str()).collect();
        let added = sqlx::query(
            "INSERT INTO mail_accounts(user_id,email,refresh_token,client_id,tenant_id,raw_input,note,added_at) SELECT $1,email,rt,cid,tenant,raw,'',now() FROM unnest($2::text[],$3::text[],$4::text[],$5::text[],$6::text[]) WITH ORDINALITY AS incoming(email,rt,cid,tenant,raw,n) ORDER BY n",
        )
        .bind(user_id)
        .bind(&emails)
        .bind(&refresh)
        .bind(&clients)
        .bind(&tenants)
        .bind(&raw)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(ImportStats {
            added: added as usize,
            updated: 0,
        })
    }

    /// Explicit admin import/update by mailbox identity; Telegram uses append_accounts.
    pub async fn import_accounts(&self, user_id: i64, items: &[NewAccount]) -> Result<ImportStats> {
        validate_accounts(items)?;
        if items.is_empty() {
            return Ok(ImportStats::default());
        }
        let mut tx = self.pool.begin().await?;
        // Serialize imports for this user only, including concurrent bots. Old duplicates stay intact.
        sqlx::query("SELECT id FROM telegram_users WHERE id=$1 FOR UPDATE")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        let emails: Vec<_> = items
            .iter()
            .map(|a| a.email.trim().to_lowercase())
            .collect();
        let refresh: Vec<_> = items.iter().map(|a| a.refresh_token.as_str()).collect();
        let clients: Vec<_> = items.iter().map(|a| a.client_id.as_str()).collect();
        let tenants: Vec<_> = items.iter().map(|a| a.tenant_id.as_str()).collect();
        let raw: Vec<_> = items.iter().map(|a| a.raw_input.as_str()).collect();
        let (added,updated):(i64,i64)=sqlx::query_as(r#"
WITH incoming AS (
 SELECT DISTINCT ON (email) email,rt,cid,tenant,raw FROM unnest($2::text[],$3::text[],$4::text[],$5::text[],$6::text[]) WITH ORDINALITY AS x(email,rt,cid,tenant,raw,n) ORDER BY email,n DESC
), existing AS (SELECT DISTINCT lower(a.email) AS email FROM mail_accounts a JOIN incoming i ON lower(a.email)=i.email WHERE a.user_id=$1),
updated AS (UPDATE mail_accounts a SET refresh_token=i.rt,client_id=i.cid,tenant_id=i.tenant,raw_input=i.raw FROM incoming i WHERE a.user_id=$1 AND lower(a.email)=i.email RETURNING a.id),
added AS (INSERT INTO mail_accounts(user_id,email,refresh_token,client_id,tenant_id,raw_input,note,added_at) SELECT $1,i.email,i.rt,i.cid,i.tenant,i.raw,'',now() FROM incoming i WHERE NOT EXISTS(SELECT 1 FROM existing e WHERE e.email=i.email) RETURNING id)
SELECT (SELECT count(*) FROM added),(SELECT count(*) FROM existing)
"#).bind(user_id).bind(&emails).bind(&refresh).bind(&clients).bind(&tenants).bind(&raw).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(ImportStats {
            added: added as usize,
            updated: updated as usize,
        })
    }
    pub async fn set_note(&self, user_id: i64, id: i64, note: &str) -> Result<()> {
        anyhow::ensure!(note.chars().count() <= 2000, "Ghi chú tối đa 2.000 ký tự");
        sqlx::query("UPDATE mail_accounts SET note=$3 WHERE user_id=$1 AND id=$2")
            .bind(user_id)
            .bind(id)
            .bind(note)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    pub async fn delete_account(&self, user_id: i64, id: i64) -> Result<bool> {
        Ok(
            sqlx::query("DELETE FROM mail_accounts WHERE user_id=$1 AND id=$2")
                .bind(user_id)
                .bind(id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }
    pub async fn delete_all_accounts(&self, user_id: i64) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM mail_accounts WHERE user_id=$1")
            .bind(user_id)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
    pub async fn update_refresh_token(
        &self,
        user_id: i64,
        id: i64,
        old: &str,
        new: &str,
    ) -> Result<()> {
        // CAS prevents a slow request overwriting newly imported credentials; raw_input remains original.
        sqlx::query("UPDATE mail_accounts SET refresh_token=$4 WHERE user_id=$1 AND id=$2 AND refresh_token=$3")
            .bind(user_id).bind(id).bind(old).bind(new).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn active_bots(&self) -> Result<Vec<BotConfig>> {
        Ok(sqlx::query_as("SELECT b.id,b.name,b.token,COALESCE((SELECT bf.enabled FROM bot_features bf WHERE bf.bot_id=b.id AND bf.feature_id='readmail'),NOT EXISTS(SELECT 1 FROM bot_features bf WHERE bf.bot_id=b.id)) AS readmail_enabled FROM bots b WHERE b.is_active ORDER BY b.id").fetch_all(&self.pool).await?)
    }
    pub async fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM bot_settings WHERE key=$1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }
    /// Match v1: an admin/database URL overrides the environment fallback.
    pub async fn effective_public_base_url(&self, fallback: &str) -> Result<String> {
        let configured = self.setting("PUBLIC_BASE_URL").await?.unwrap_or_default();
        let configured = configured.trim().trim_end_matches('/');
        let value = if configured.is_empty() {
            fallback
        } else {
            configured
        };
        Ok(value.trim().trim_end_matches('/').to_owned())
    }
    pub async fn seed_bot(&self, token: &str) -> Result<()> {
        sqlx::query("INSERT INTO bots(name,token,description,is_active,created_at) VALUES('Mail Bot',$1,'',TRUE,now()) ON CONFLICT(token) DO NOTHING").bind(token).execute(&self.pool).await?;
        Ok(())
    }
}
