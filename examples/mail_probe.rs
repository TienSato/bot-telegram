//! Read-only mailbox probe. Credentials enter via a private JSON file, never logs.
use anyhow::Result;
use bot_telegram_rust::{
    config::Config,
    db::Db,
    mail::{MailCredentials, MailOptions, MailService},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{path::PathBuf, time::Instant};

#[derive(Deserialize, Serialize)]
struct Input {
    account_id: i64,
    email: String,
    refresh_token: String,
    client_id: String,
    tenant_id: String,
}
#[tokio::main]
async fn main() -> Result<()> {
    let path = PathBuf::from(
        std::env::args()
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("Pass a private JSON fixture path"))?,
    );
    let mut inputs: Vec<Input> = serde_json::from_slice(&std::fs::read(&path)?)?;
    anyhow::ensure!(
        inputs.len() <= 10,
        "At most 10 explicitly selected test accounts"
    );
    let config = Config::from_env()?;
    let db = Db::connect(&config.database_url, 2).await?;
    let mail = MailService::new(MailOptions::default())?;
    let mut all_ok = true;
    for index in 0..inputs.len() {
        let a = &inputs[index];
        let creds = MailCredentials {
            account_id: a.account_id,
            email: a.email.clone(),
            refresh_token: a.refresh_token.clone(),
            client_id: a.client_id.clone(),
            tenant_id: a.tenant_id.clone(),
            password: None,
            imap_host: None,
            imap_port: 993,
        };
        let start = Instant::now();
        let result = mail.read(&creds, 5).await;
        let elapsed = start.elapsed().as_millis();
        let mut summary = json!({"sample":index+1,"read_ok":result.is_ok(),"read_ms":elapsed});
        match result {
            Ok(read) => {
                summary["message_count"] = json!(read.messages.len());
                if let Some(first) = read.messages.first() {
                    summary["provider"] = json!(if first.id.starts_with("imap:") {
                        "imap"
                    } else if first.id.starts_with("outlook:") {
                        "outlook"
                    } else {
                        "graph"
                    });
                    let detail = mail.detail(&creds, &first.id).await;
                    summary["detail_ok"] = json!(detail.is_ok());
                    all_ok &= detail.is_ok();
                    if let Err(error) = detail {
                        summary["detail_error"] = json!(error.to_string());
                    }
                }
                let codes = mail.read_codes(&creds, 5).await;
                summary["codes_ok"] = json!(codes.is_ok());
                all_ok &= codes.is_ok();
                if let Ok(codes) = codes {
                    summary["codes_found_count"] =
                        json!(codes.messages.iter().filter(|m| m.code.is_some()).count());
                }
                let t = Instant::now();
                let second = mail.read(&creds, 5).await;
                summary["cached_read_ok"] = json!(second.is_ok());
                summary["cached_read_ms"] = json!(t.elapsed().as_millis());
                all_ok &= second.is_ok();
            }
            Err(error) => {
                summary["error"] = json!(error.to_string());
                all_ok = false;
            }
        }
        if let Some(rotated) = mail.rotated_refresh_token(&creds).await {
            sqlx::query("UPDATE mail_accounts SET refresh_token=$1 WHERE lower(email)=lower($2) AND refresh_token=$3")
                .bind(&rotated).bind(&creds.email).bind(&creds.refresh_token).execute(&db.pool).await?;
            inputs[index].refresh_token = rotated;
            std::fs::write(&path, serde_json::to_vec(&inputs)?)?;
        }
        println!("{summary}");
    }
    anyhow::ensure!(
        all_ok,
        "Some mailbox checks failed; see redacted result above"
    );
    Ok(())
}
