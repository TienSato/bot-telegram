//! Canonicalize copied credential text consistently across Telegram and admin.
//!
//! NFKC handles Unicode mathematical font alphabets (including the letterlike
//! exceptions such as italic ℎ) and fullwidth delimiters. It does not guess
//! visually similar letters from other scripts or interpret Markdown formatting.
//! References: https://www.unicode.org/reports/tr15/ and
//! https://www.unicode.org/reports/tr25/
use crate::db::NewAccount;
use unicode_normalization::UnicodeNormalization;

/// Preserve case, ASCII punctuation, whitespace, and visible combining marks.
/// Only the explicit copy/paste format controls below are discarded. Native
/// Telegram bold/italic entities already carry plain text and need no rewriting.
pub fn normalize_credential_text(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !matches!(*c,
                '\u{061c}' // Arabic letter mark (bidi formatting only).
                | '\u{200b}'..='\u{200f}' // V1 zero-width and directional marks.
                | '\u{202a}'..='\u{202e}' // V1 directional embedding/override marks.
                | '\u{2060}'..='\u{2064}' // V1 word joiner/invisible operators.
                | '\u{2066}'..='\u{2069}' // Directional isolates.
                | '\u{feff}' // V1 byte-order / zero-width no-break mark.
            )
        })
        // Filter first so newly adjacent combining sequences are normalized too;
        // calling this helper more than once produces the same canonical value.
        .nfkc()
        .collect()
}

/// Normalize only connection fields. Export input stays byte-for-byte original.
pub fn normalize_new_account(item: &NewAccount) -> NewAccount {
    let field = |value: &str| normalize_credential_text(value).trim().to_owned();
    NewAccount {
        email: field(&item.email),
        refresh_token: field(&item.refresh_token),
        client_id: field(&item.client_id),
        tenant_id: field(&item.tenant_id),
        raw_input: item.raw_input.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mathematical_font_and_letterlike_variants_match_v1_python_nfkc() {
        // Expected results verified against v1 _normalize_input's Python
        // unicodedata.normalize("NFKC", ...) + original narrow control regex.
        let cases = [
            ("𝐀𝐛𝐂𝐱𝐘𝐳𝟎𝟏𝟗", "AbCxYz019"),
            ("𝐴𝑏𝐶𝑥𝑌𝑧ℎ", "AbCxYzh"),
            ("𝑨𝒃𝑪𝒙𝒀𝒛", "AbCxYz"),
            ("𝖠𝖻𝖢𝗑𝖸𝗓𝟢𝟣𝟫", "AbCxYz019"),
            ("𝗔𝗯𝗖𝘅𝗬𝘇𝟬𝟭𝟵", "AbCxYz019"),
            ("𝘈𝘣𝘊𝘹𝘠𝘻", "AbCxYz"),
            ("𝘼𝙗𝘾𝙭𝙔𝙯", "AbCxYz"),
            ("𝙰𝚋𝙲𝚡𝚈𝚣𝟶𝟷𝟿", "AbCxYz019"),
            ("𝔄𝔟ℭ𝔵𝔜𝔷ℌℑℨℜ", "AbCxYzHIZR"),
            ("𝔸𝕓ℂ𝕩𝕐𝕫ℍℕℙℚℝℤ𝟘𝟙𝟡", "AbCxYzHNPQRZ019"),
            ("𝒜𝒷𝒞𝓍𝒴𝓏ℬℰℱℋℐℒℳℛℯℊℴ", "AbCxYzBEFHILMRego"),
            ("𝓐𝓫𝓒𝔁𝓨𝔃", "AbCxYz"),
            (
                "ＡｂＣ＠ｅｘａｍｐｌｅ．ｃｏｍ｜ｐｗ｜ＴｏＫｅＮ！＊＄＋／＿＝－｜ｃｌｉｅｎｔ　",
                "AbC@example.com|pw|ToKeN!*$+/_=-|client ",
            ),
        ];
        for (styled, expected) in cases {
            assert_eq!(normalize_credential_text(styled), expected);
        }
    }

    #[test]
    fn punctuation_case_diacritics_and_unknown_scripts_are_not_guessed() {
        let ascii: String = (32u8..=126).map(char::from).collect();
        assert_eq!(normalize_credential_text(&ascii), ascii);
        for unchanged in [
            "AbC!*$+/_=-",
            "**AbC!*$**",
            "_ToKeN_",
            "éĐİờ",
            "аАοΟ",
            "a\u{20dd}",
            "a\u{fe0f}",
            "a\u{034f}",
            "a\u{00ad}",
        ] {
            assert_eq!(normalize_credential_text(unchanged), unchanged);
        }
    }

    #[test]
    fn explicit_format_controls_are_removed_and_normalization_is_idempotent() {
        let copied =
            "\u{feff}\u{061c}\u{2066}𝑨\u{2069}\u{200b}b\u{200e}\u{202e}C\u{202c}\u{2064}!*$";
        assert_eq!(normalize_credential_text(copied), "AbC!*$");
        let accented = normalize_credential_text("e\u{200b}\u{0301}");
        assert_eq!(accented, "é");
        assert_eq!(normalize_credential_text(&accented), accented);
    }

    #[test]
    fn account_fields_normalize_without_mutating_original_export_input() {
        let item = NewAccount {
            email: "　𝑨＠ｅｘａｍｐｌｅ．ｃｏｍ ".into(),
            refresh_token: "\u{2066}𝑨𝒃𝑪！＊＄\u{2069}".into(),
            client_id: " ｃｌｉｅｎｔ　".into(),
            tenant_id: "𝒄𝒐𝒏𝒔𝒖𝒎𝒆𝒓𝒔".into(),
            raw_input: "　𝑨＠ｅｘａｍｐｌｅ．ｃｏｍ｜password｜𝑨𝒃𝑪！＊＄｜client　".into(),
        };
        let canonical = normalize_new_account(&item);
        assert_eq!(canonical.email, "A@example.com");
        assert_eq!(canonical.refresh_token, "AbC!*$");
        assert_eq!(canonical.client_id, "client");
        assert_eq!(canonical.tenant_id, "consumers");
        assert_eq!(canonical.raw_input, item.raw_input);
    }
}
