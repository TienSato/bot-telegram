//! V1 mail viewer: preserve the email's presentation inside an opaque sandbox.
use super::esc;
use crate::mail::MailMessage;
use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};

pub const PAGE_CSP: &str = "default-src 'none'; style-src 'self' 'unsafe-inline' https: http:; script-src 'self' https://telegram.org; img-src 'self' https: http: data:; font-src https: http: data:; frame-src 'self'; form-action 'self'; base-uri https: http:; frame-ancestors 'none'";
const EMAIL_HEAD: &str = "<meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1'><meta http-equiv='Content-Security-Policy' content=\"default-src 'none'; script-src 'none'; style-src 'unsafe-inline' https: http:; img-src https: http: data:; font-src https: http: data:; base-uri https: http:; form-action 'none'; frame-src 'none'; object-src 'none'; connect-src 'none'\"><base target='_blank'>";

fn document(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang='vi'><head><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1,viewport-fit=cover'><title>{}</title><link rel='stylesheet' href='/mail/assets/style.css'><script src='https://telegram.org/js/telegram-web-app.js' defer></script><script src='/mail/assets/app.js' defer></script></head><body><main class='wrap'>{body}</main></body></html>",
        esc(title)
    )
}

pub fn render(email: &str, mail: &MailMessage) -> String {
    let content = if mail.content_type.eq_ignore_ascii_case("html") {
        format!(
            "<iframe class='body' title='Nội dung email' sandbox='allow-popups allow-popups-to-escape-sandbox' referrerpolicy='no-referrer' srcdoc=\"{}\"></iframe>",
            esc(&safe_mail_html(&mail.body))
        )
    } else {
        format!("<pre class='body'>{}</pre>", esc(&mail.body))
    };
    let code = mail.code.as_ref().map(|code| format!("<div class='code-box'><div class='val' id='code'>{}</div><button type='button' data-copy-code aria-label='Sao chép mã xác nhận'>Copy</button><span class='copy-status' role='status' aria-live='polite'></span></div>", esc(&code.value))).unwrap_or_default();
    let subject = if mail.subject.is_empty() {
        "(Không có tiêu đề)"
    } else {
        &mail.subject
    };
    document(
        subject,
        &format!(
            "<article class='card'><header class='head'><h1 class='subject'>{}</h1><div class='meta'><div><span class='name'>{}</span> &lt;{}&gt;</div><div>{}</div><div>Hộp thư: {}</div></div></header>{code}<div class='body-wrap'>{content}</div></article><footer class='foot'>Read Mail Bot</footer>",
            esc(subject),
            esc(&mail.from_name),
            esc(&mail.from_address),
            esc(&mail.date),
            esc(email)
        ),
    )
}

pub fn error(message: &str) -> String {
    document(
        "Không mở được mail",
        &format!(
            "<section class='error'><h1>Không mở được mail</h1><p>{}</p><p>Quay lại bot và mở lại thư.</p></section>",
            esc(message)
        ),
    )
}

fn allowed_url(raw: &str, image: bool, absolute: bool) -> bool {
    let decoded = html_escape::decode_html_entities(raw);
    let value: String = decoded.chars().filter(|c| !c.is_ascii_control()).collect();
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if image && value.to_ascii_lowercase().starts_with("data:image/") {
        return true;
    }
    match url::Url::parse(value) {
        Ok(url) => {
            matches!(url.scheme(), "https" | "http")
                || (!image && !absolute && matches!(url.scheme(), "mailto" | "tel"))
        }
        Err(url::ParseError::RelativeUrlWithoutBase) => !absolute,
        Err(_) => false,
    }
}

pub fn safe_mail_html(body: &str) -> String {
    // A streaming parser preserves head/style, media queries, table attributes,
    // body styles and email-specific markup. A fragment sanitizer loses them.
    // The sandbox and a first-in-head CSP remain the execution boundary.
    let mut found_head = false;
    let handlers = vec![
        element!("head", |el| {
            found_head = true;
            el.prepend(EMAIL_HEAD, ContentType::Html);
            Ok(())
        }),
        element!("script,iframe,frame,frameset,object,embed,applet", |el| {
            el.remove();
            Ok(())
        }),
        element!("form", |el| {
            el.remove_and_keep_content();
            Ok(())
        }),
        element!("input,button,textarea,select", |el| {
            el.remove_attribute("name");
            el.set_attribute("disabled", "")?;
            Ok(())
        }),
        element!("meta", |el| {
            if el.has_attribute("http-equiv") {
                el.remove();
            }
            Ok(())
        }),
        element!("link", |el| {
            if el
                .get_attribute("rel")
                .is_none_or(|rel| !rel.eq_ignore_ascii_case("stylesheet"))
            {
                el.remove();
            }
            Ok(())
        }),
        element!("base", |el| {
            if el
                .get_attribute("href")
                .is_some_and(|v| !allowed_url(&v, false, true))
            {
                el.remove_attribute("href");
            }
            el.set_attribute("target", "_blank")?;
            Ok(())
        }),
        element!("a,area", |el| {
            el.set_attribute("target", "_blank")?;
            el.set_attribute("rel", "noopener noreferrer")?;
            Ok(())
        }),
        element!("*", |el| {
            let attributes: Vec<_> = el
                .attributes()
                .iter()
                .map(|a| (a.name(), a.value()))
                .collect();
            for (name, value) in attributes {
                if name.starts_with("on")
                    || matches!(name.as_str(), "srcdoc" | "action" | "formaction" | "ping")
                    || (matches!(name.as_str(), "href" | "xlink:href" | "src" | "background")
                        && !allowed_url(
                            &value,
                            matches!(name.as_str(), "src" | "background"),
                            false,
                        ))
                {
                    el.remove_attribute(&name);
                }
            }
            Ok(())
        }),
    ];
    let settings = handlers
        .into_iter()
        .fold(RewriteStrSettings::new(), |settings, handler| {
            settings.append_element_content_handler(handler)
        });
    let rewritten = rewrite_str(body, settings);
    match rewritten {
        Ok(html) if found_head => html,
        Ok(html) => format!("<!doctype html><head>{EMAIL_HEAD}</head>{html}"),
        Err(_) => format!(
            "<!doctype html><head>{EMAIL_HEAD}</head><pre>{}</pre>",
            esc(body)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_full_email_presentation_and_relative_base() {
        let html = safe_mail_html(
            "<!doctype html><html><head><base href='https://images.example.test/assets/'><style>@media(max-width:600px){.mail{width:100%!important}} .hero{background:#123456}</style></head><body style='margin:0;background:#f2f2f2'><table class='mail' width='600' cellpadding='0' cellspacing='0'><tr><td bgcolor='#123456'><img src='logo.png' width='120'><a href='/verify' target='_top'>Open</a></td></tr></table></body></html>",
        );
        assert!(html.contains("@media(max-width:600px)"));
        assert!(html.contains("style='margin:0;background:#f2f2f2'"));
        assert!(html.contains("cellpadding='0'"));
        assert!(html.contains("https://images.example.test/assets/"));
        assert!(html.contains("logo.png"));
        assert!(!html.contains("target='_top'"));
        assert!(html.contains("script-src 'none'"));
        assert!(html.contains("img-src https: http: data:"));
    }
    #[test]
    fn removes_execution_even_with_encoded_url_schemes() {
        let html = safe_mail_html(
            "<head><meta http-equiv='refresh' content='0;url=https://bad.test'></head><body onload='bad()'><script>bad()</script><iframe src='https://bad.test'></iframe><form action='https://bad.test'>Text</form><a href='jav&#x61;script&#58;bad()' onclick='bad()'>Bad</a><a href='https://example.test/verify?a=1&amp;b=2'>Good</a></body>",
        );
        assert!(!html.contains("<script"));
        assert!(!html.contains("<iframe"));
        assert!(!html.contains("<form"));
        assert!(!html.contains("onload"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("jav&#x61;"));
        assert!(!html.contains("content='0;"));
        assert!(html.contains("https://example.test/verify?a=1&amp;b=2"));
        assert!(html.contains("noopener noreferrer"));
    }
    #[test]
    fn viewer_keeps_v1_copy_and_opaque_email_sandbox() {
        let mail = MailMessage {
            subject: "<unsafe>".into(),
            body: "<b>Hello</b>".into(),
            content_type: "html".into(),
            code: Some(crate::mail::Code {
                value: "001234".into(),
                context: String::new(),
            }),
            ..MailMessage::default()
        };
        let page = render("demo@example.test", &mail);
        assert!(page.contains("data-copy-code"));
        assert!(page.contains("001234"));
        assert!(page.contains("&lt;unsafe&gt;"));
        assert!(page.contains("telegram-web-app.js"));
        assert!(page.contains("sandbox='allow-popups allow-popups-to-escape-sandbox'"));
        assert!(!page.contains("allow-scripts"));
        assert!(!page.contains("allow-same-origin"));
    }
}
