//! Local synthetic preview, with the same viewer and CSP as production.
#[path = "../src/mail_ui.rs"]
mod mail_ui;
use axum::{Router, http::header, response::Html, routing::get};
use bot_telegram_rust::mail::{self, Code, MailMessage};
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let sample = MailMessage {
        subject: "Xác nhận đăng nhập vào tài khoản".into(),
        from_name: "Mail preview".into(),
        from_address: "noreply@example.test".into(),
        date: "01/12/2026 · 17:00".into(),
        content_type: "html".into(),
        code: Some(Code {value:"001234".into(),context:"Mã xác nhận".into()}),
        body: r##"<!DOCTYPE html><html><head><base href="http://127.0.0.1:58088/"><meta name="viewport" content="width=device-width,initial-scale=1"><style>body{margin:0;background:#edf4f2;font-family:Arial,sans-serif;color:#152722}.email{width:600px;max-width:100%;margin:auto;background:white}.pad{padding:32px}.headline{font-size:32px;line-height:1.2;margin:0 0 20px}.action{display:inline-block;padding:15px 24px;background:#156b54;color:#fff;text-decoration:none;border-radius:8px;font-weight:bold}@media(max-width:600px){.email{width:100%!important}.pad{padding:24px 20px!important}.headline{font-size:25px!important}}</style></head><body><table role="presentation" class="email" width="600" cellspacing="0" cellpadding="0"><tr><td class="pad" bgcolor="#dcefe6"><img src="demo/logo.svg" width="130" height="36" alt="Mail preview"></td></tr><tr><td class="pad"><h2 class="headline">Một email, nguyên vẹn<br>giao diện ban đầu.</h2><p style="font-size:16px;line-height:1.7">Màu sắc, font chữ, ảnh và bố cục responsive được giữ lại trong trang xem thư.</p><p style="font-size:28px;letter-spacing:6px;font-weight:bold;color:#156b54">001234</p><a class="action" href="https://example.test/verify" target="_self">Xác nhận đăng nhập</a></td></tr><tr><td class="pad" style="font-size:12px;color:#53685e;border-top:1px solid #dce8e1">Đây là dữ liệu tổng hợp để kiểm tra giao diện, không phải email thật.</td></tr></table></body></html>"##.into(),
        ..MailMessage::default()
    };
    let html = mail_ui::render("demo@example.test", &sample);
    let error = mail_ui::error("Link đã hết hạn.");
    let app=Router::new()
        .route("/preview",get(move ||{let html=html.clone();async move {Html(html)}}))
        .route("/error",get(move ||{let html=error.clone();async move {Html(html)}}))
        .route("/mail/assets/style.css",get(||async{([(header::CONTENT_TYPE,"text/css")],include_str!("../src/mail_view.css"))}))
        .route("/mail/assets/app.js",get(||async{([(header::CONTENT_TYPE,"text/javascript")],include_str!("../src/mail_view.js"))}))
        .route("/demo/logo.svg",get(||async{([(header::CONTENT_TYPE,"image/svg+xml")],r##"<svg xmlns="http://www.w3.org/2000/svg" width="130" height="36"><rect width="36" height="36" rx="8" fill="#156b54"/><path d="M8 12h20v14H8zm0 0 10 8 10-8" fill="none" stroke="white" stroke-width="2"/><text x="46" y="24" font-size="18" font-family="Arial" fill="#173c2e">Mail</text></svg>"##)}))
        .layer(axum::middleware::from_fn(|request:axum::extract::Request,next:axum::middleware::Next|async move {let mut response=next.run(request).await;response.headers_mut().insert("content-security-policy",mail_ui::PAGE_CSP.parse().unwrap());response.headers_mut().insert("referrer-policy","no-referrer".parse().unwrap());response}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:58088").await?;
    axum::serve(listener, app).await?;
    Ok(())
}
