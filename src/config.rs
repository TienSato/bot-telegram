use anyhow::{Context, Result};
use std::{env, net::SocketAddr};

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub bind: SocketAddr,
    pub admin_password: String,
    pub signing_secret: String,
    pub public_base_url: String,
    pub bot_token: Option<String>,
    pub db_connections: u32,
}
impl Config {
    pub fn from_env() -> Result<Self> {
        dotenvy::dotenv().ok();
        let database_url =
            env::var("DATABASE_URL").or_else(|_| -> Result<String, anyhow::Error> {
                let mut u = url::Url::parse("postgres://localhost/readmailbot")?;
                u.set_username(&env::var("DB_USER").unwrap_or_else(|_| "readmailbot".into()))
                    .map_err(|_| anyhow::anyhow!("DB_USER không hợp lệ"))?;
                u.set_password(Some(
                    &env::var("DB_PASSWORD").context("Thiếu DATABASE_URL hoặc DB_PASSWORD")?,
                ))
                .map_err(|_| anyhow::anyhow!("DB_PASSWORD không hợp lệ"))?;
                u.set_host(Some(
                    &env::var("DB_HOST").unwrap_or_else(|_| "localhost".into()),
                ))?;
                u.set_port(Some(
                    env::var("DB_PORT")
                        .unwrap_or_else(|_| "5432".into())
                        .parse()?,
                ))
                .map_err(|_| anyhow::anyhow!("DB_PORT không hợp lệ"))?;
                u.set_path(&env::var("DB_NAME").unwrap_or_else(|_| "readmailbot".into()));
                Ok(u.into())
            })?;
        let admin_password =
            env::var("ADMIN_PASSWORD").context("Thiếu ADMIN_PASSWORD (ít nhất 8 ký tự)")?;
        let signing_secret = env::var("SIGNING_SECRET")
            .or_else(|_| env::var("DJANGO_SECRET_KEY"))
            .context("Thiếu SIGNING_SECRET")?;
        anyhow::ensure!(
            admin_password.chars().count() >= 8 && !admin_password.contains("change-me"),
            "ADMIN_PASSWORD cần ít nhất 8 ký tự và không dùng giá trị mẫu"
        );
        anyhow::ensure!(
            signing_secret.len() >= 32 && !signing_secret.contains("change-me"),
            "SIGNING_SECRET cần ít nhất 32 ký tự ngẫu nhiên"
        );
        let public_base_url = env::var("PUBLIC_BASE_URL")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_owned();
        if !public_base_url.is_empty() {
            let u = url::Url::parse(&public_base_url).context("PUBLIC_BASE_URL không hợp lệ")?;
            anyhow::ensure!(
                u.scheme() == "https"
                    || (u.scheme() == "http"
                        && matches!(u.host_str(), Some("localhost" | "127.0.0.1"))),
                "PUBLIC_BASE_URL phải là HTTPS (trừ localhost)"
            );
        }
        Ok(Self {
            database_url,
            bind: env::var("BIND_ADDR")
                .unwrap_or_else(|_| "127.0.0.1:8080".into())
                .parse()?,
            admin_password,
            signing_secret,
            public_base_url,
            bot_token: env::var("BOT_TOKEN").ok().filter(|s| !s.is_empty()),
            db_connections: env::var("DB_MAX_CONNECTIONS")
                .unwrap_or_else(|_| "12".into())
                .parse::<u32>()?
                .clamp(2, 100),
        })
    }
}
