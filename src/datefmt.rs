//! Date text shown by themes (`time.date`): a few named formats the user picks from, plus
//! free `strftime` patterns a theme may fix for its own look.

use chrono::{Datelike, NaiveDate};

/// Named formats as `(id, sample)`. The sample (9 December 2026) is what the settings list shows.
pub const FORMATS: &[(&str, &str)] = &[
    ("en", "WED DEC 09"),
    ("dmy", "WED 09 DEC"),
    ("ja", "12月9日(水)"),
    ("ja_short", "12/9(水)"),
    ("iso", "2026-12-09"),
];

const JA_WEEKDAYS: [&str; 7] = ["月", "火", "水", "木", "金", "土", "日"];

/// Turn the stored setting into a concrete format id: `auto` follows the UI language.
pub fn resolve_setting(setting: &str, language: &str) -> &'static str {
    if let Some((id, _)) = FORMATS.iter().find(|(id, _)| id.eq_ignore_ascii_case(setting.trim())) {
        return id;
    }
    if language.to_ascii_lowercase().starts_with("ja") { "ja" } else { "en" }
}

/// Format `date` with a named format id or, when `format` contains `%`, a `strftime` pattern
/// (English month and weekday names, upper-cased like the built-in formats). Anything that is
/// neither falls back to the classic `WED DEC 09`.
pub fn format_date(format: &str, date: NaiveDate) -> String {
    let weekday_ja = JA_WEEKDAYS[date.weekday().num_days_from_monday() as usize];
    match format {
        "dmy" => date.format("%a %d %b").to_string().to_uppercase(),
        "ja" => format!("{}月{}日({})", date.month(), date.day(), weekday_ja),
        "ja_short" => format!("{}/{}({})", date.month(), date.day(), weekday_ja),
        "iso" => date.format("%Y-%m-%d").to_string(),
        pattern if pattern.contains('%') => {
            use chrono::format::{Item, StrftimeItems};
            let items: Vec<Item> = StrftimeItems::new(pattern).collect();
            // Time-of-day fields have no value for a date; treat them like a broken pattern.
            let mut out = String::new();
            let ok = !items.iter().any(|item| matches!(item, Item::Error))
                && std::fmt::write(&mut out, format_args!("{}", date.format_with_items(items.iter())))
                    .is_ok();
            if ok { out.to_uppercase() } else { format_date("en", date) }
        }
        _ => date.format("%a %b %d").to_string().to_uppercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 9).unwrap()
    }

    #[test]
    fn every_named_format_matches_the_sample_shown_in_settings() {
        for (id, sample) in FORMATS {
            assert_eq!(format_date(id, day()), *sample, "{id}");
        }
    }

    #[test]
    fn auto_follows_the_language_and_unknown_values_fall_back() {
        assert_eq!(resolve_setting("auto", "ja"), "ja");
        assert_eq!(resolve_setting("auto", "en"), "en");
        assert_eq!(resolve_setting("", "ja-JP"), "ja");
        assert_eq!(resolve_setting("ISO", "ja"), "iso");
        assert_eq!(resolve_setting("nonsense", "fr"), "en");
    }

    #[test]
    fn themes_can_fix_a_pattern_and_broken_ones_do_not_crash() {
        assert_eq!(format_date("%d.%m.%Y", day()), "09.12.2026");
        assert_eq!(format_date("%b %e", day()), "DEC  9");
        assert_eq!(format_date("%H:%M", day()), "WED DEC 09", "time fields are not a date");
        assert_eq!(format_date("%Q%", day()), "WED DEC 09");
        assert_eq!(format_date("whatever", day()), "WED DEC 09");
    }
}
