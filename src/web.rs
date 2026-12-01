#[path = "mail_ui.rs"]
mod mail_ui;
#[path = "admin_management.rs"]
mod management;
#[path = "admin_ui.rs"]
mod ui;

use crate::{config::Config, db::Db, mail::MailService};
use axum::{
    Form, Router,
    extract::{ConnectInfo, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

#[derive(Clone)]
struct WebState {
    db: Db,
    mail: Arc<MailService>,
    config: Arc<Config>,
    attempts: Arc<Mutex<HashMap<IpAddr, (u64, u32)>>>,
}
#[derive(Serialize, Deserialize)]
struct Claims {
    purpose: String,
    exp: u64,
    user: i64,
    account: i64,
    message: String,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn sign(secret: &str, data: &[u8]) -> String {
    let payload = URL_SAFE_NO_PAD.encode(data);
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(payload.as_bytes());
    format!(
        "{}.{}",
        payload,
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}
fn verify(secret: &str, token: &str, purpose: &str) -> Option<Claims> {
    if token.len() > 8192 {
        return None;
    }
    let (payload, sig) = token.split_once('.')?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(payload.as_bytes());
    mac.verify_slice(&URL_SAFE_NO_PAD.decode(sig).ok()?).ok()?;
    let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (claims.purpose == purpose && claims.exp > now()).then_some(claims)
}
pub fn make_mail_token(secret: &str, user_id: i64, account_id: i64, message_id: &str) -> String {
    sign(
        secret,
        &serde_json::to_vec(&Claims {
            purpose: "mail".into(),
            exp: now() + 1800,
            user: user_id,
            account: account_id,
            message: message_id.into(),
        })
        .expect("claims"),
    )
}
fn admin_key(c: &Config) -> String {
    format!("{}:admin:{}", c.signing_secret, c.admin_password)
}
fn session(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|p| p.trim().strip_prefix("mail_admin="))
}
fn authenticated(s: &WebState, h: &HeaderMap) -> bool {
    session(h)
        .and_then(|v| verify(&admin_key(&s.config), v, "admin"))
        .is_some()
}
fn csrf(s: &WebState, h: &HeaderMap) -> String {
    sign(
        &admin_key(&s.config),
        format!("csrf:{}", session(h).unwrap_or("")).as_bytes(),
    )
}
fn check_csrf(s: &WebState, h: &HeaderMap, f: &HashMap<String, String>) -> bool {
    authenticated(s, h) && f.get("csrf").is_some_and(|t| t == &csrf(s, h))
}
pub fn router(db: Db, mail: Arc<MailService>, config: Arc<Config>) -> Router {
    Router::new().route("/",get(||async{Redirect::to("/admin")}))
        .route("/healthz",get(health)).route("/admin",get(admin))
        .route("/admin/",get(admin)).route("/admin/login",get(login_form).post(login))
        .route("/admin/login/",get(login_form).post(login))
        .route("/admin/assets/style.css",get(|| async { ([(header::CONTENT_TYPE,"text/css; charset=utf-8")],include_str!("admin.css")) }))
        .route("/admin/assets/app.js",get(|| async { ([(header::CONTENT_TYPE,"text/javascript; charset=utf-8")],include_str!("admin.js")) }))
        .route("/mail/assets/style.css",get(|| async { ([(header::CONTENT_TYPE,"text/css; charset=utf-8")],include_str!("mail_view.css")) }))
        .route("/mail/assets/app.js",get(|| async { ([(header::CONTENT_TYPE,"text/javascript; charset=utf-8")],include_str!("mail_view.js")) }))
        .route("/admin/action",post(action)).route("/mail/view/",get(mail_view))
        .layer(axum::extract::DefaultBodyLimit::max(256*1024))
        .layer(axum::middleware::from_fn(|request:axum::extract::Request,next:axum::middleware::Next|async move {
            let is_mail = request.uri().path().starts_with("/mail/");
            let mut response=next.run(request).await;
            let h=response.headers_mut();
            h.insert(header::CACHE_CONTROL,"no-store".parse().unwrap());
            h.insert("x-content-type-options","nosniff".parse().unwrap());
            h.insert("referrer-policy","no-referrer".parse().unwrap());
            h.insert("content-security-policy",if is_mail {mail_ui::PAGE_CSP} else {"default-src 'none'; style-src 'self' 'unsafe-inline'; script-src 'self'; img-src 'self' data:; frame-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"}.parse().unwrap());
            response
        }))
        .with_state(WebState{db,mail,config,attempts:Arc::new(Mutex::new(HashMap::new()))})
}
async fn health(State(s): State<WebState>) -> StatusCode {
    match sqlx::query("SELECT 1").execute(&s.db.pool).await {
        Ok(_) => StatusCode::OK,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn page(title: &str, body: String) -> Response {
    Html(ui::document(
        title,
        &format!("<main class='standalone'>{body}</main>"),
        "",
    ))
    .into_response()
}
fn admin_page(title: &str, body: String) -> Response {
    Html(ui::document(title, &body, "admin-page")).into_response()
}
fn login_page(error: Option<&str>) -> Response {
    Html(ui::login(error)).into_response()
}
async fn login_form() -> Response {
    login_page(None)
}
async fn login(
    State(s): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    {
        let mut attempts = s.attempts.lock().await;
        attempts.retain(|_, v| now().saturating_sub(v.0) < 60);
        if attempts.len() > 10_000 {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                login_page(Some(
                    "Có nhiều yêu cầu đăng nhập. Vui lòng thử lại sau một phút.",
                )),
            )
                .into_response();
        }
        let item = attempts.entry(peer.ip()).or_insert((now(), 0));
        item.1 += 1;
        if item.1 > 8 {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                login_page(Some(
                    "Bạn đã thử quá nhiều lần. Vui lòng chờ một phút rồi đăng nhập lại.",
                )),
            )
                .into_response();
        }
    }
    let provided = f.get("password").map(String::as_str).unwrap_or("");
    let mut mac = Hmac::<Sha256>::new_from_slice(s.config.signing_secret.as_bytes()).unwrap();
    mac.update(s.config.admin_password.as_bytes());
    let expected = mac.finalize().into_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(s.config.signing_secret.as_bytes()).unwrap();
    mac.update(provided.as_bytes());
    if mac.verify_slice(&expected).is_err() {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        return (
            StatusCode::UNAUTHORIZED,
            login_page(Some("Mật khẩu chưa đúng. Kiểm tra lại rồi thử lần nữa.")),
        )
            .into_response();
    }
    let token = sign(
        &admin_key(&s.config),
        &serde_json::to_vec(&Claims {
            purpose: "admin".into(),
            exp: now() + 8 * 3600,
            user: 0,
            account: 0,
            message: String::new(),
        })
        .unwrap(),
    );
    let public_url =
        s.db.setting("PUBLIC_BASE_URL")
            .await
            .ok()
            .flatten()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| s.config.public_base_url.clone());
    let secure = if public_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let mut response = Redirect::to("/admin").into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        format!(
            "mail_admin={token}; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=28800{secure}"
        )
        .parse()
        .unwrap(),
    );
    response
}
fn hidden(csrf: &str, action: &str, id: i64) -> String {
    format!(
        "<input type='hidden' name='csrf' value='{}'><input type='hidden' name='action' value='{}'><input type='hidden' name='id' value='{id}'>",
        esc(csrf),
        esc(action)
    )
}
fn checked(b: bool) -> &'static str {
    if b { " checked" } else { "" }
}
async fn admin(
    State(s): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authenticated(&s, &headers) {
        return Redirect::to("/admin/login").into_response();
    }
    match render_admin(&s, &headers, &q).await {
        Ok(body) => admin_page("Quản trị workspace", body),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Không đọc được dữ liệu quản trị.",
        )
            .into_response(),
    }
}
async fn render_admin(
    s: &WebState,
    h: &HeaderMap,
    q: &HashMap<String, String>,
) -> anyhow::Result<String> {
    use sqlx::Row;
    let csrf = csrf(s, h);
    let tab = q.get("tab").map(String::as_str).unwrap_or("overview");
    if matches!(
        tab,
        "bots" | "users" | "accounts" | "settings" | "features" | "permissions"
    ) {
        return management::render(s, &csrf, q, tab).await;
    }
    let mut b = String::new();
    let counts:(i64,i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM bots),(SELECT count(*) FROM bots WHERE is_active),(SELECT count(*) FROM telegram_users),(SELECT count(*) FROM mail_accounts)").fetch_one(&s.db.pool).await?;
    b.push_str(&format!(
        "<div class='stats-grid'>{}{}{}</div>",
        ui::stat(
            "Bot đang bật",
            counts.1,
            &format!("Trong tổng số {} bot", counts.0),
            "bot",
            "violet",
            "/admin?tab=bots"
        ),
        ui::stat(
            "Người dùng",
            counts.2,
            "Đã tham gia workspace",
            "users",
            "blue",
            "/admin?tab=users"
        ),
        ui::stat(
            "Tài khoản mail",
            counts.3,
            "Hộp thư đã kết nối",
            "mail",
            "mint",
            "/admin?tab=accounts"
        )
    ));
    b.push_str("<div class='dashboard-grid'><section class='panel'><div class='panel-heading'><div><h2>Bots của bạn</h2><p>Trạng thái cấu hình các bot Telegram</p></div><a class='text-link' href='/admin?tab=bots'>Xem tất cả</a></div>");
    let rows = sqlx::query("SELECT id,name,is_active FROM bots ORDER BY id DESC LIMIT 5")
        .fetch_all(&s.db.pool)
        .await?;
    if rows.is_empty() {
        b.push_str(&ui::empty(
            "bot",
            "Bắt đầu với bot đầu tiên",
            "Kết nối một bot Telegram để quản lý các hộp thư trong workspace.",
            "<a class='button primary' href='/admin?tab=bots#add-bot'>Thêm bot đầu tiên</a>",
        ));
    }
    for row in rows {
        let id: i64 = row.get("id");
        let name: String = row.get("name");
        let active: bool = row.get("is_active");
        b.push_str(&format!("<a class='bot-preview' href='/admin?tab=bots#bot-{id}'><span class='entity-icon'>{}</span><div class='entity-meta'><strong>{}</strong><small>Telegram bot · #{id}</small></div>{}</a>",ui::icon("bot"),esc(&name),ui::badge(if active{"Đang bật"}else{"Đã tắt"},if active{"green"}else{"gray"})));
    }
    b.push_str("</section><section class='panel'><div class='panel-heading'><div><h2>Truy cập nhanh</h2><p>Mọi thứ bạn cần, trong một nơi</p></div></div>");
    for (name, description, glyph, url, tone) in [
        (
            "Quản lý người dùng",
            "Cấp quyền và kiểm soát truy cập",
            "users",
            "users",
            "blue",
        ),
        (
            "Tài khoản mail",
            "Xem hộp thư và cập nhật thông tin",
            "mail",
            "accounts",
            "mint",
        ),
        (
            "Cấu hình workspace",
            "Điều chỉnh kết nối và giới hạn xử lý",
            "settings",
            "settings",
            "violet",
        ),
    ] {
        b.push_str(&format!("<a class='quick-link' href='/admin?tab={url}'><span class='stat-icon {tone}'>{}</span><div><strong>{name}</strong><small>{description}</small></div>{}</a>",ui::icon(glyph),ui::icon("chevron")));
    }
    b.push_str(&format!("</section></div><div class='guide-strip'>{}<div><h3>Một workspace, nhiều kết nối</h3><p>Quản lý bot, phân quyền người dùng và cập nhật hộp thư ngay từ thanh điều hướng.</p></div></div>",ui::icon("grid")));

    Ok(ui::shell(
        "overview",
        "Tổng quan",
        "Chào mừng trở lại. Đây là workspace X-Bot của bạn.",
        &csrf,
        "<a class='button secondary' href='/admin'>Làm mới</a><a class='button primary' href='/admin?tab=bots#add-bot'>Thêm bot</a>",
        &b,
    ))
}

async fn action(
    State(s): State<WebState>,
    headers: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if !check_csrf(&s, &headers, &f) {
        return (
            StatusCode::FORBIDDEN,
            "Phiên đăng nhập hoặc mã CSRF không hợp lệ.",
        )
            .into_response();
    }
    if f.get("action").is_some_and(|a| a == "logout") {
        let mut r = Redirect::to("/admin/login").into_response();
        r.headers_mut().insert(
            header::SET_COOKIE,
            "mail_admin=; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=0"
                .parse()
                .unwrap(),
        );
        return r;
    }
    let return_tab = management::return_tab(&f);
    match perform_action(&s, &f).await {
        Ok(Some(message)) => {
            let content = format!(
                "<section class='panel result-panel'><span class='entity-icon'>{}</span><h2>Kết quả kiểm tra kết nối</h2><p>{}</p><a class='button primary' href='/admin?tab=bots'>Quay lại danh sách bot</a></section>",
                ui::icon("bot"),
                esc(&message).replace('\n', "<br>")
            );
            admin_page(
                "Kết quả kiểm tra",
                ui::shell(
                    "bots",
                    "Kiểm tra kết nối",
                    "Xác thực kết nối từ workspace đến Telegram.",
                    &csrf(&s, &headers),
                    "",
                    &content,
                ),
            )
        }
        Ok(None) => Redirect::to(&format!("/admin?tab={return_tab}&saved=1")).into_response(),
        Err(error) => {
            let mut query = HashMap::from([
                ("tab".into(), return_tab.into()),
                ("error".into(), "1".into()),
            ]);
            if let Some(validation) =
                error.downcast_ref::<crate::import_validation::AccountValidationError>()
            {
                // Only this typed error has a provider-independent, secret-free
                // Display. Never render raw HTTP/SQL/credential errors to the page.
                query.insert("validation_error".into(), validation.to_string());
            }
            match render_admin(&s,&headers,&query).await {
                Ok(body) => (StatusCode::BAD_REQUEST,admin_page("Chưa lưu được thay đổi",body)).into_response(),
                Err(_) => (StatusCode::BAD_REQUEST,page("Chưa lưu được","<section><h1>Chưa lưu được thay đổi</h1><p>Kiểm tra dữ liệu rồi thử lại.</p><a class='button secondary' href='/admin'>Quay lại quản trị</a></section>".into())).into_response(),
            }
        }
    }
}
async fn perform_action(
    s: &WebState,
    f: &HashMap<String, String>,
) -> anyhow::Result<Option<String>> {
    management::perform(s, f).await
}

async fn mail_view(
    State(s): State<WebState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if q.get("t").is_none_or(String::is_empty) {
        return (
            StatusCode::BAD_REQUEST,
            Html(mail_ui::error("Thiếu token.")),
        )
            .into_response();
    }
    let Some(c) = q
        .get("t")
        .and_then(|t| verify(&s.config.signing_secret, t, "mail"))
    else {
        return (
            StatusCode::FORBIDDEN,
            Html(mail_ui::error("Link không hợp lệ hoặc hết hạn.")),
        )
            .into_response();
    };
    match load_mail(&s, c).await {
        Ok(body) => Html(body).into_response(),
        Err(error) => {
            let (status, message) = match error.downcast_ref::<MailViewError>() {
                Some(MailViewError::AccountNotFound) => {
                    (StatusCode::NOT_FOUND, "Không tìm thấy tài khoản.")
                }
                Some(MailViewError::AccessDenied) => {
                    (StatusCode::FORBIDDEN, "Bạn không còn quyền xem mail này.")
                }
                None => (
                    StatusCode::BAD_GATEWAY,
                    crate::mail::safe_mail_error(&error).unwrap_or(
                        "Không đọc được thư; máy chủ mail có thể không phản hồi. Vui lòng thử lại.",
                    ),
                ),
            };
            (status, Html(mail_ui::error(message))).into_response()
        }
    }
}

#[derive(Debug)]
enum MailViewError {
    AccountNotFound,
    AccessDenied,
}
impl std::fmt::Display for MailViewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AccountNotFound => "Không tìm thấy tài khoản",
            Self::AccessDenied => "Không có quyền",
        })
    }
}
impl std::error::Error for MailViewError {}

async fn load_mail(s: &WebState, c: Claims) -> anyhow::Result<String> {
    let a =
        s.db.account(c.user, c.account)
            .await?
            .ok_or(MailViewError::AccountNotFound)?;
    if !s.db.allowed(c.user, "readmail").await? {
        return Err(MailViewError::AccessDenied.into());
    }
    let credentials = a.credentials();
    let result = s.mail.detail(&credentials, &c.message).await;
    if let Some(token) = s.mail.rotated_refresh_token(&credentials).await {
        s.db.update_refresh_token(a.user_id, a.id, &a.refresh_token, &token)
            .await?;
    }
    let result = result?;
    if let Some(token) = result.rotated_refresh_token {
        s.db.update_refresh_token(a.user_id, a.id, &a.refresh_token, &token)
            .await?;
    }
    let m = result
        .messages
        .first()
        .ok_or_else(|| anyhow::anyhow!("Không có thư"))?;
    Ok(mail_ui::render(&a.email, m))
}
#[cfg(test)]
fn safe_mail_html(body: &str) -> String {
    mail_ui::safe_mail_html(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_links_cannot_be_tampered_or_used_as_admin() {
        let t = make_mail_token("secret", 7, 9, "id+special/characters");
        let c = verify("secret", &t, "mail").unwrap();
        assert_eq!((c.user, c.account), (7, 9));
        assert!(verify("wrong", &t, "mail").is_none());
        assert!(verify("secret", &t, "admin").is_none());
        assert!(verify("secret", &(t + "x"), "mail").is_none());
    }
    #[test]
    fn expired_links_are_rejected() {
        let t = sign(
            "s",
            &serde_json::to_vec(&Claims {
                purpose: "mail".into(),
                exp: now() - 1,
                user: 1,
                account: 1,
                message: "m".into(),
            })
            .unwrap(),
        );
        assert!(verify("s", &t, "mail").is_none());
    }
    #[test]
    fn html_attributes_are_escaped() {
        assert_eq!(esc("\"<script>&'"), "&quot;&lt;script&gt;&amp;&#39;");
    }
    #[test]
    fn mail_links_open_outside_sandbox_without_executable_markup() {
        let html = safe_mail_html(
            "<script>steal()</script><form action='https://bad.test'>x</form><a href='https://example.test/verify' target='_self' onclick='steal()'>Verify</a><a href='javascript:steal()'>bad</a>",
        );
        assert!(!html.contains("<script"));
        assert!(!html.contains("<form"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("javascript:"));
        assert!(html.contains("target=\"_blank\""));
        assert!(html.contains("noopener noreferrer"));
    }
}
