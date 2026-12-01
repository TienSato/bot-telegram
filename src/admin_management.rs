//! Authenticated management views. Every mutation goes through web::action's CSRF check.
use super::{WebState, checked, esc, hidden, ui};
use crate::credential_text::{normalize_credential_text, normalize_new_account};
use crate::db::NewAccount;
use anyhow::{Result, ensure};
use sqlx::{Row, postgres::PgRow};
use std::collections::HashMap;

fn value<'a>(fields: &'a HashMap<String, String>, key: &str) -> &'a str {
    fields.get(key).map(String::as_str).unwrap_or("")
}
fn number(fields: &HashMap<String, String>, key: &str) -> i64 {
    value(fields, key).parse().unwrap_or(0)
}
fn text(row: &PgRow, key: &str) -> String {
    row.try_get::<Option<String>, _>(key)
        .ok()
        .flatten()
        .unwrap_or_default()
}
fn timestamp(row: &PgRow, key: &str, label: &str) -> String {
    let utc: chrono::DateTime<chrono::Utc> = row.get(key);
    // The v1 Django admin uses Asia/Ho_Chi_Minh (UTC+07:00).
    let local = utc.with_timezone(&chrono::FixedOffset::east_opt(7 * 3600).expect("UTC+7"));
    format!(
        "<p class='field'><span>{}</span><time datetime='{}'>{}</time></p>",
        esc(label),
        utc.to_rfc3339(),
        local.format("%d/%m/%Y %H:%M:%S %:z")
    )
}
fn input(name: &str, label: &str, val: &str, attrs: &str) -> String {
    format!(
        "<label class='field'><span>{}</span><input name='{}' value='{}' {}></label>",
        esc(label),
        esc(name),
        esc(val),
        attrs
    )
}
fn area(name: &str, label: &str, val: &str) -> String {
    format!(
        "<label class='field full'><span>{}</span><textarea name='{}' rows='3'>{}</textarea></label>",
        esc(label),
        esc(name),
        esc(val)
    )
}
fn checkbox(name: &str, label: &str, on: bool) -> String {
    format!(
        "<label class='checkbox-label'><input type='checkbox' name='{}'{}>{}</label>",
        esc(name),
        checked(on),
        esc(label)
    )
}
fn select(name: &str, label: &str, chosen: &str, options: &[(&str, &str)]) -> String {
    let mut s = format!(
        "<label class='field'><span>{}</span><select name='{}'>",
        esc(label),
        esc(name)
    );
    for (key, label) in options {
        s.push_str(&format!(
            "<option value='{}'{}>{}</option>",
            esc(key),
            if *key == chosen { " selected" } else { "" },
            esc(label)
        ));
    }
    s.push_str("</select></label>");
    s
}
fn form(csrf: &str, action: &str, id: i64, content: &str, label: &str) -> String {
    let checking = matches!(action, "account" | "create_account" | "edit_account");
    format!(
        "<form class='edit-form' method='post' action='/admin/action'{}>{}<div class='form-grid'>{}</div>{}<div class='form-actions'><button class='button primary' type='submit'>{}</button></div></form>",
        if checking {
            " data-mail-validation"
        } else {
            ""
        },
        hidden(csrf, action, id),
        content,
        if checking {
            "<p data-validation-status role='status' aria-live='polite' hidden>Đang kiểm tra thay đổi và lưu tài khoản, vui lòng chờ…</p>"
        } else {
            ""
        },
        esc(label)
    )
}
fn remove(csrf: &str, action: &str, id: i64, extra: &str) -> String {
    format!(
        "<details class='inline-details'><summary class='danger-link'>Xoá bản ghi</summary><form method='post' action='/admin/action'>{}{extra}{}<button class='button danger small' type='submit'>Xoá</button></form></details>",
        hidden(csrf, action, id),
        checkbox(
            "confirm",
            "Xác nhận xoá bản ghi và dữ liệu liên quan",
            false
        )
    )
}
fn secret(name: &str, label: &str, new: bool) -> String {
    input(
        name,
        label,
        "",
        if new {
            "type='password' autocomplete='new-password' required"
        } else {
            "type='password' autocomplete='new-password' placeholder='Để trống để giữ giá trị hiện tại'"
        },
    )
}
fn select_record(id: i64) -> String {
    format!(
        "<label class='checkbox-label'><input type='checkbox' form='bulk-form' name='pick_{id}' value='on' aria-label='Chọn bản ghi {id}'>#{id}</label>"
    )
}
fn bulk(csrf: &str, entity: &str, options: &[(&str, &str)]) -> String {
    format!(
        "<form class='bulk-form' id='bulk-form' method='post' action='/admin/action'>{}<input type='hidden' name='entity' value='{}'><label class='checkbox-label bulk-select'><input type='checkbox' data-select-all='bulk-form'>Chọn tất cả trên trang</label><span data-selected-count='bulk-form' role='status' aria-live='polite' aria-atomic='true'>Chưa chọn bản ghi</span>{}{}<button class='button secondary' type='submit'>Áp dụng cho bản ghi đã chọn</button></form>",
        hidden(csrf, "bulk", 0),
        esc(entity),
        select("operation", "Thao tác hàng loạt", "", options),
        checkbox("confirm", "Xác nhận thao tác đã chọn", false)
    )
}
fn pager(tab: &str, q: &HashMap<String, String>, offset: i64, total: i64) -> String {
    if q.keys()
        .all(|key| matches!(key.as_str(), "tab" | "offset" | "saved" | "error"))
    {
        return ui::pagination(tab, offset, total, 0);
    }
    let link = |at: i64| {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in q {
            if !matches!(k.as_str(), "offset" | "saved" | "error" | "tab") {
                query.append_pair(k, v);
            }
        }
        query
            .append_pair("tab", tab)
            .append_pair("offset", &at.to_string());
        esc(&format!("/admin?{}", query.finish()))
    };
    let prev = if offset > 0 {
        format!(
            "<a class='button secondary' href='{}'>Trang trước</a>",
            link((offset - 25).max(0))
        )
    } else {
        "<button class='button secondary' disabled>Trang trước</button>".into()
    };
    let next = if offset + 25 < total {
        format!(
            "<a class='button secondary' href='{}'>Trang tiếp</a>",
            link(offset + 25)
        )
    } else {
        "<button class='button secondary' disabled>Trang tiếp</button>".into()
    };
    format!(
        "<nav class='pagination' aria-label='Phân trang'><p>Hiển thị {}–{} / {total}</p><div>{prev}{next}</div></nav>",
        if total == 0 { 0 } else { offset + 1 },
        (offset + 25).min(total)
    )
}
fn filter(tab: &str, q: &HashMap<String, String>, extra: &str) -> String {
    format!(
        "<form class='filter-form filter-grid' method='get'><input type='hidden' name='tab' value='{}'>{}{extra}<div class='filter-actions'><button class='button secondary' type='submit'>Tìm và lọc</button><a class='text-link' href='/admin?tab={}'>Xoá bộ lọc</a></div></form>",
        esc(tab),
        input(
            "q",
            "Tìm kiếm",
            value(q, "q"),
            "type='search' placeholder='Tên, email hoặc mô tả…'"
        ),
        esc(tab)
    )
}
fn editor(title: &str, body: &str, id: &str) -> String {
    format!(
        "<details class='disclosure-panel record-editor' id='{}'><summary>{}</summary><div class='form-content'>{body}</div></details>",
        esc(id),
        esc(title)
    )
}

pub(super) async fn render(
    s: &WebState,
    csrf: &str,
    q: &HashMap<String, String>,
    tab: &str,
) -> Result<String> {
    let title = match tab {
        "bots" => "Bots Telegram",
        "users" => "Người dùng",
        "accounts" => "Tài khoản mail",
        "features" => "Tính năng",
        "permissions" => "Phân quyền",
        _ => "Cấu hình workspace",
    };
    let mut body = String::new();
    if q.contains_key("saved") {
        body.push_str(&ui::notice("Đã lưu thay đổi.", "success"));
    }
    if q.contains_key("error") {
        body.push_str(&ui::notice(
            q.get("validation_error")
                .map(String::as_str)
                .unwrap_or("Chưa lưu được. Kiểm tra dữ liệu, bản ghi trùng và xác nhận thao tác."),
            "error",
        ));
    }
    body.push_str(&match tab {
        "bots" => bots(s, csrf, q).await?,
        "users" => users(s, csrf, q).await?,
        "accounts" => accounts(s, csrf, q).await?,
        "features" => features(s, csrf, q).await?,
        "permissions" => permissions(s, csrf, q).await?,
        _ => settings(s, csrf, q).await?,
    });
    Ok(ui::shell(
        tab,
        title,
        "Quản lý thông tin, quyền truy cập và các thay đổi của workspace.",
        csrf,
        "",
        &body,
    ))
}

async fn bots(s: &WebState, csrf: &str, q: &HashMap<String, String>) -> Result<String> {
    let search = format!("%{}%", value(q, "q"));
    let active = value(q, "active");
    let total:i64=sqlx::query_scalar("SELECT count(*) FROM bots WHERE (name ILIKE $1 OR description ILIKE $1) AND ($2='' OR is_active::text=$2)").bind(&search).bind(active).fetch_one(&s.db.pool).await?;
    let offset = number(q, "offset")
        .max(0)
        .min(total.saturating_sub(1).max(0) / 25 * 25);
    let rows=sqlx::query("SELECT id,name,description,is_active,created_at FROM bots WHERE (name ILIKE $1 OR description ILIKE $1) AND ($2='' OR is_active::text=$2) ORDER BY id LIMIT 25 OFFSET $3").bind(&search).bind(active).bind(offset).fetch_all(&s.db.pool).await?;
    let mut b = filter(
        "bots",
        q,
        &select(
            "active",
            "Trạng thái",
            active,
            &[("", "Tất cả"), ("true", "Đang bật"), ("false", "Đã tắt")],
        ),
    );
    b.push_str(&bulk(
        csrf,
        "bots",
        &[
            ("activate", "Bật bot"),
            ("deactivate", "Tắt bot"),
            ("test", "Kiểm tra kết nối"),
            ("delete", "Xoá bot"),
        ],
    ));
    let feature_rows = sqlx::query("SELECT name FROM features ORDER BY name")
        .fetch_all(&s.db.pool)
        .await?;
    let choices: Vec<String> = feature_rows.iter().map(|r| r.get("name")).collect();
    let choices: Vec<(&str, &str)> = choices.iter().map(|x| (x.as_str(), x.as_str())).collect();
    for row in rows {
        let id: i64 = row.get("id");
        let active: bool = row.get("is_active");
        let mut content = input(
            "name",
            "Tên bot",
            &text(&row, "name"),
            "required maxlength='100'",
        );
        content.push_str(&secret("token", "Token mới", false));
        content.push_str(&area("description", "Mô tả", &text(&row, "description")));
        content.push_str(&checkbox("active", "Bật bot", active));
        content.push_str(&timestamp(&row, "created_at", "Ngày tạo"));
        let attached = sqlx::query(
            "SELECT feature_id,enabled FROM bot_features WHERE bot_id=$1 ORDER BY feature_id",
        )
        .bind(id)
        .fetch_all(&s.db.pool)
        .await?;
        let enabled = attached
            .iter()
            .find(|r| text(r, "feature_id") == "readmail")
            .map(|r| r.get::<bool, _>("enabled"))
            .unwrap_or(attached.is_empty());
        content.push_str(&checkbox("enabled", "Cho phép đọc mail", enabled));
        let mut card = format!(
            "<div class='panel-heading'>{}<strong>{}</strong>{}</div>{}",
            select_record(id),
            esc(&text(&row, "name")),
            ui::badge(
                if active { "Đang bật" } else { "Đã tắt" },
                if active { "green" } else { "gray" }
            ),
            editor(
                "Chỉnh sửa bot",
                &form(csrf, "bot", id, &content, "Lưu bot"),
                &format!("bot-{id}")
            )
        );
        card.push_str(&form(csrf, "test_bot", id, "", "Kiểm tra kết nối"));
        let mut links = String::new();
        for linked in attached {
            let name = text(&linked, "feature_id");
            links.push_str(&format!(
                "<div class='setting-row'><strong>{}</strong>{}{}</div>",
                esc(&name),
                ui::badge(
                    if linked.get::<bool, _>("enabled") {
                        "Bật"
                    } else {
                        "Tắt"
                    },
                    "gray"
                ),
                remove(
                    csrf,
                    "delete_bot_feature",
                    id,
                    &format!(
                        "<input type='hidden' name='feature' value='{}'>",
                        esc(&name)
                    )
                )
            ));
        }
        links.push_str(&form(
            csrf,
            "bot_feature",
            id,
            &format!(
                "{}{}",
                select("feature", "Tính năng", "", &choices),
                checkbox("enabled", "Bật tính năng", true)
            ),
            "Gắn / cập nhật tính năng",
        ));
        card.push_str(&editor(
            "Tính năng của bot",
            &links,
            &format!("bot-features-{id}"),
        ));
        card.push_str(&remove(csrf, "delete_bot", id, ""));
        b.push_str(&format!(
            "<article class='panel record-card'>{card}</article>"
        ));
    }
    b.push_str(&pager("bots", q, offset, total));
    let fields = format!(
        "{}{}{}{}{}",
        input("name", "Tên bot", "", "required maxlength='100'"),
        secret("token", "Token BotFather", true),
        area("description", "Mô tả", ""),
        checkbox("active", "Bật bot", true),
        checkbox("enabled", "Cho phép đọc mail", true)
    );
    b.push_str(&editor(
        "Thêm bot Telegram mới",
        &form(csrf, "bot", 0, &fields, "Thêm bot"),
        "add-bot",
    ));
    Ok(b)
}

async fn users(s: &WebState, csrf: &str, q: &HashMap<String, String>) -> Result<String> {
    let search = format!("%{}%", value(q, "q"));
    let banned = value(q, "banned");
    let admin = value(q, "admin");
    let user = number(q, "user").max(0);
    let total:i64=sqlx::query_scalar("SELECT count(*) FROM telegram_users WHERE (telegram_id::text ILIKE $1 OR COALESCE(username,'') ILIKE $1 OR COALESCE(first_name,'') ILIKE $1) AND ($2='' OR is_banned::text=$2) AND ($3='' OR is_admin::text=$3) AND ($4::bigint=0 OR id=$4)").bind(&search).bind(banned).bind(admin).bind(user).fetch_one(&s.db.pool).await?;
    let offset = number(q, "offset")
        .max(0)
        .min(total.saturating_sub(1).max(0) / 25 * 25);
    let rows=sqlx::query("SELECT u.*,COALESCE(p.allowed,TRUE) AS allowed,(SELECT count(*) FROM mail_accounts a WHERE a.user_id=u.id) AS accounts FROM telegram_users u LEFT JOIN user_permissions p ON p.user_id=u.id AND p.feature_id='readmail' WHERE (u.telegram_id::text ILIKE $1 OR COALESCE(u.username,'') ILIKE $1 OR COALESCE(u.first_name,'') ILIKE $1) AND ($2='' OR u.is_banned::text=$2) AND ($3='' OR u.is_admin::text=$3) AND ($4::bigint=0 OR u.id=$4) ORDER BY u.id LIMIT 25 OFFSET $5").bind(&search).bind(banned).bind(admin).bind(user).bind(offset).fetch_all(&s.db.pool).await?;
    let mut b = filter(
        "users",
        q,
        &format!(
            "{}{}{}",
            input(
                "user",
                "ID người dùng",
                value(q, "user"),
                "type='number' min='1'"
            ),
            select(
                "banned",
                "Truy cập",
                banned,
                &[
                    ("", "Tất cả"),
                    ("false", "Đang cho phép"),
                    ("true", "Đã chặn")
                ]
            ),
            select(
                "admin",
                "Vai trò",
                admin,
                &[
                    ("", "Tất cả"),
                    ("true", "Quản trị viên"),
                    ("false", "Người dùng")
                ]
            )
        ),
    );
    b.push_str(&bulk(
        csrf,
        "users",
        &[
            ("ban", "Chặn"),
            ("unban", "Bỏ chặn"),
            ("make_admin", "Cấp quyền quản trị"),
            ("remove_admin", "Bỏ quyền quản trị"),
            ("grant_all", "Cho phép mọi tính năng"),
            ("revoke_all", "Từ chối mọi tính năng"),
            ("delete", "Xoá người dùng"),
        ],
    ));
    for row in rows {
        let id: i64 = row.get("id");
        let tg: i64 = row.get("telegram_id");
        let count: i64 = row.get("accounts");
        let fields = format!(
            "{}{}{}{}{}{}",
            input(
                "telegram_id",
                "Telegram ID",
                &tg.to_string(),
                "type='number' required"
            ),
            input(
                "username",
                "Username",
                &text(&row, "username"),
                "maxlength='255'"
            ),
            input(
                "first_name",
                "Tên hiển thị",
                &text(&row, "first_name"),
                "maxlength='255'"
            ),
            checkbox("is_admin", "Quản trị viên", row.get("is_admin")),
            checkbox("banned", "Chặn truy cập", row.get("is_banned")),
            checkbox("allowed", "Cho phép đọc mail", row.get("allowed"))
        );
        let fields = format!(
            "{fields}{}{}",
            timestamp(&row, "created_at", "Ngày tạo"),
            timestamp(&row, "last_active", "Hoạt động gần nhất")
        );
        b.push_str(&format!("<article class='panel record-card'><div class='panel-heading'>{}<strong>{}</strong><a class='text-link' href='/admin?tab=accounts&amp;user={id}'>{count} tài khoản mail</a><a class='text-link' href='/admin?tab=permissions&amp;user={id}'>Quyền tính năng</a></div>{}{}</article>",select_record(id),esc(&format!("{} · Telegram {tg}",text(&row,"username"))),editor("Chỉnh sửa người dùng",&form(csrf,"user",id,&fields,"Lưu người dùng"),&format!("user-{id}")),remove(csrf,"delete_user",id,"")));
    }
    b.push_str(&pager("users", q, offset, total));
    let fields = format!(
        "{}{}{}{}{}{}",
        input("telegram_id", "Telegram ID", "", "type='number' required"),
        input("username", "Username", "", "maxlength='255'"),
        input("first_name", "Tên hiển thị", "", "maxlength='255'"),
        checkbox("is_admin", "Quản trị viên", false),
        checkbox("banned", "Chặn truy cập", false),
        checkbox("allowed", "Cho phép đọc mail", true)
    );
    b.push_str(&editor(
        "Thêm người dùng",
        &form(csrf, "user", 0, &fields, "Thêm người dùng"),
        "add-user",
    ));
    Ok(b)
}

async fn accounts(s: &WebState, csrf: &str, q: &HashMap<String, String>) -> Result<String> {
    let search = format!("%{}%", value(q, "q"));
    let user = number(q, "user").max(0);
    let tenant = value(q, "tenant");
    let total:i64=sqlx::query_scalar("SELECT count(*) FROM mail_accounts a JOIN telegram_users u ON u.id=a.user_id WHERE ($1::bigint=0 OR a.user_id=$1) AND ($2='' OR a.tenant_id=$2) AND (a.email ILIKE $3 OR a.note ILIKE $3 OR COALESCE(u.username,'') ILIKE $3 OR u.telegram_id::text ILIKE $3)").bind(user).bind(tenant).bind(&search).fetch_one(&s.db.pool).await?;
    let offset = number(q, "offset")
        .max(0)
        .min(total.saturating_sub(1).max(0) / 25 * 25);
    let rows=sqlx::query("SELECT a.id,a.user_id,a.email,a.client_id,a.tenant_id,a.note,a.added_at FROM mail_accounts a JOIN telegram_users u ON u.id=a.user_id WHERE ($1::bigint=0 OR a.user_id=$1) AND ($2='' OR a.tenant_id=$2) AND (a.email ILIKE $3 OR a.note ILIKE $3 OR COALESCE(u.username,'') ILIKE $3 OR u.telegram_id::text ILIKE $3) ORDER BY a.id LIMIT 25 OFFSET $4").bind(user).bind(tenant).bind(&search).bind(offset).fetch_all(&s.db.pool).await?;
    let mut b = filter(
        "accounts",
        q,
        &format!(
            "{}{}",
            input(
                "user",
                "ID người dùng",
                value(q, "user"),
                "type='number' min='1'"
            ),
            input("tenant", "Tenant ID", tenant, "")
        ),
    );
    b.push_str(&ui::notice("Tài khoản mới và thông tin đăng nhập thay đổi được kiểm tra truy cập hộp thư trước khi lưu. Hộp thư trống vẫn hợp lệ. Nếu kiểm tra thất bại, dữ liệu hiện tại được giữ nguyên; chỉ sửa ghi chú hoặc chủ sở hữu không cần kiểm tra lại.", "info"));
    b.push_str(&bulk(csrf, "accounts", &[("delete", "Xoá tài khoản")]));
    for row in rows {
        let id: i64 = row.get("id");
        let uid: i64 = row.get("user_id");
        let fields = format!(
            "{}{}{}{}{}{}{}{}",
            input(
                "user",
                "ID người dùng",
                &uid.to_string(),
                "type='number' min='1' required"
            ),
            input(
                "email",
                "Email",
                &text(&row, "email"),
                "type='email' required maxlength='320'"
            ),
            secret("refresh_token", "Refresh token mới", false),
            input(
                "client_id",
                "Client ID",
                &text(&row, "client_id"),
                "required maxlength='255'"
            ),
            input(
                "tenant_id",
                "Tenant ID",
                &text(&row, "tenant_id"),
                "maxlength='255'"
            ),
            area("note", "Ghi chú", &text(&row, "note")),
            area("raw_input", "Dòng nhập gốc mới (trống: giữ nguyên)", ""),
            checkbox("clear_raw", "Xoá dòng nhập gốc", false)
        );
        let fields = format!(
            "{fields}{}",
            timestamp(&row, "added_at", "Ngày thêm tài khoản")
        );
        b.push_str(&format!("<article class='panel record-card'><div class='panel-heading'>{}<strong class='account-email'>{}</strong><a class='text-link' href='/admin?tab=users&amp;user={}'>Người dùng #{uid}</a></div><p class='account-note'>{}</p>{}{}</article>",select_record(id),esc(&text(&row,"email")),uid,esc(&text(&row,"note")),editor("Chỉnh sửa tài khoản",&form(csrf,"edit_account",id,&fields,"Kiểm tra và lưu thay đổi"),&format!("account-{id}")),remove(csrf,"delete_account",id,&format!("<input type='hidden' name='user' value='{uid}'>"))));
    }
    b.push_str(&pager("accounts", q, offset, total));
    let fields = format!(
        "{}{}{}{}{}{}{}",
        input(
            "user",
            "ID người dùng",
            if user > 0 { value(q, "user") } else { "" },
            "type='number' min='1' required"
        ),
        input(
            "email",
            "Email",
            "",
            "type='email' required maxlength='320'"
        ),
        secret("refresh_token", "Refresh token", true),
        input("client_id", "Client ID", "", "required maxlength='255'"),
        input("tenant_id", "Tenant ID", "consumers", "maxlength='255'"),
        area("note", "Ghi chú", ""),
        area("raw_input", "Dòng nhập gốc (tuỳ chọn)", "")
    );
    b.push_str(&editor(
        "Thêm tài khoản mail mới",
        &form(
            csrf,
            "create_account",
            0,
            &fields,
            "Kiểm tra và thêm tài khoản",
        ),
        "add-account",
    ));
    b.push_str(&editor("Cập nhật thông tin theo email",&format!("<p>Sau khi kiểm tra thành công, tác vụ này cập nhật mọi bản ghi có cùng email của người dùng, giữ ID và ghi chú. Để sửa riêng một bản ghi, dùng Chỉnh sửa tài khoản ở trên.</p>{}",form(csrf,"account",0,&fields,"Kiểm tra và cập nhật theo email")),"upsert-account"));
    Ok(b)
}

async fn features(s: &WebState, csrf: &str, q: &HashMap<String, String>) -> Result<String> {
    let search = format!("%{}%", value(q, "q"));
    let enabled = value(q, "enabled");
    let total:i64=sqlx::query_scalar("SELECT count(*) FROM features WHERE (name ILIKE $1 OR description ILIKE $1) AND ($2='' OR enabled::text=$2)").bind(&search).bind(enabled).fetch_one(&s.db.pool).await?;
    let offset = number(q, "offset")
        .max(0)
        .min(total.saturating_sub(1).max(0) / 25 * 25);
    let rows=sqlx::query("SELECT f.name,f.description,f.enabled,(SELECT count(*) FROM bot_features b WHERE b.feature_id=f.name) AS bots,(SELECT count(*) FROM user_permissions p WHERE p.feature_id=f.name AND p.allowed) AS users FROM features f WHERE (name ILIKE $1 OR description ILIKE $1) AND ($2='' OR enabled::text=$2) ORDER BY name LIMIT 25 OFFSET $3").bind(&search).bind(enabled).bind(offset).fetch_all(&s.db.pool).await?;
    let mut b = filter(
        "features",
        q,
        &select(
            "enabled",
            "Trạng thái",
            enabled,
            &[("", "Tất cả"), ("true", "Đang bật"), ("false", "Đã tắt")],
        ),
    );
    b.push_str(&bulk(
        csrf,
        "features",
        &[
            ("enable", "Bật tính năng"),
            ("disable", "Tắt tính năng"),
            ("delete", "Xoá tính năng"),
        ],
    ));
    for row in &rows {
        let name = text(row, "name");
        let enabled: bool = row.get("enabled");
        let fields = format!(
            "<input type='hidden' name='original' value='{}'>{}{}{}",
            esc(&name),
            input("name", "Tên tính năng", &name, "required maxlength='100'"),
            area("description", "Mô tả", &text(row, "description")),
            checkbox("enabled", "Bật toàn hệ thống", enabled)
        );
        b.push_str(&format!("<article class='panel record-card'><div class='panel-heading'><label class='checkbox-label'><input type='checkbox' form='bulk-form' name='pick_{}'>{}</label><span>{} bot · {} quyền được cấp</span>{}</div>{}{}</article>",esc(&name),esc(&name),row.get::<i64,_>("bots"),row.get::<i64,_>("users"),ui::badge(if enabled{"Bật"}else{"Tắt"},"gray"),form(csrf,"feature_save",0,&fields,"Lưu tính năng"),remove(csrf,"delete_feature",0,&format!("<input type='hidden' name='name' value='{}'>",esc(&name)))));
    }
    b.push_str(&pager("features", q, offset, total));
    b.push_str(&editor(
        "Thêm tính năng",
        &form(
            csrf,
            "feature_save",
            0,
            &format!(
                "{}{}{}",
                input("name", "Tên tính năng", "", "required maxlength='100'"),
                area("description", "Mô tả", ""),
                checkbox("enabled", "Bật tính năng", true)
            ),
            "Thêm tính năng",
        ),
        "add-feature",
    ));
    b.push_str(&ui::notice("Tính năng readmail có bộ xử lý Telegram. Tạo tên mới để quản lý cấu hình không tự tạo thêm lệnh bot.","info"));
    Ok(b)
}

async fn permissions(s: &WebState, csrf: &str, q: &HashMap<String, String>) -> Result<String> {
    let search = format!("%{}%", value(q, "q"));
    let user = number(q, "user").max(0);
    let feature = value(q, "feature");
    let allowed = value(q, "allowed");
    let total:i64=sqlx::query_scalar("SELECT count(*) FROM user_permissions p JOIN telegram_users u ON u.id=p.user_id WHERE ($1::bigint=0 OR p.user_id=$1) AND ($2='' OR p.feature_id=$2) AND ($3='' OR p.allowed::text=$3) AND (COALESCE(u.username,'') ILIKE $4 OR u.telegram_id::text ILIKE $4 OR p.feature_id ILIKE $4)").bind(user).bind(feature).bind(allowed).bind(&search).fetch_one(&s.db.pool).await?;
    let offset = number(q, "offset")
        .max(0)
        .min(total.saturating_sub(1).max(0) / 25 * 25);
    let rows=sqlx::query("SELECT p.id,p.user_id,p.feature_id,p.allowed,u.telegram_id,u.username FROM user_permissions p JOIN telegram_users u ON u.id=p.user_id WHERE ($1::bigint=0 OR p.user_id=$1) AND ($2='' OR p.feature_id=$2) AND ($3='' OR p.allowed::text=$3) AND (COALESCE(u.username,'') ILIKE $4 OR u.telegram_id::text ILIKE $4 OR p.feature_id ILIKE $4) ORDER BY p.id LIMIT 25 OFFSET $5").bind(user).bind(feature).bind(allowed).bind(&search).bind(offset).fetch_all(&s.db.pool).await?;
    let all: Vec<String> = sqlx::query_scalar("SELECT name FROM features ORDER BY name")
        .fetch_all(&s.db.pool)
        .await?;
    let choices: Vec<(&str, &str)> = all.iter().map(|x| (x.as_str(), x.as_str())).collect();
    let mut b = filter(
        "permissions",
        q,
        &format!(
            "{}{}{}",
            input(
                "user",
                "ID người dùng",
                value(q, "user"),
                "type='number' min='1'"
            ),
            input("feature", "Tính năng", feature, ""),
            select(
                "allowed",
                "Quyền",
                allowed,
                &[("", "Tất cả"), ("true", "Cho phép"), ("false", "Từ chối")]
            )
        ),
    );
    b.push_str(&bulk(
        csrf,
        "permissions",
        &[
            ("allow", "Cho phép"),
            ("deny", "Từ chối"),
            ("delete", "Xoá quyền riêng (về mặc định)"),
        ],
    ));
    for row in &rows {
        let id: i64 = row.get("id");
        let uid: i64 = row.get("user_id");
        let fields = format!(
            "{}{}{}",
            input(
                "user",
                "ID người dùng",
                &uid.to_string(),
                "type='number' min='1' required"
            ),
            select("feature", "Tính năng", &text(row, "feature_id"), &choices),
            checkbox("allowed", "Cho phép", row.get("allowed"))
        );
        b.push_str(&format!("<article class='panel record-card'><div class='panel-heading'>{}<strong>Telegram {} · {}</strong></div>{}{}</article>",select_record(id),row.get::<i64,_>("telegram_id"),esc(&text(row,"username")),form(csrf,"permission",id,&fields,"Lưu quyền"),remove(csrf,"delete_permission",id,"")));
    }
    b.push_str(&pager("permissions", q, offset, total));
    let fields = format!(
        "{}{}{}",
        input(
            "user",
            "ID người dùng",
            value(q, "user"),
            "type='number' min='1' required"
        ),
        select("feature", "Tính năng", feature, &choices),
        checkbox("allowed", "Cho phép", true)
    );
    b.push_str(&editor(
        "Thêm / cập nhật quyền",
        &form(csrf, "permission", 0, &fields, "Lưu quyền"),
        "add-permission",
    ));
    // The matrix is paginated by users, preserving the v1 default-allow behavior.
    let matrix_offset = number(q, "matrix_offset").max(0);
    let matrix_users=sqlx::query("SELECT id,telegram_id,username FROM telegram_users WHERE NOT is_banned AND ($1::bigint=0 OR id=$1) ORDER BY id LIMIT 26 OFFSET $2").bind(user).bind(matrix_offset).fetch_all(&s.db.pool).await?;
    let mut matrix = String::from(
        "<p>Không có quyền riêng: mặc định cho phép. Người dùng bị chặn không xuất hiện trong ma trận.</p><div class='management-table'><table class='data-table'><thead><tr><th>Người dùng</th>",
    );
    for name in &all {
        matrix.push_str(&format!("<th>{}</th>", esc(name)));
    }
    matrix.push_str("</tr></thead><tbody>");
    for row in matrix_users.iter().take(25) {
        let uid: i64 = row.get("id");
        let existing: Vec<(String, bool)> =
            sqlx::query_as("SELECT feature_id,allowed FROM user_permissions WHERE user_id=$1")
                .bind(uid)
                .fetch_all(&s.db.pool)
                .await?;
        matrix.push_str(&format!(
            "<tr><th><input type='hidden' name='row_{uid}' value='on'>#{} · {}</th>",
            uid,
            esc(&text(row, "username"))
        ));
        for name in &all {
            let on = existing
                .iter()
                .find(|(f, _)| f == name)
                .map(|(_, v)| *v)
                .unwrap_or(true);
            matrix.push_str(&format!(
                "<td>{}</td>",
                checkbox(
                    &format!("permission_{uid}_{name}"),
                    &format!("{uid}: {name}"),
                    on
                )
            ));
        }
        matrix.push_str("</tr>");
    }
    matrix.push_str("</tbody></table></div>");
    let mut matrix_body = form(
        csrf,
        "permission_matrix",
        0,
        &matrix,
        "Lưu ma trận trang này",
    );
    if matrix_offset > 0 {
        matrix_body.push_str(&format!("<a class='button secondary' href='/admin?tab=permissions&amp;user={user}&amp;matrix_offset={}#permission-matrix'>Nhóm trước</a>",(matrix_offset-25).max(0)));
    }
    if matrix_users.len() > 25 {
        matrix_body.push_str(&format!("<a class='button secondary' href='/admin?tab=permissions&amp;user={user}&amp;matrix_offset={}#permission-matrix'>Nhóm tiếp</a>",matrix_offset+25));
    }
    b.push_str(&editor(
        "Ma trận quyền người dùng",
        &matrix_body,
        "permission-matrix",
    ));
    Ok(b)
}

async fn settings(s: &WebState, csrf: &str, q: &HashMap<String, String>) -> Result<String> {
    let search = format!("%{}%", value(q, "q"));
    let category = value(q, "category");
    let secret_filter = value(q, "secret");
    let total:i64=sqlx::query_scalar("SELECT count(*) FROM bot_settings WHERE (key ILIKE $1 OR description ILIKE $1) AND ($2='' OR category=$2) AND ($3='' OR is_secret::text=$3)").bind(&search).bind(category).bind(secret_filter).fetch_one(&s.db.pool).await?;
    let offset = number(q, "offset")
        .max(0)
        .min(total.saturating_sub(1).max(0) / 25 * 25);
    let rows=sqlx::query("SELECT key,CASE WHEN is_secret THEN '' ELSE value END AS value,category,description,is_secret FROM bot_settings WHERE (key ILIKE $1 OR description ILIKE $1) AND ($2='' OR category=$2) AND ($3='' OR is_secret::text=$3) ORDER BY category,key LIMIT 25 OFFSET $4").bind(&search).bind(category).bind(secret_filter).bind(offset).fetch_all(&s.db.pool).await?;
    let mut b = filter(
        "settings",
        q,
        &format!(
            "{}{}",
            select(
                "category",
                "Nhóm",
                category,
                &[("", "Tất cả"), ("general", "Chung"), ("mail", "Mail")]
            ),
            select(
                "secret",
                "Bảo mật",
                secret_filter,
                &[
                    ("", "Tất cả"),
                    ("true", "Giá trị bí mật"),
                    ("false", "Thông thường")
                ]
            )
        ),
    );
    b.push_str(&ui::notice("Giới hạn đọc mail và xác thực được cập nhật trong khoảng 30 giây; khi giảm giới hạn, các lượt đọc đang chạy được hoàn tất. Địa chỉ web trong database được ưu tiên hơn biến môi trường.","info"));
    for row in &rows {
        let key = text(row, "key");
        let secret_value: bool = row.get("is_secret");
        let description = text(row, "description");
        let description = match (key.as_str(), description.as_str()) {
            ("MAX_MAIL_WORKERS", "Số tác vụ mail đồng thời (khởi động lại để áp dụng)") => {
                "Số tác vụ mail đồng thời (cập nhật tự động khoảng 30 giây)"
            }
            (
                "TOKEN_EXCHANGE_CONCURRENCY",
                "Số yêu cầu đổi token đồng thời (khởi động lại để áp dụng)",
            ) => "Số yêu cầu đổi token đồng thời (cập nhật tự động khoảng 30 giây)",
            _ => description.as_str(),
        };
        let mut fields = format!(
            "<input type='hidden' name='original' value='{}'>{}{}{}{}",
            esc(&key),
            input("key", "Tên cấu hình", &key, "required maxlength='100'"),
            select(
                "category",
                "Nhóm",
                &text(row, "category"),
                &[("general", "Chung"), ("mail", "Mail")]
            ),
            area("description", "Mô tả", description),
            checkbox("is_secret", "Giá trị bí mật", secret_value)
        );
        fields.push_str(&if secret_value {
            format!(
                "{}{}",
                secret("value", "Giá trị mới", false),
                checkbox("clear_value", "Xoá giá trị hiện tại", false)
            )
        } else {
            area("value", "Giá trị", &text(row, "value"))
        });
        b.push_str(&format!("<article class='panel record-card'><div class='panel-heading'><strong>{}</strong>{}</div>{}{}</article>",esc(&key),if secret_value{ui::badge("Đã ẩn giá trị","gray")}else{String::new()},form(csrf,"setting_save",0,&fields,"Lưu cấu hình"),remove(csrf,"delete_setting",0,&format!("<input type='hidden' name='key' value='{}'>",esc(&key)))));
    }
    b.push_str(&pager("settings", q, offset, total));
    let fields = format!(
        "{}{}{}{}{}",
        input("key", "Tên cấu hình", "", "required maxlength='100'"),
        select(
            "category",
            "Nhóm",
            "general",
            &[("general", "Chung"), ("mail", "Mail")]
        ),
        area("description", "Mô tả", ""),
        area("value", "Giá trị", ""),
        checkbox("is_secret", "Giá trị bí mật", false)
    );
    b.push_str(&editor(
        "Thêm cấu hình",
        &form(csrf, "setting_save", 0, &fields, "Thêm cấu hình"),
        "add-setting",
    ));
    Ok(b)
}

pub(super) fn return_tab(f: &HashMap<String, String>) -> &'static str {
    match value(f, "action") {
        "user" | "delete_user" => "users",
        "account" | "create_account" | "edit_account" | "delete_account" | "note" => "accounts",
        "feature_save" | "delete_feature" => "features",
        "permission" | "permission_matrix" | "delete_permission" => "permissions",
        "setting" | "setting_save" | "delete_setting" | "feature" => "settings",
        "bulk" => match value(f, "entity") {
            "users" => "users",
            "accounts" => "accounts",
            "features" => "features",
            "permissions" => "permissions",
            _ => "bots",
        },
        _ => "bots",
    }
}

fn valid_name(name: &str, max: usize) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.chars().count() <= max,
        "Tên không hợp lệ"
    );
    Ok(())
}
fn valid_account(f: &HashMap<String, String>, new: bool) -> Result<()> {
    let email = value(f, "email");
    ensure!(
        email.contains('@') && email.len() <= 320,
        "Email không hợp lệ"
    );
    valid_name(value(f, "client_id"), 255)?;
    ensure!(value(f, "tenant_id").len() <= 255, "Tenant ID quá dài");
    ensure!(
        !new || !value(f, "refresh_token").is_empty(),
        "Thiếu refresh token"
    );
    Ok(())
}
fn submitted_account(f: &HashMap<String, String>) -> NewAccount {
    let v = |key| value(f, key);
    NewAccount {
        email: v("email").into(),
        refresh_token: v("refresh_token").into(),
        client_id: v("client_id").into(),
        tenant_id: v("tenant_id").into(),
        raw_input: if v("raw_input").is_empty() {
            format!(
                "{}||{}|{}|{}",
                v("email"),
                v("refresh_token"),
                v("client_id"),
                v("tenant_id")
            )
        } else {
            v("raw_input").into()
        },
    }
}
fn valid_setting(key: &str, val: &str) -> Result<()> {
    valid_name(key, 100)?;
    match key {
        "MAX_MAIL_WORKERS" => ensure!((4..=100).contains(&val.parse::<usize>()?), "4–100"),
        "TOKEN_EXCHANGE_CONCURRENCY" => ensure!((1..=50).contains(&val.parse::<usize>()?), "1–50"),
        "BOT_CHECK_INTERVAL" => ensure!((3..=3600).contains(&val.parse::<usize>()?), "3–3600"),
        "PUBLIC_BASE_URL" if !val.trim().is_empty() => {
            let url = url::Url::parse(val.trim())?;
            let local = match url.host() {
                Some(url::Host::Domain("localhost")) => true,
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            ensure!(
                (url.scheme() == "https" || (url.scheme() == "http" && local))
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none(),
                "Cần HTTPS hoặc HTTP localhost"
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) async fn perform(s: &WebState, f: &HashMap<String, String>) -> Result<Option<String>> {
    // Normalize only credential fields before length checks, comparison and IO.
    // Keep user prose and the original exported combo exactly as submitted.
    let mut normalized;
    let f = if matches!(
        value(f, "action"),
        "account" | "create_account" | "edit_account"
    ) {
        normalized = f.clone();
        if value(f, "action") != "edit_account" && value(f, "raw_input").is_empty() {
            normalized.insert("raw_input".into(), submitted_account(f).raw_input);
        }
        for field in ["email", "refresh_token", "client_id", "tenant_id"] {
            if let Some(text) = f.get(field) {
                normalized.insert(
                    field.into(),
                    normalize_credential_text(text).trim().to_owned(),
                );
            }
        }
        &normalized
    } else {
        f
    };
    let v = |key| value(f, key);
    let id = number(f, "id");
    match v("action") {
        "bot" => {
            valid_name(v("name"), 100)?;
            ensure!(
                v("token").is_empty()
                    || (v("token").contains(':')
                        && v("token").len() <= 200
                        && !v("token").contains('/')),
                "Token bot không hợp lệ"
            );
            let mut tx = s.db.pool.begin().await?;
            let bid = if id == 0 {
                ensure!(!v("token").is_empty(), "Thiếu token");
                sqlx::query_scalar("INSERT INTO bots(name,token,description,is_active,created_at) VALUES($1,$2,$3,$4,now()) RETURNING id").bind(v("name")).bind(v("token")).bind(v("description")).bind(f.contains_key("active")).fetch_one(&mut *tx).await?
            } else {
                ensure!(sqlx::query("UPDATE bots SET name=$2,token=CASE WHEN $3='' THEN token ELSE $3 END,description=CASE WHEN $5 THEN $6 ELSE description END,is_active=$4 WHERE id=$1").bind(id).bind(v("name")).bind(v("token")).bind(f.contains_key("active")).bind(f.contains_key("description")).bind(v("description")).execute(&mut *tx).await?.rows_affected()==1,"Không tìm thấy bot");
                id
            };
            sqlx::query("INSERT INTO bot_features(bot_id,feature_id,enabled) SELECT $1,name,$2 FROM features WHERE name='readmail' ON CONFLICT(bot_id,feature_id) DO UPDATE SET enabled=EXCLUDED.enabled").bind(bid).bind(f.contains_key("enabled")).execute(&mut *tx).await?;
            tx.commit().await?;
        }
        "test_bot" => return Ok(Some(test_bots(s, &[id]).await?)),
        "bot_feature" => {
            sqlx::query("INSERT INTO bot_features(bot_id,feature_id,enabled) VALUES($1,$2,$3) ON CONFLICT(bot_id,feature_id) DO UPDATE SET enabled=EXCLUDED.enabled").bind(id).bind(v("feature")).bind(f.contains_key("enabled")).execute(&s.db.pool).await?;
        }
        "delete_bot_feature" => {
            ensure!(f.contains_key("confirm"), "Cần xác nhận");
            sqlx::query("DELETE FROM bot_features WHERE bot_id=$1 AND feature_id=$2")
                .bind(id)
                .bind(v("feature"))
                .execute(&s.db.pool)
                .await?;
        }
        "delete_bot" | "delete_user" | "delete_account" | "delete_permission" => {
            ensure!(f.contains_key("confirm"), "Cần xác nhận");
            if v("action") == "delete_account" {
                ensure!(
                    s.db.delete_account(number(f, "user"), id).await?,
                    "Không tìm thấy tài khoản"
                );
            } else {
                delete_ids(
                    s,
                    match v("action") {
                        "delete_bot" => "bots",
                        "delete_user" => "users",
                        _ => "permissions",
                    },
                    &[id],
                )
                .await?;
            }
        }
        "user" => {
            ensure!(
                v("username").chars().count() <= 255 && v("first_name").chars().count() <= 255,
                "Tên quá dài"
            );
            let mut tx = s.db.pool.begin().await?;
            let uid = if id == 0 {
                let tg = v("telegram_id").parse::<i64>()?;
                sqlx::query_scalar("INSERT INTO telegram_users(telegram_id,username,first_name,is_admin,is_banned,created_at,last_active) VALUES($1,NULLIF($2,''),NULLIF($3,''),$4,$5,now(),now()) RETURNING id").bind(tg).bind(v("username")).bind(v("first_name")).bind(f.contains_key("is_admin")).bind(f.contains_key("banned")).fetch_one(&mut *tx).await?
            } else {
                if f.contains_key("telegram_id") {
                    let tg = v("telegram_id").parse::<i64>()?;
                    ensure!(sqlx::query("UPDATE telegram_users SET telegram_id=$2,username=NULLIF($3,''),first_name=NULLIF($4,''),is_admin=$5,is_banned=$6 WHERE id=$1").bind(id).bind(tg).bind(v("username")).bind(v("first_name")).bind(f.contains_key("is_admin")).bind(f.contains_key("banned")).execute(&mut *tx).await?.rows_affected()==1,"Không tìm thấy người dùng");
                } else {
                    ensure!(
                        sqlx::query("UPDATE telegram_users SET is_banned=$2 WHERE id=$1")
                            .bind(id)
                            .bind(f.contains_key("banned"))
                            .execute(&mut *tx)
                            .await?
                            .rows_affected()
                            == 1,
                        "Không tìm thấy người dùng"
                    );
                }
                id
            };
            sqlx::query("INSERT INTO user_permissions(user_id,feature_id,allowed) SELECT $1,name,$2 FROM features WHERE name='readmail' ON CONFLICT(user_id,feature_id) DO UPDATE SET allowed=EXCLUDED.allowed").bind(uid).bind(f.contains_key("allowed")).execute(&mut *tx).await?;
            tx.commit().await?;
        }
        "note" => s.db.set_note(number(f, "user"), id, v("note")).await?,
        "account" => {
            valid_account(f, true)?;
            let account = s.mail.validate_account(&submitted_account(f)).await?;
            s.db.import_accounts(number(f, "user"), &[account]).await?;
        }
        "create_account" => {
            valid_account(f, true)?;
            let account = s.mail.validate_account(&submitted_account(f)).await?;
            sqlx::query("INSERT INTO mail_accounts(user_id,email,refresh_token,client_id,tenant_id,raw_input,note,added_at) VALUES($1,$2,$3,$4,$5,$6,$7,now())").bind(number(f,"user")).bind(&account.email).bind(&account.refresh_token).bind(&account.client_id).bind(&account.tenant_id).bind(&account.raw_input).bind(v("note")).execute(&s.db.pool).await?;
        }
        "edit_account" => {
            valid_account(f, false)?;
            let old:crate::db::MailAccount=sqlx::query_as("SELECT id,user_id,email,refresh_token,client_id,tenant_id,raw_input,note FROM mail_accounts WHERE id=$1").bind(id).fetch_one(&s.db.pool).await?;
            let canonical_old = normalize_new_account(&NewAccount {
                email: old.email.clone(),
                refresh_token: old.refresh_token.clone(),
                client_id: old.client_id.clone(),
                tenant_id: old.tenant_id.clone(),
                raw_input: old.raw_input.clone(),
            });
            let proposed = NewAccount {
                email: v("email").into(),
                refresh_token: if v("refresh_token").is_empty() {
                    canonical_old.refresh_token.clone()
                } else {
                    v("refresh_token").into()
                },
                client_id: v("client_id").into(),
                tenant_id: v("tenant_id").into(),
                raw_input: if f.contains_key("clear_raw") {
                    String::new()
                } else if v("raw_input").is_empty() {
                    old.raw_input.clone()
                } else {
                    v("raw_input").into()
                },
            };
            let credential_changed = proposed.email != canonical_old.email
                || proposed.refresh_token != canonical_old.refresh_token
                || proposed.client_id != canonical_old.client_id
                || proposed.tenant_id != canonical_old.tenant_id;
            let account = if credential_changed {
                s.mail.validate_account(&proposed).await?
            } else {
                proposed
            };
            // Validation can take time. Never overwrite credentials changed meanwhile
            // by another admin or a live token refresh. Metadata-only edits retain
            // the current database credentials, including concurrent token rotation.
            let changed = sqlx::query("UPDATE mail_accounts SET user_id=$2,email=CASE WHEN $10 THEN $3 ELSE email END,refresh_token=CASE WHEN $10 THEN $4 ELSE refresh_token END,client_id=CASE WHEN $10 THEN $5 ELSE client_id END,tenant_id=CASE WHEN $10 THEN $6 ELSE tenant_id END,note=$7,raw_input=CASE WHEN $9 THEN '' WHEN $8='' THEN raw_input ELSE $8 END WHERE id=$1 AND (NOT $10 OR (email=$11 AND refresh_token=$12 AND client_id=$13 AND tenant_id=$14))")
                .bind(id).bind(number(f,"user")).bind(&account.email).bind(&account.refresh_token).bind(&account.client_id).bind(&account.tenant_id).bind(v("note")).bind(v("raw_input")).bind(f.contains_key("clear_raw")).bind(credential_changed).bind(&old.email).bind(&old.refresh_token).bind(&old.client_id).bind(&old.tenant_id).execute(&s.db.pool).await?.rows_affected();
            ensure!(
                changed == 1,
                "Tài khoản đã thay đổi trong lúc kiểm tra; vui lòng tải lại và thử lại"
            );
            if credential_changed {
                s.mail.invalidate(&old.credentials()).await;
            }
        }
        "feature" => {
            sqlx::query("UPDATE features SET enabled=$1 WHERE name='readmail'")
                .bind(f.contains_key("enabled"))
                .execute(&s.db.pool)
                .await?;
        }
        "feature_save" => {
            valid_name(v("name"), 100)?;
            let original = v("original");
            let mut tx = s.db.pool.begin().await?;
            if original.is_empty() {
                sqlx::query("INSERT INTO features(name,description,enabled) VALUES($1,$2,$3)")
                    .bind(v("name"))
                    .bind(v("description"))
                    .bind(f.contains_key("enabled"))
                    .execute(&mut *tx)
                    .await?;
            } else if original == v("name") {
                ensure!(
                    sqlx::query("UPDATE features SET description=$2,enabled=$3 WHERE name=$1")
                        .bind(original)
                        .bind(v("description"))
                        .bind(f.contains_key("enabled"))
                        .execute(&mut *tx)
                        .await?
                        .rows_affected()
                        == 1,
                    "Tính năng không tồn tại"
                );
            } else {
                ensure!(
                    sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM features WHERE name=$1)"
                    )
                    .bind(original)
                    .fetch_one(&mut *tx)
                    .await?,
                    "Tính năng không tồn tại"
                );
                sqlx::query("INSERT INTO features(name,description,enabled) VALUES($1,$2,$3)")
                    .bind(v("name"))
                    .bind(v("description"))
                    .bind(f.contains_key("enabled"))
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE bot_features SET feature_id=$2 WHERE feature_id=$1")
                    .bind(original)
                    .bind(v("name"))
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("UPDATE user_permissions SET feature_id=$2 WHERE feature_id=$1")
                    .bind(original)
                    .bind(v("name"))
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM features WHERE name=$1")
                    .bind(original)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        }
        "delete_feature" => {
            ensure!(f.contains_key("confirm"), "Cần xác nhận");
            delete_features(s, &[v("name").to_owned()]).await?;
        }
        "permission" => {
            if id == 0 {
                sqlx::query("INSERT INTO user_permissions(user_id,feature_id,allowed) VALUES($1,$2,$3) ON CONFLICT(user_id,feature_id) DO UPDATE SET allowed=EXCLUDED.allowed").bind(number(f,"user")).bind(v("feature")).bind(f.contains_key("allowed")).execute(&s.db.pool).await?;
            } else {
                ensure!(sqlx::query("UPDATE user_permissions SET user_id=$2,feature_id=$3,allowed=$4 WHERE id=$1").bind(id).bind(number(f,"user")).bind(v("feature")).bind(f.contains_key("allowed")).execute(&s.db.pool).await?.rows_affected()==1,"Quyền không tồn tại");
            }
        }
        "permission_matrix" => {
            let ids: Vec<i64> = f
                .keys()
                .filter_map(|k| k.strip_prefix("row_")?.parse().ok())
                .collect();
            ensure!(ids.len() <= 25, "Tối đa 25 người dùng mỗi trang");
            let names: Vec<String> = sqlx::query_scalar("SELECT name FROM features ORDER BY name")
                .fetch_all(&s.db.pool)
                .await?;
            let mut users = Vec::new();
            let mut features = Vec::new();
            let mut allowed = Vec::new();
            for uid in ids {
                for name in &names {
                    users.push(uid);
                    features.push(name.as_str());
                    allowed.push(f.contains_key(&format!("permission_{uid}_{name}")));
                }
            }
            sqlx::query("INSERT INTO user_permissions(user_id,feature_id,allowed) SELECT u.id,x.feature,x.allowed FROM unnest($1::bigint[],$2::text[],$3::boolean[]) AS x(uid,feature,allowed) JOIN telegram_users u ON u.id=x.uid WHERE NOT u.is_banned ON CONFLICT(user_id,feature_id) DO UPDATE SET allowed=EXCLUDED.allowed").bind(users).bind(features).bind(allowed).execute(&s.db.pool).await?;
        }
        "setting" => {
            valid_setting(v("key"), v("value"))?;
            ensure!(
                sqlx::query("UPDATE bot_settings SET value=$2 WHERE key=$1")
                    .bind(v("key"))
                    .bind(v("value"))
                    .execute(&s.db.pool)
                    .await?
                    .rows_affected()
                    == 1,
                "Cấu hình không tồn tại"
            );
        }
        "setting_save" => {
            valid_name(v("key"), 100)?;
            ensure!(
                matches!(v("category"), "general" | "mail"),
                "Nhóm cấu hình không hợp lệ"
            );
            let original = v("original");
            let mut val = v("value").to_owned();
            if !original.is_empty() && !f.contains_key("clear_value") && val.is_empty() {
                let old: Option<(String, bool)> =
                    sqlx::query_as("SELECT value,is_secret FROM bot_settings WHERE key=$1")
                        .bind(original)
                        .fetch_optional(&s.db.pool)
                        .await?;
                if let Some((previous, true)) = old {
                    val = previous;
                }
            }
            if f.contains_key("clear_value") {
                val.clear();
            }
            valid_setting(v("key"), &val)?;
            if original.is_empty() {
                sqlx::query("INSERT INTO bot_settings(key,value,category,description,is_secret) VALUES($1,$2,$3,$4,$5)").bind(v("key")).bind(val).bind(v("category")).bind(v("description")).bind(f.contains_key("is_secret")).execute(&s.db.pool).await?;
            } else {
                ensure!(sqlx::query("UPDATE bot_settings SET key=$2,value=$3,category=$4,description=$5,is_secret=$6 WHERE key=$1").bind(original).bind(v("key")).bind(val).bind(v("category")).bind(v("description")).bind(f.contains_key("is_secret")).execute(&s.db.pool).await?.rows_affected()==1,"Cấu hình không tồn tại");
            }
        }
        "delete_setting" => {
            ensure!(f.contains_key("confirm"), "Cần xác nhận");
            sqlx::query("DELETE FROM bot_settings WHERE key=$1")
                .bind(v("key"))
                .execute(&s.db.pool)
                .await?;
        }
        "bulk" => return bulk_action(s, f).await,
        _ => anyhow::bail!("Hành động không hợp lệ"),
    }
    Ok(None)
}

async fn delete_ids(s: &WebState, entity: &str, ids: &[i64]) -> Result<()> {
    let mut tx = s.db.pool.begin().await?;
    match entity {
        "bots" => {
            sqlx::query("DELETE FROM bot_features WHERE bot_id=ANY($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM bots WHERE id=ANY($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
        }
        "users" => {
            sqlx::query("DELETE FROM user_permissions WHERE user_id=ANY($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM mail_accounts WHERE user_id=ANY($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM telegram_users WHERE id=ANY($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
        }
        "accounts" => {
            sqlx::query("DELETE FROM mail_accounts WHERE id=ANY($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
        }
        "permissions" => {
            sqlx::query("DELETE FROM user_permissions WHERE id=ANY($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
        }
        _ => anyhow::bail!("Loại bản ghi không hợp lệ"),
    }
    tx.commit().await?;
    Ok(())
}
async fn delete_features(s: &WebState, names: &[String]) -> Result<()> {
    let mut tx = s.db.pool.begin().await?;
    sqlx::query("DELETE FROM bot_features WHERE feature_id=ANY($1)")
        .bind(names)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM user_permissions WHERE feature_id=ANY($1)")
        .bind(names)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM features WHERE name=ANY($1)")
        .bind(names)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
async fn bulk_action(s: &WebState, f: &HashMap<String, String>) -> Result<Option<String>> {
    ensure!(f.contains_key("confirm"), "Cần xác nhận");
    let entity = value(f, "entity");
    let operation = value(f, "operation");
    let selected: Vec<String> = f
        .keys()
        .filter_map(|k| k.strip_prefix("pick_").map(str::to_owned))
        .collect();
    ensure!(
        !selected.is_empty() && selected.len() <= 1000,
        "Chọn 1–1.000 bản ghi"
    );
    if entity == "features" {
        match operation {
            "enable" | "disable" => {
                sqlx::query("UPDATE features SET enabled=$2 WHERE name=ANY($1)")
                    .bind(&selected)
                    .bind(operation == "enable")
                    .execute(&s.db.pool)
                    .await?;
            }
            "delete" => delete_features(s, &selected).await?,
            _ => anyhow::bail!("Thao tác không hợp lệ"),
        }
        return Ok(None);
    }
    let ids: Vec<i64> = selected
        .iter()
        .map(|x| x.parse::<i64>())
        .collect::<std::result::Result<_, _>>()?;
    if operation == "delete" {
        delete_ids(s, entity, &ids).await?;
        return Ok(None);
    }
    match (entity, operation) {
        ("bots", "test") => return Ok(Some(test_bots(s, &ids).await?)),
        ("bots", "activate" | "deactivate") => {
            sqlx::query("UPDATE bots SET is_active=$2 WHERE id=ANY($1)")
                .bind(&ids)
                .bind(operation == "activate")
                .execute(&s.db.pool)
                .await?;
        }
        ("users", "ban" | "unban") => {
            sqlx::query("UPDATE telegram_users SET is_banned=$2 WHERE id=ANY($1)")
                .bind(&ids)
                .bind(operation == "ban")
                .execute(&s.db.pool)
                .await?;
        }
        ("users", "make_admin" | "remove_admin") => {
            sqlx::query("UPDATE telegram_users SET is_admin=$2 WHERE id=ANY($1)")
                .bind(&ids)
                .bind(operation == "make_admin")
                .execute(&s.db.pool)
                .await?;
        }
        ("users", "grant_all" | "revoke_all") => {
            sqlx::query("INSERT INTO user_permissions(user_id,feature_id,allowed) SELECT u.id,f.name,$2 FROM telegram_users u CROSS JOIN features f WHERE u.id=ANY($1) ON CONFLICT(user_id,feature_id) DO UPDATE SET allowed=EXCLUDED.allowed").bind(&ids).bind(operation=="grant_all").execute(&s.db.pool).await?;
        }
        ("permissions", "allow" | "deny") => {
            sqlx::query("UPDATE user_permissions SET allowed=$2 WHERE id=ANY($1)")
                .bind(&ids)
                .bind(operation == "allow")
                .execute(&s.db.pool)
                .await?;
        }
        _ => anyhow::bail!("Thao tác không hợp lệ"),
    }
    Ok(None)
}
async fn test_bots(s: &WebState, ids: &[i64]) -> Result<String> {
    use futures_util::{StreamExt, stream};
    let bots: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id,name,token FROM bots WHERE id=ANY($1) ORDER BY id")
            .bind(ids)
            .fetch_all(&s.db.pool)
            .await?;
    ensure!(!bots.is_empty(), "Bot không tồn tại");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let mut results: Vec<(i64, String, Option<serde_json::Value>)> =
        stream::iter(bots.into_iter().map(|(id, name, token)| {
            let client = client.clone();
            async move {
                let response = client
                    .post(format!("https://api.telegram.org/bot{token}/getMe"))
                    .send()
                    .await;
                let result = match response {
                    Ok(r) => r
                        .json::<serde_json::Value>()
                        .await
                        .ok()
                        .filter(|v| v["ok"] == true),
                    Err(_) => None,
                };
                (id, name, result)
            }
        }))
        .buffer_unordered(4)
        .collect()
        .await;
    results.sort_by_key(|(id, _, _)| *id);
    let successful = results
        .iter()
        .filter(|(_, _, value)| value.is_some())
        .count();
    let details = results
        .iter()
        .map(|(id, name, value)| bot_check_line(*id, name, value.as_ref()))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(format!(
        "Kết nối thành công: {successful}/{} bot. Kết nối thất bại: {}.\n\n{details}",
        results.len(),
        results.len() - successful
    ))
}

fn bot_check_line(id: i64, name: &str, response: Option<&serde_json::Value>) -> String {
    match response {
        Some(value) => format!(
            "Bot #{id} ({name}): thành công — @{} · {} · Telegram ID {}.",
            value["result"]["username"]
                .as_str()
                .unwrap_or("không có username"),
            value["result"]["first_name"].as_str().unwrap_or(""),
            value["result"]["id"]
                .as_i64()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "không có".into())
        ),
        None => format!("Bot #{id} ({name}): thất bại; kiểm tra token hoặc kết nối mạng."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bot_check_identifies_each_result_without_dumping_remote_payload() {
        let response = serde_json::json!({"ok":true,"result":{"id":123,"username":"fixture_bot","first_name":"Fixture"},"unrelated_private_field":"must-not-render"});
        let ok = bot_check_line(44, "Inbox bot", Some(&response));
        assert!(
            ok.contains("#44 (Inbox bot)")
                && ok.contains("@fixture_bot")
                && ok.contains("Telegram ID 123")
        );
        assert!(!ok.contains("must-not-render"));
        let failed = bot_check_line(45, "Other bot", None);
        assert!(failed.contains("#45 (Other bot)") && failed.contains("thất bại"));
    }
}
