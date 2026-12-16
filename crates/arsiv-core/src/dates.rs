//! Dates written inside document text, in the formats Turkish offices use
//! (`12.03.2024`, `12/03/2024`, `2024-03-12`, `12 Mart 2024`), and the date
//! ranges a `tarih:` query asks for. A date is a `YYYYMMDD` integer, so a
//! range of days is a plain integer range in the index.

use crate::turkish::{ascii_fold, turkish_lower};

const FIRST_YEAR: i64 = 1900;
const LAST_YEAR: i64 = 2100;
/// A page of a huge log can hold thousands of timestamps; the first ones are
/// enough to find it by date and the index stays small.
const MAX_DATES_PER_PAGE: usize = 256;

const MONTHS: [&str; 12] = [
    "ocak", "subat", "mart", "nisan", "mayis", "haziran", "temmuz", "agustos", "eylul", "ekim", "kasim", "aralik",
];
const MONTHS_EN: [&str; 12] = [
    "january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december",
];

/// Month number of a Turkish or English month name (any case, with or
/// without Turkish letters, three-letter forms too: `Şub`, `Ağu`, `Oct`).
pub fn month_number(word: &str) -> Option<u32> {
    let word = ascii_fold(&turkish_lower(word));
    let word = word.trim_end_matches('.');
    if word.len() < 3 {
        return None;
    }
    for names in [&MONTHS, &MONTHS_EN] {
        if let Some(index) = names.iter().position(|name| *name == word) {
            return Some(index as u32 + 1);
        }
    }
    for names in [&MONTHS, &MONTHS_EN] {
        if word.len() == 3 {
            if let Some(index) = names.iter().position(|name| name.starts_with(word)) {
                return Some(index as u32 + 1);
            }
        }
    }
    None
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// `YYYYMMDD` of a real calendar day, or `None`.
pub fn day(year: i64, month: u32, day: u32) -> Option<i64> {
    ((FIRST_YEAR..=LAST_YEAR).contains(&year) && (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month))
        .then(|| year * 10_000 + i64::from(month) * 100 + i64::from(day))
}

/// Splits `YYYYMMDD` back into its parts.
pub fn parts(value: i64) -> (i64, u32, u32) {
    (value / 10_000, ((value / 100) % 100) as u32, (value % 100) as u32)
}

#[derive(Clone, Copy, Debug)]
struct Piece<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

/// Runs of letters or digits (a digit run never joins a letter run, so
/// `12Mart2024` still reads), with their byte positions.
fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let mut current: Option<(usize, bool)> = None;
    for (index, ch) in text.char_indices() {
        let class = if ch.is_ascii_digit() {
            Some(true)
        } else if ch.is_alphabetic() {
            Some(false)
        } else {
            None
        };
        if let Some((start, digit)) = current {
            if class == Some(digit) {
                continue;
            }
            out.push(Piece { start, end: index, text: &text[start..index] });
        }
        current = class.map(|digit| (index, digit));
    }
    if let Some((start, _)) = current {
        out.push(Piece { start, end: text.len(), text: &text[start..] });
    }
    out
}

fn number(piece: &Piece<'_>, min_len: usize, max_len: usize) -> Option<i64> {
    let len = piece.text.len();
    (piece.text.bytes().all(|b| b.is_ascii_digit()) && (min_len..=max_len).contains(&len))
        .then(|| piece.text.parse().ok())
        .flatten()
}

/// The text between two pieces when it is one date separator (`.`, `/`, `-`).
fn separator(text: &str, left: &Piece<'_>, right: &Piece<'_>) -> Option<char> {
    let gap = &text[left.end..right.start];
    let mut chars = gap.chars();
    match (chars.next(), chars.next()) {
        (Some(c @ ('.' | '/' | '-')), None) => Some(c),
        _ => None,
    }
}

/// Whitespace only (at least one), optionally with a comma or a dot.
fn spaced(text: &str, left: &Piece<'_>, right: &Piece<'_>) -> bool {
    let gap = &text[left.end..right.start];
    !gap.is_empty() && gap.len() <= 4 && gap.chars().all(|c| c.is_whitespace() || c == ',' || c == '.') && gap.chars().any(char::is_whitespace)
}

/// Every calendar day written in `text`, sorted and without repeats.
pub fn find_dates(text: &str) -> Vec<i64> {
    let mut found: Vec<i64> = find_date_spans(text).into_iter().map(|(value, _, _)| value).collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// Every calendar day written in `text` with its byte range, in text order
/// (the first `MAX_DATES_PER_PAGE` only).
pub fn find_date_spans(text: &str) -> Vec<(i64, usize, usize)> {
    let pieces = pieces(text);
    let mut found = Vec::new();
    let mut index = 0;
    while index < pieces.len() && found.len() < MAX_DATES_PER_PAGE {
        let one = &pieces[index];
        let next = |offset: usize| pieces.get(index + offset);
        // dd.mm.yyyy, dd/mm/yyyy, dd-mm-yyyy (one separator kind throughout)
        if let (Some(d), Some(m_piece), Some(y_piece)) = (number(one, 1, 2), next(1), next(2)) {
            if let (Some(m), Some(y), Some(a), Some(b)) =
                (number(m_piece, 1, 2), number(y_piece, 4, 4), separator(text, one, m_piece), separator(text, m_piece, y_piece))
            {
                if a == b && !digit_after(text, y_piece.end) && !digit_before(text, one.start) {
                    if let Some(value) = day(y, m as u32, d as u32) {
                        found.push((value, one.start, y_piece.end));
                        index += 3;
                        continue;
                    }
                }
            }
            // 12 Mart 2024, 12 Mart, 2024
            if let (Some(month), Some(y)) = (month_number(m_piece.text), number(y_piece, 4, 4)) {
                if spaced(text, one, m_piece) && spaced(text, m_piece, y_piece) || (separator(text, one, m_piece) == Some('.') && spaced(text, m_piece, y_piece)) {
                    if let Some(value) = day(y, month, d as u32) {
                        found.push((value, one.start, y_piece.end));
                        index += 3;
                        continue;
                    }
                }
            }
        }
        // yyyy-mm-dd, yyyy.mm.dd, yyyy/mm/dd
        if let (Some(y), Some(m_piece), Some(d_piece)) = (number(one, 4, 4), next(1), next(2)) {
            if let (Some(m), Some(d), Some(a), Some(b)) =
                (number(m_piece, 1, 2), number(d_piece, 1, 2), separator(text, one, m_piece), separator(text, m_piece, d_piece))
            {
                if a == b && !digit_after(text, d_piece.end) && !digit_before(text, one.start) {
                    if let Some(value) = day(y, m as u32, d as u32) {
                        found.push((value, one.start, d_piece.end));
                        index += 3;
                        continue;
                    }
                }
            }
        }
        index += 1;
    }
    found
}

fn digit_after(text: &str, end: usize) -> bool {
    // `12.03.2024.5` is a version number, not a date; `12.03.2024.` ends a sentence.
    let rest = &text[end..];
    let mut chars = rest.chars();
    matches!((chars.next(), chars.next()), (Some('.' | '/' | '-'), Some(c)) if c.is_ascii_digit())
}

fn digit_before(text: &str, start: usize) -> bool {
    let before = &text[..start];
    let mut chars = before.chars().rev();
    matches!((chars.next(), chars.next()), (Some('.' | '/' | '-'), Some(c)) if c.is_ascii_digit())
}

/// The first and last day a written date means: a day, a month
/// (`03.2024`, `2024-03`, `Mart 2024`) or a year (`2024`).
fn period(value: &str) -> Option<(i64, i64)> {
    let value = value.trim();
    let found = find_dates(value);
    if found.len() == 1 && value.len() <= 20 {
        return Some((found[0], found[0]));
    }
    let pieces = pieces(value);
    match pieces.as_slice() {
        [year] => {
            let y = number(year, 4, 4)?;
            Some((day(y, 1, 1)?, day(y, 12, 31)?))
        }
        [a, b] => {
            let (month, year) = if let (Some(m), Some(y)) = (number(a, 1, 2), number(b, 4, 4)) {
                (m as u32, y)
            } else if let (Some(y), Some(m)) = (number(a, 4, 4), number(b, 1, 2)) {
                (m as u32, y)
            } else if let (Some(m), Some(y)) = (month_number(a.text), number(b, 4, 4)) {
                (m, y)
            } else {
                return None;
            };
            Some((day(year, month, 1)?, day(year, month, days_in_month(year, month))?))
        }
        _ => None,
    }
}

/// A `tarih:` value: one period, or `from..to` with either end open
/// (`2023..2024`, `01.03.2024..`, `..2020`). `None` when it is no date.
pub fn parse_range(value: &str) -> Option<(i64, i64)> {
    if let Some((from, to)) = value.split_once("..") {
        let start = if from.trim().is_empty() { FIRST_YEAR * 10_000 + 101 } else { period(from)?.0 };
        let end = if to.trim().is_empty() { LAST_YEAR * 10_000 + 1231 } else { period(to)?.1 };
        return (start <= end).then_some((start, end));
    }
    period(value)
}

/// Unix seconds from the start of the first day to the end of the last, in
/// the computer's own time zone (file times are shown in it).
pub fn local_seconds(range: (i64, i64)) -> (i64, i64) {
    use chrono::{Local, NaiveDate, TimeZone};
    let at = |value: i64, end: bool| -> i64 {
        let (y, m, d) = parts(value);
        let Some(date) = NaiveDate::from_ymd_opt(y as i32, m, d) else { return if end { i64::MAX } else { i64::MIN } };
        let time = if end { date.and_hms_opt(23, 59, 59) } else { date.and_hms_opt(0, 0, 0) };
        time.and_then(|t| Local.from_local_datetime(&t).earliest()).map_or_else(|| time.map_or(0, |t| t.and_utc().timestamp()), |t| t.timestamp())
    };
    (at(range.0, false), at(range.1, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_turkish_office_dates() {
        let text = "Ankara, 12.03.2024 tarihli yazı; 5/4/2023 toplantısı, 2022-11-30 kaydı ve 1 Şubat 2021 ile 29 ŞUBAT 2020, 3 ağustos, 2019 tarihleri.";
        assert_eq!(find_dates(text), [20190803, 20200229, 20210201, 20221130, 20230405, 20240312]);
    }

    #[test]
    fn date_spans_point_at_the_written_text() {
        let text = "Ek: 12 Mart 2024 ve 01.02.2023, 2022-11-30";
        let spans: Vec<(i64, &str)> = find_date_spans(text).into_iter().map(|(v, a, b)| (v, &text[a..b])).collect();
        assert_eq!(spans, [(20240312, "12 Mart 2024"), (20230201, "01.02.2023"), (20221130, "2022-11-30")]);
    }

    #[test]
    fn ignores_numbers_that_are_not_dates() {
        for text in ["sürüm 1.2.2024.5", "30.02.2024", "12.13.2024", "8.158,00 TL", "12-03/2024", "tel 0312.555.1234", "1.2.3", "32 Mart 2024", "IBAN 12 34 5678"] {
            assert_eq!(find_dates(text), Vec::<i64>::new(), "{text}");
        }
        assert_eq!(find_dates("12.03.2024."), [20240312]);
    }

    #[test]
    fn month_names() {
        assert_eq!(month_number("Şubat"), Some(2));
        assert_eq!(month_number("SUBAT"), Some(2));
        assert_eq!(month_number("Ağu"), Some(8));
        assert_eq!(month_number("aralık"), Some(12));
        assert_eq!(month_number("October"), Some(10));
        assert_eq!(month_number("ma"), None);
        assert_eq!(month_number("kira"), None);
    }

    #[test]
    fn query_ranges() {
        assert_eq!(parse_range("12.03.2024"), Some((20240312, 20240312)));
        assert_eq!(parse_range("2024-03-12"), Some((20240312, 20240312)));
        assert_eq!(parse_range("03.2024"), Some((20240301, 20240331)));
        assert_eq!(parse_range("2024-02"), Some((20240201, 20240229)));
        assert_eq!(parse_range("Mart 2024"), Some((20240301, 20240331)));
        assert_eq!(parse_range("2023"), Some((20230101, 20231231)));
        assert_eq!(parse_range("2022..2023"), Some((20220101, 20231231)));
        assert_eq!(parse_range("01.03.2024.."), Some((20240301, 21001231)));
        assert_eq!(parse_range("..2020"), Some((19000101, 20201231)));
        assert_eq!(parse_range("2024..2023"), None);
        assert_eq!(parse_range("kira"), None);
        assert_eq!(parse_range("12"), None);
    }

    #[test]
    fn local_day_bounds_cover_the_whole_day() {
        let (start, end) = local_seconds((20240312, 20240312));
        assert_eq!(end - start, 86_399);
    }
}
