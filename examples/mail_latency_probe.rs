//! Explicitly selected real-mail benchmark. No mailbox content or credentials in output.
//! Fixture schema matches mail_probe.rs; rotations are persisted after every operation.
use anyhow::{Result, anyhow, ensure};
use bot_telegram_rust::{
    config::Config,
    db::Db,
    mail::{MailCredentials, MailOptions, MailService},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, time::Instant};

#[derive(Deserialize, Serialize)]
struct Input {
    account_id: i64,
    email: String,
    refresh_token: String,
    client_id: String,
    tenant_id: String,
}

#[derive(Clone, Copy)]
enum Operation<'a> {
    Read,
    Detail(&'a str),
    Codes,
}

fn provider(id: &str) -> &'static str {
    if id.starts_with("imap:") {
        "imap"
    } else if id.starts_with("outlook:") {
        "outlook"
    } else {
        "graph"
    }
}

fn safe_error_category(error: &anyhow::Error) -> &'static str {
    if let Some(message) = bot_telegram_rust::mail::safe_mail_error(error) {
        return if message.contains("vượt giới hạn") {
            "content_too_large"
        } else {
            "content_incomplete"
        };
    }
    if let Some(error) = error.downcast_ref::<async_imap::error::Error>() {
        return match error {
            async_imap::error::Error::Io(_) => "imap_io",
            async_imap::error::Error::No(_) => "imap_no",
            async_imap::error::Error::Bad(_) => "imap_bad",
            async_imap::error::Error::ConnectionLost => "imap_connection_lost",
            async_imap::error::Error::Parse(_) => "imap_parse",
            async_imap::error::Error::Validate(_) => "imap_command_validation",
            _ => "imap_other",
        };
    }
    if error.downcast_ref::<mailparse::MailParseError>().is_some() {
        return "mime_parse";
    }
    if error.downcast_ref::<std::io::Error>().is_some() {
        return "io";
    }
    "other"
}

async fn persist_rotation(
    mail: &MailService,
    db: &Db,
    creds: &mut MailCredentials,
    inputs: &mut [Input],
    index: usize,
    path: &Path,
) -> bool {
    let Some(rotated) = mail.rotated_refresh_token(creds).await else {
        return true;
    };
    // Match the explicitly selected row and its old credential. Do not overwrite a
    // newer import/rotation, or credentials owned by another user's duplicate row.
    let result = sqlx::query("UPDATE mail_accounts SET refresh_token=$1 WHERE id=$2 AND refresh_token=$3 AND lower(email)=lower($4) AND client_id=$5 AND tenant_id=$6")
        .bind(&rotated).bind(creds.account_id).bind(&creds.refresh_token)
        .bind(&creds.email).bind(&creds.client_id).bind(&creds.tenant_id)
        .execute(&db.pool).await;
    let mut next = rotated;
    let persisted = match result {
        Ok(result) if result.rows_affected() == 1 => true,
        Ok(_) => {
            // A running bot may have won the CAS. Reload its current credential
            // so subsequent requests follow the same behavior as production.
            match sqlx::query_scalar::<_, String>("SELECT refresh_token FROM mail_accounts WHERE id=$1 AND lower(email)=lower($2) AND client_id=$3 AND tenant_id=$4")
                .bind(creds.account_id).bind(&creds.email).bind(&creds.client_id)
                .bind(&creds.tenant_id).fetch_optional(&db.pool).await {
                    Ok(Some(current)) => { next = current; true }
                    _ => false,
                }
        }
        Err(_) => false,
    };
    // Even when the DB write fails, preserve the returned rotation in the private
    // fixture before aborting this sample. Existing file permissions are retained.
    creds.refresh_token = next.clone();
    inputs[index].refresh_token = next;
    let fixture_saved = serde_json::to_vec(inputs)
        .ok()
        .is_some_and(|bytes| std::fs::write(path, bytes).is_ok());
    persisted && fixture_saved
}

#[allow(clippy::too_many_arguments)]
async fn measure(
    mail: &MailService,
    db: &Db,
    creds: &mut MailCredentials,
    inputs: &mut [Input],
    index: usize,
    path: &Path,
    operation: Operation<'_>,
    phase: &str,
    attempt: usize,
) -> (Value, Option<String>, bool) {
    let start = Instant::now();
    let result = match operation {
        Operation::Read => mail.read(creds, 5).await,
        Operation::Detail(id) => mail.detail(creds, id).await,
        Operation::Codes => mail.read_codes(creds, 5).await,
    };
    let mail_ms = start.elapsed().as_millis();
    let persistence_start = Instant::now();
    let persisted = persist_rotation(mail, db, creds, inputs, index, path).await;
    let first = result
        .as_ref()
        .ok()
        .and_then(|r| r.messages.first())
        .map(|m| m.id.clone());
    let mut summary = json!({
        "phase":phase, "attempt":attempt, "ok":result.is_ok(),
        "mail_ms":mail_ms, "rotation_persisted":persisted,
        "persist_ms":persistence_start.elapsed().as_millis(),
        "total_ms":start.elapsed().as_millis(),
    });
    if let Ok(read) = &result {
        summary["message_count"] = json!(read.messages.len());
        if let Some(id) = &first {
            summary["provider"] = json!(provider(id));
        }
        if phase == "detail"
            && let Some(message) = read.messages.first()
        {
            summary["html_body"] = json!(message.content_type.eq_ignore_ascii_case("html"));
            summary["has_style_block"] =
                json!(message.body.to_ascii_lowercase().contains("<style"));
            summary["has_image"] = json!(message.body.to_ascii_lowercase().contains("<img"));
        }
    } else if let Err(error) = &result {
        summary["error_category"] = json!(safe_error_category(error));
        summary["error_chain_depth"] = json!(error.chain().count());
    }
    // Provider errors may contain mailbox identifiers: never print their text.
    (summary, first, persisted)
}

async fn run() -> Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| anyhow!("Missing fixture"))?;
    let path = Path::new(&path);
    let mut inputs: Vec<Input> = serde_json::from_slice(&std::fs::read(path)?)?;
    ensure!(
        !inputs.is_empty() && inputs.len() <= 10,
        "Select 1–10 accounts"
    );
    let config = Config::from_env()?;
    let db = Db::connect(&config.database_url, 2).await?;
    let mut all_ok = true;
    for index in 0..inputs.len() {
        let input = &inputs[index];
        let mut creds = MailCredentials {
            account_id: input.account_id,
            email: input.email.clone(),
            refresh_token: input.refresh_token.clone(),
            client_id: input.client_id.clone(),
            tenant_id: input.tenant_id.clone(),
            password: None,
            imap_host: None,
            imap_port: 993,
        };
        // New service per sample: no access-token or connection cache carries
        // across samples. Warm reads use the same service and updated credentials.
        let mail = MailService::new(MailOptions::default())?;
        let mut records = Vec::new();
        let mut first_id = None;
        let mut aborted = false;
        for attempt in 0..5 {
            let (record, first, persisted) = measure(
                &mail,
                &db,
                &mut creds,
                &mut inputs,
                index,
                path,
                Operation::Read,
                if attempt == 0 {
                    "cold_read"
                } else {
                    "warm_read"
                },
                if attempt == 0 { 1 } else { attempt },
            )
            .await;
            if first_id.is_none() {
                first_id = first;
            }
            all_ok &= record["ok"] == true && persisted;
            records.push(record);
            if !persisted {
                aborted = true;
                break;
            }
        }
        if !aborted {
            if let Some(id) = &first_id {
                for attempt in 1..=2 {
                    let (record, _, persisted) = measure(
                        &mail,
                        &db,
                        &mut creds,
                        &mut inputs,
                        index,
                        path,
                        Operation::Detail(id),
                        "detail",
                        attempt,
                    )
                    .await;
                    all_ok &= record["ok"] == true && persisted;
                    records.push(record);
                    if !persisted {
                        aborted = true;
                        break;
                    }
                }
            } else {
                records.push(json!({"phase":"detail","skipped":true,"reason":"no_message_available","attempts":2}));
            }
        }
        if !aborted {
            let (record, _, persisted) = measure(
                &mail,
                &db,
                &mut creds,
                &mut inputs,
                index,
                path,
                Operation::Codes,
                "codes",
                1,
            )
            .await;
            all_ok &= record["ok"] == true && persisted;
            records.push(record);
            aborted = !persisted;
        }
        if !aborted
            && index == 0
            && let (Ok(output), Some(id)) = (
                std::env::var("PROBE_MAIL_VIEW_TOKEN_FILE"),
                first_id.as_deref(),
            )
        {
            let user_id: Option<i64> = sqlx::query_scalar(
                "SELECT user_id FROM mail_accounts WHERE id=$1 AND lower(email)=lower($2)",
            )
            .bind(creds.account_id)
            .bind(&creds.email)
            .fetch_optional(&db.pool)
            .await?;
            if let Some(user_id) = user_id {
                let token = bot_telegram_rust::web::make_mail_token(
                    &config.signing_secret,
                    user_id,
                    creds.account_id,
                    id,
                );
                std::fs::write(&output, token)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600))?;
                }
            }
        }
        let success_count = records
            .iter()
            .filter(|r| r["ok"] == true && r["rotation_persisted"] == true)
            .count();
        let failure_count = records
            .iter()
            .filter(|r| r["ok"] == false || r["rotation_persisted"] == false)
            .count();
        let summary = json!({
            "sample":index+1, "cold_scope":"new_service_per_sample",
            "provider":first_id.as_deref().map(provider),
            "success_count":success_count, "failure_count":failure_count,
            "aborted_after_persistence_error":aborted, "operations":records,
        });
        println!("{summary}");
    }
    ensure!(all_ok, "One or more operations failed");
    Ok(())
}

#[tokio::main]
async fn main() {
    // Only the dedicated numeric transfer target is enabled. General mail-service
    // events contain account IDs and remain disabled, including at debug level.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "off,mail_transfer_metrics=debug",
        ))
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    if run().await.is_err() {
        eprintln!(
            "Mail latency probe failed; check the redacted operation status and private fixture."
        );
        std::process::exit(1);
    }
}
