//! Explicit, private fixture for verifying pre-import validation without adding rows.
//! Only redacted outcome/timing is printed. Successful token rotation is saved by CAS.
use anyhow::{Result, ensure};
use bot_telegram_rust::{
    config::Config,
    db::{Db, NewAccount},
    mail::{MailOptions, MailService},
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

fn styled_copy(value: &str) -> String {
    let mut styled = String::from("\u{2066}");
    for character in value.chars() {
        let code = match character {
            'A'..='Z' => 0x1d468 + (character as u32 - 'A' as u32),
            'a'..='z' => 0x1d482 + (character as u32 - 'a' as u32),
            '0'..='9' => 0x1d7ce + (character as u32 - '0' as u32),
            '@' => 0xff20,
            '.' => 0xff0e,
            _ => character as u32,
        };
        styled.push(char::from_u32(code).expect("valid styled Unicode"));
    }
    styled.push('\u{2069}');
    styled
}

async fn run() -> Result<()> {
    let path = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("Missing fixture"))?,
    );
    let mut inputs: Vec<Input> = serde_json::from_slice(&std::fs::read(&path)?)?;
    ensure!(
        inputs.len() == 1,
        "Exactly one authorized fixture is required"
    );
    let config = Config::from_env()?;
    let db = Db::connect(&config.database_url, 2).await?;
    let mail = MailService::new(MailOptions::default())?;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM mail_accounts")
        .fetch_one(&db.pool)
        .await?;
    let input = &mut inputs[0];
    let styled_input = std::env::args().any(|arg| arg == "--styled");
    let field = |value: &str| {
        if styled_input {
            styled_copy(value)
        } else {
            value.to_owned()
        }
    };
    let mut candidate = NewAccount {
        email: field(&input.email),
        refresh_token: field(&input.refresh_token),
        client_id: field(&input.client_id),
        tenant_id: field(&input.tenant_id),
        raw_input: String::new(),
    };
    candidate.raw_input = format!(
        "{}||{}|{}|{}",
        candidate.email, candidate.refresh_token, candidate.client_id, candidate.tenant_id
    );
    let start = Instant::now();
    let checked = match mail.validate_account(&candidate).await {
        Ok(checked) => checked,
        Err(_) => {
            println!(
                "{}",
                json!({"ok":false,"phase":"authorized_account","elapsed_ms":start.elapsed().as_millis()})
            );
            anyhow::bail!("Authorized account validation failed");
        }
    };
    let elapsed = start.elapsed().as_millis();
    ensure!(
        checked.raw_input == candidate.raw_input,
        "Raw input changed"
    );
    ensure!(
        checked.email == input.email
            && checked.client_id == input.client_id
            && checked.tenant_id == input.tenant_id,
        "Credential fields were not normalized correctly"
    );
    let rotated = checked.refresh_token != input.refresh_token;
    if rotated {
        let update = sqlx::query("UPDATE mail_accounts SET refresh_token=$1 WHERE id=$2 AND lower(email)=lower($3) AND refresh_token=$4 AND client_id=$5 AND tenant_id=$6")
            .bind(&checked.refresh_token).bind(input.account_id).bind(&input.email)
            .bind(&input.refresh_token).bind(&input.client_id).bind(&input.tenant_id)
            .execute(&db.pool).await?;
        // Save returned credential privately before handling a concurrent CAS winner.
        input.refresh_token = checked.refresh_token;
        std::fs::write(&path, serde_json::to_vec(&inputs)?)?;
        ensure!(
            update.rows_affected() == 1,
            "Credential changed concurrently; stop probe"
        );
    }
    println!(
        "{}",
        json!({"ok":true,"phase":"authorized_account","elapsed_ms":elapsed,"rotation_persisted":true,"raw_input_preserved":true,"styled_input":styled_input,"normalized_fields":true})
    );
    let invalid = NewAccount {
        email: candidate.email,
        refresh_token: "deliberately-invalid-validation-probe-token".into(),
        client_id: candidate.client_id,
        tenant_id: candidate.tenant_id,
        raw_input: String::new(),
    };
    let start = Instant::now();
    ensure!(
        mail.validate_account(&invalid).await.is_err(),
        "Invalid credential was accepted"
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM mail_accounts")
        .fetch_one(&db.pool)
        .await?;
    ensure!(before == after, "Probe unexpectedly changed row count");
    println!(
        "{}",
        json!({"ok":true,"phase":"invalid_token_rejected","elapsed_ms":start.elapsed().as_millis(),"account_count_unchanged":true})
    );
    Ok(())
}

#[tokio::main]
async fn main() {
    if run().await.is_err() {
        eprintln!("Validation probe failed; diagnostic details redacted");
        std::process::exit(1);
    }
}
