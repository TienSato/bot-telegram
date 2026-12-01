//! Server-rendered admin UI. No external fonts, scripts, trackers or UI dependencies.
use super::esc;

pub fn icon(name: &str) -> String {
    let path = match name {
        "grid" => {
            "<rect x='3' y='3' width='7' height='7' rx='1.5'/><rect x='14' y='3' width='7' height='7' rx='1.5'/><rect x='3' y='14' width='7' height='7' rx='1.5'/><rect x='14' y='14' width='7' height='7' rx='1.5'/>"
        }
        "bot" => {
            "<rect x='4' y='7' width='16' height='14' rx='4'/><path d='M12 3v4M2 12v4m20-4v4M9 16h6'/><path d='M8 11h.01M16 11h.01' stroke-width='3'/>"
        }
        "users" => {
            "<path d='M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2m20 0v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75'/><circle cx='9' cy='7' r='4'/>"
        }
        "mail" => "<rect x='3' y='5' width='18' height='14' rx='3'/><path d='m3 7 9 6 9-6'/>",
        "settings" => {
            "<path d='M4 7h16M4 17h16'/><circle cx='9' cy='7' r='3' fill='currentColor' stroke='none'/><circle cx='16' cy='17' r='3' fill='currentColor' stroke='none'/>"
        }
        "plus" => "<path d='M12 5v14M5 12h14'/>",
        "arrow" => "<path d='M5 12h14m-6-6 6 6-6 6'/>",
        "chevron" => "<path d='m9 5 7 7-7 7'/>",
        "refresh" => {
            "<path d='M20 7v5h-5M4 17v-5h5M6.1 6.1a8 8 0 0 1 13.2 3M4.7 14.9a8 8 0 0 0 13.2 3'/>"
        }
        "logout" => "<path d='M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4m7 14 5-5-5-5M21 12H9'/>",
        "lock" => {
            "<rect x='5' y='10' width='14' height='11' rx='3'/><path d='M8 10V7a4 4 0 0 1 8 0v3M12 14v3'/>"
        }
        "eye" => {
            "<path d='M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12Z'/><circle cx='12' cy='12' r='3'/>"
        }
        "check" => "<path d='m5 12 4 4L19 6'/>",
        "alert" => "<circle cx='12' cy='12' r='9'/><path d='M12 7v6m0 4h.01'/>",
        "shield" => "<path d='m12 3 8 4v6c0 5-8 8-8 8s-8-3-8-8V7l8-4Z'/><path d='m8 12 3 3 5-6'/>",
        "menu" => "<path d='M4 6h16M4 12h16M4 18h16'/>",
        "edit" => "<path d='m16 3 5 5L9 20l-6 1 1-6L16 3Zm-2 2 5 5'/>",
        "play" => "<path d='m8 5 11 7-11 7V5Z'/>",
        "trash" => "<path d='M3 6h18M9 6V3h6v3M5 6l1 15h12l1-15M10 10v7m4-7v7'/>",
        _ => "<circle cx='12' cy='12' r='9'/><path d='M12 8v4m0 4h.01'/>",
    };
    format!(
        "<svg class='icon' viewBox='0 0 24 24' fill='none' stroke='currentColor' stroke-width='1.7' stroke-linecap='round' stroke-linejoin='round' aria-hidden='true'>{path}</svg>"
    )
}
pub fn document(title: &str, body: &str, class: &str) -> String {
    format!(
        "<!doctype html><html lang='vi'><head><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1'><meta name='color-scheme' content='light'><title>{} · X-Bot</title><link rel='stylesheet' href='/admin/assets/style.css'><script src='/admin/assets/app.js' defer></script></head><body class='{}'>{}</body></html>",
        esc(title),
        esc(class),
        body
    )
}
pub fn shell(
    tab: &str,
    title: &str,
    subtitle: &str,
    csrf: &str,
    actions: &str,
    content: &str,
) -> String {
    let mut nav = String::new();
    for (key, name, glyph) in [
        ("overview", "Tổng quan", "grid"),
        ("bots", "Bots Telegram", "bot"),
        ("users", "Người dùng", "users"),
        ("accounts", "Tài khoản mail", "mail"),
        ("features", "Tính năng", "grid"),
        ("permissions", "Phân quyền", "shield"),
        ("settings", "Cấu hình", "settings"),
    ] {
        nav.push_str(&format!(
            "<a class='nav-item{}' href='/admin?tab={key}'{}>{}<span>{name}</span>{}</a>",
            if tab == key { " active" } else { "" },
            if tab == key {
                " aria-current='page'"
            } else {
                ""
            },
            icon(glyph),
            if tab == key {
                icon("chevron")
            } else {
                String::new()
            }
        ));
    }
    format!(
        r#"<a class='skip-link' href='#main'>Đến nội dung chính</a><div class='workspace'><aside class='sidebar' id='sidebar'><a class='brand' href='/admin'><span class='brand-mark'>{}</span><span>X-Bot<small>MAIL WORKSPACE</small></span></a><p class='nav-caption'>KHÔNG GIAN QUẢN TRỊ</p><nav aria-label='Điều hướng chính'>{nav}</nav><div class='sidebar-bottom'><div class='workspace-note'>{}<div><strong>Quản lý tập trung</strong><p>Bot, người dùng và hộp thư<br>trong một không gian.</p></div></div><form method='post' action='/admin/action'><input type='hidden' name='csrf' value='{}'><input type='hidden' name='action' value='logout'><button class='logout' type='submit'>{}<span>Đăng xuất</span></button></form></div></aside><div class='app-main'><header class='topbar'><button class='icon-button menu-toggle' type='button' aria-controls='sidebar' aria-expanded='false' aria-label='Mở điều hướng' data-menu-toggle>{}</button><div class='breadcrumb'>Workspace<span>/</span><strong>{}</strong></div><div class='admin-identity'><span class='avatar'>{}</span><span>Quản trị viên</span></div></header><main id='main' class='main-content'><div class='page-heading'><div><p class='eyebrow'>X-BOT WORKSPACE</p><h1>{}</h1><p class='page-description'>{}</p></div><div class='heading-actions'>{actions}</div></div>{content}<footer class='content-footer'><span>X-Bot · Mail workspace</span><span>Quản lý rõ ràng. Thao tác gọn gàng.</span></footer></main></div></div>"#,
        icon("mail"),
        icon("shield"),
        esc(csrf),
        icon("logout"),
        icon("menu"),
        esc(title),
        icon("lock"),
        esc(title),
        esc(subtitle)
    )
}
pub fn login(error: Option<&str>) -> String {
    let error_html = error
        .map(|e| {
            format!(
                "<p class='field-error' id='password-error' role='alert'>{}<span>{}</span></p>",
                icon("alert"),
                esc(e)
            )
        })
        .unwrap_or_default();
    let body = format!(
        r#"<main class='login-layout'><section class='login-brand'><a class='brand' href='/admin/login'><span class='brand-mark'>{}</span><span>X-Bot<small>MAIL WORKSPACE</small></span></a><div class='brand-story'><div class='brand-kicker'><span></span> KHÔNG GIAN QUẢN TRỊ CỦA BẠN</div><h1>Mọi hộp thư.<br>Một không gian.</h1><p>Quản lý bot Telegram, tài khoản mail và quyền truy cập một cách rõ ràng, gọn gàng.</p><div class='inbox-art' aria-hidden='true'><div class='orbit orbit-one'></div><div class='orbit orbit-two'></div><div class='art-window'><div class='art-toolbar'><i></i><i></i><i></i><span></span></div><div class='art-row'><span class='art-icon violet'>{}</span><div><b></b><i></i></div><span class='art-check'>{}</span></div><div class='art-row'><span class='art-icon blue'>{}</span><div><b></b><i></i></div><span class='art-check'>{}</span></div><div class='art-row'><span class='art-icon mint'>{}</span><div><b></b><i></i></div><span class='art-check'>{}</span></div></div><div class='floating-lock'>{}</div><div class='floating-mail'>{}</div></div></div><p class='brand-footnote'>X-Bot · Telegram &amp; Mail Management</p></section><section class='login-panel'><div class='login-mobile-brand'><span class='brand-mark'>{}</span><strong>X-Bot</strong></div><div class='login-form-wrap'><div class='login-symbol'>{}</div><p class='eyebrow'>CHÀO MỪNG TRỞ LẠI</p><h2>Đăng nhập quản trị</h2><p class='login-intro'>Nhập mật khẩu để tiếp tục vào workspace của bạn.</p><form id='login-form' method='post' action='/admin/login' data-submit-form><label for='admin-password'>Mật khẩu quản trị</label><div class='password-field{}'><input id='admin-password' type='password' name='password' required autocomplete='current-password' placeholder='Nhập mật khẩu của bạn'{}><button class='password-toggle' type='button' data-password-toggle='admin-password' aria-label='Hiện mật khẩu' aria-pressed='false'>{}</button></div>{error_html}<button class='button primary login-submit' type='submit'><span>Đăng nhập</span>{}</button></form><div class='login-security'>{}<p>Chỉ dành cho quản trị viên được cấp quyền.</p></div></div><p class='login-footnote'>Một nơi để quản lý mọi kết nối của bạn.</p></section></main>"#,
        icon("mail"),
        icon("mail"),
        icon("check"),
        icon("bot"),
        icon("check"),
        icon("users"),
        icon("check"),
        icon("lock"),
        icon("mail"),
        icon("mail"),
        icon("lock"),
        if error.is_some() { " invalid" } else { "" },
        if error.is_some() {
            " aria-invalid='true' aria-describedby='password-error'"
        } else {
            ""
        },
        icon("eye"),
        icon("arrow"),
        icon("shield")
    );
    document("Đăng nhập quản trị", &body, "login-page")
}
pub fn badge(text: &str, tone: &str) -> String {
    format!(
        "<span class='badge {}'><span></span>{}</span>",
        esc(tone),
        esc(text)
    )
}
pub fn empty(icon_name: &str, title: &str, text: &str, action: &str) -> String {
    format!(
        "<div class='empty-state'><span class='empty-icon'>{}</span><h3>{}</h3><p>{}</p>{}</div>",
        icon(icon_name),
        esc(title),
        esc(text),
        action
    )
}
pub fn notice(text: &str, kind: &str) -> String {
    format!(
        "<div class='notice {}' role='status'>{}<span>{}</span></div>",
        esc(kind),
        icon(if kind == "error" { "alert" } else { "check" }),
        esc(text)
    )
}
pub fn stat(label: &str, value: i64, caption: &str, glyph: &str, tone: &str, href: &str) -> String {
    format!(
        "<a class='stat-card' href='{}'><div class='stat-top'><span>{}</span><span class='stat-icon {}'>{}</span></div><strong>{}</strong><div class='stat-caption'><span>{}</span>{}</div></a>",
        esc(href),
        esc(label),
        esc(tone),
        icon(glyph),
        value,
        esc(caption),
        icon("arrow")
    )
}
pub fn pagination(tab: &str, offset: i64, total: i64, user: i64) -> String {
    let previous = if offset > 0 {
        format!(
            "<a class='button secondary' href='/admin?tab={}&amp;offset={}&amp;user={user}'>Trang trước</a>",
            esc(tab),
            (offset - 25).max(0)
        )
    } else {
        "<button class='button secondary' disabled>Trang trước</button>".into()
    };
    let next = if offset + 25 < total {
        format!(
            "<a class='button secondary' href='/admin?tab={}&amp;offset={}&amp;user={user}'>Trang tiếp</a>",
            esc(tab),
            offset + 25
        )
    } else {
        "<button class='button secondary' disabled>Trang tiếp</button>".into()
    };
    format!(
        "<nav class='pagination' aria-label='Phân trang'><p>Hiển thị <strong>{}–{}</strong> trong <strong>{total}</strong></p><div>{previous}{next}</div></nav>",
        if total == 0 { 0 } else { offset + 1 },
        (offset + 25).min(total)
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_login_keeps_accessible_form() {
        let html = login(Some("Mật khẩu chưa đúng."));
        assert!(html.contains("id='login-form'"));
        assert!(html.contains("autocomplete='current-password'"));
        assert!(html.contains("aria-describedby='password-error'"));
        assert!(html.contains("data-password-toggle"));
    }
    #[test]
    fn navigation_exposes_active_page_and_escapes_content() {
        let html = shell("users", "<bad>", "ok", "'csrf", "", "test");
        assert!(html.contains("aria-current='page'"));
        assert!(html.contains("&lt;bad&gt;"));
        assert!(!html.contains("value=''csrf"));
    }
    #[test]
    fn empty_pagination_has_no_fake_next_page() {
        let html = pagination("users", 0, 0, 0);
        assert!(html.contains("0–0"));
        assert_eq!(html.matches(" disabled").count(), 2);
        assert!(!html.contains("offset=25"));
    }
}
