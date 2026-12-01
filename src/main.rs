use anyhow::Result;
use bot_telegram_rust::{
    config::Config,
    db::Db,
    mail::{MailOptions, MailService},
    telegram, web,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::task::JoinHandle;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "bot_telegram_rust=info,warn".into()),
        )
        .init();
    let config = Arc::new(Config::from_env()?);
    let db = Db::connect(&config.database_url, config.db_connections).await?;
    db.migrate().await?;
    if std::env::args().any(|a| a == "--migrate-only") {
        tracing::info!("Database migration complete");
        return Ok(());
    }
    db.ensure_defaults(&config.public_base_url).await?;
    if let Some(token) = &config.bot_token {
        db.seed_bot(token).await?;
    }
    // Ensure only one supervisor polls this database. PostgreSQL releases the lock on exit.
    let mut supervisor_lock = db.pool.acquire().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(821734093201::bigint)")
        .fetch_one(&mut *supervisor_lock)
        .await?;
    anyhow::ensure!(
        locked,
        "Đã có một tiến trình Rust đang chạy trên database này"
    );
    let mut lock_monitor = tokio::spawn(monitor_lock(supervisor_lock));
    let mut options = MailOptions {
        max_concurrent: 16,
        token_concurrency: 4,
        ..MailOptions::default()
    };
    if let Some(v) = db.setting("MAX_MAIL_WORKERS").await? {
        options.max_concurrent = v.trim().parse::<usize>().unwrap_or(16).clamp(4, 100);
    }
    if let Some(v) = db.setting("TOKEN_EXCHANGE_CONCURRENCY").await? {
        options.token_concurrency = v.trim().parse::<usize>().unwrap_or(4).clamp(1, 50);
    }
    let mail = Arc::new(MailService::new(options)?);
    let mut supervisor = tokio::spawn(supervise(db.clone(), mail.clone(), config.clone()));
    let mut limit_refresh = tokio::spawn(refresh_mail_limits(db.clone(), mail.clone()));
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    tracing::info!(address=%config.bind,"Rust mail bot/admin started");
    let mut server = tokio::spawn(async move {
        axum::serve(
            listener,
            web::router(db, mail, config)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    tokio::select! {
        result=&mut server => { result??; },
        result=&mut supervisor => { result??; },
        result=&mut lock_monitor => { result??; },
        result=&mut limit_refresh => { result??; },
        _=shutdown_signal()=> { tracing::info!("Shutting down"); }
    }
    supervisor.abort();
    server.abort();
    lock_monitor.abort();
    limit_refresh.abort();
    Ok(())
}
async fn refresh_mail_limits(db: Db, mail: Arc<MailService>) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let settings = tokio::try_join!(
            db.setting("MAX_MAIL_WORKERS"),
            db.setting("TOKEN_EXCHANGE_CONCURRENCY")
        );
        match settings {
            Ok((workers, tokens)) => {
                let workers = workers.and_then(|v| v.trim().parse().ok()).unwrap_or(16);
                let tokens = tokens.and_then(|v| v.trim().parse().ok()).unwrap_or(4);
                // Lowering limits may wait for active reads. A separate task keeps
                // bot configuration polling, HTTP requests and shutdown responsive.
                mail.reconfigure_limits(workers, tokens).await?;
            }
            Err(_) => tracing::warn!("Unable to refresh mail concurrency; keeping current limits"),
        }
    }
}
async fn monitor_lock(mut connection: sqlx::pool::PoolConnection<sqlx::Postgres>) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        // Fail closed when this specific session (and its advisory lock) is lost.
        // A new pool connection cannot prove that this supervisor still owns the lock.
        tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query("SELECT 1").execute(&mut *connection),
        )
        .await??;
    }
}
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("signal handler");
        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=term.recv()=>{}}
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
struct Running {
    token: String,
    enabled: bool,
    url: String,
    task: JoinHandle<()>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn supervise(db: Db, mail: Arc<MailService>, config: Arc<Config>) -> Result<()> {
    let mut running: HashMap<i64, Running> = HashMap::new();
    let mut interval = std::env::var("BOT_CHECK_INTERVAL")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(3, 3600) as u64;
    loop {
        match db.active_bots().await {
            Ok(bots) => {
                running.retain(|id, _| bots.iter().any(|b| b.id == *id));
                let url = db
                    .effective_public_base_url(&config.public_base_url)
                    .await?;
                for bot in bots {
                    if running.get(&bot.id).is_some_and(|r| {
                        r.token == bot.token
                            && r.enabled == bot.readmail_enabled
                            && r.url == url
                            && !r.task.is_finished()
                    }) {
                        continue;
                    }
                    // Await abortion before a new long poll with the same token starts.
                    if let Some(mut old) = running.remove(&bot.id) {
                        old.task.abort();
                        let _ = (&mut old.task).await;
                    }
                    let id = bot.id;
                    let token = bot.token.clone();
                    let enabled = bot.readmail_enabled;
                    let (d, m, u, s) = (
                        db.clone(),
                        mail.clone(),
                        url.clone(),
                        config.signing_secret.clone(),
                    );
                    let task = tokio::spawn(async move {
                        if telegram::run(bot, d, m, u, s).await.is_err() {
                            tracing::warn!(bot_id = id, "Bot stopped; supervisor will retry");
                        }
                    });
                    running.insert(
                        id,
                        Running {
                            token,
                            enabled,
                            url: url.clone(),
                            task,
                        },
                    );
                }
            }
            Err(_) => tracing::warn!("Unable to refresh bot configuration; retrying"),
        }
        if let Some(configured) = db
            .setting("BOT_CHECK_INTERVAL")
            .await
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<i64>().ok())
        {
            interval = configured.clamp(3, 3600) as u64;
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}
