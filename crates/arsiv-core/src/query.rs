//! Search operators on top of the plain query (dtSearch-style, kept small):
//!
//! - `+kelime`, `kira VE depozito` / `AND`: the word must be in the document
//! - `-kelime`, `-"iki kelime"`, `DEĞİL kelime` / `NOT`: the document must not
//!   contain it
//! - `VEYA` / `OR`: either word (plain words already rank as "any of")
//! - `kira YAKIN/5 bedel` (also `w/5`, `near/5`): the two within 5 words, in
//!   either order, on the same page
//! - `kir*`, `dilek?e`: `*` any letters, `?` one letter
//! - `şimşek~`, `muhasebe~2`: also words one (or two) letters different
//!   (typos, OCR slips); ranks like a plain word
//! - `kira&`: the word's office synonyms (icar) count as much as the word
//! - fields: `ad:kira` (file name), `klasör:muhasebe`, `tür:pdf,word`,
//!   `yazar:`, `konu:` (title, e-mail subject, the letter's "Konu:" line),
//!   `kimden:`, `kime:`, `tarih:12.03.2024` (a date written in the text;
//!   also `03.2024`, `2024`, `2023..2024`), `değişti:2024` (file date).
//!   A value with spaces is quoted: `konu:"kira artışı"`. `-klasör:yedek`
//!   rules a field out. English names work too (`name:`, `type:`, `date:`).
//!
//! Operator words are recognised only in capitals (`VE`, `VEYA`, `DEĞİL`,
//! `AND`, `OR`, `NOT`), so a query like "kira ve depozito" keeps its plain
//! meaning. `parse` returns the text the ranking still searches for (words
//! and quoted phrases, operators and excluded parts removed) and the
//! document-level constraints the engine applies to every result.

/// Boolean AST for grouped queries like `(kira VEYA depozito) VE 2024 DEĞİL taslak`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BooleanExpr {
    And(Vec<BooleanExpr>),
    Or(Vec<BooleanExpr>),
    Not(Box<BooleanExpr>),
    Term(String),
    Phrase(String),
    Near(String, String, u32),
    Wildcard(String),
    Regex(String),
    Field(FieldFilter),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryConstraints {
    /// Each entry: one word or a phrase (raw text, folded by the index).
    pub required: Vec<String>,
    pub excluded: Vec<String>,
    /// Two parts within `n` words of each other, in either order.
    pub near: Vec<(String, String, u32)>,
    /// Patterns with `*` / `?` that must match a word.
    pub wildcards: Vec<String>,
    /// Regex patterns `/.../` that must match the document.
    pub regexes: Vec<String>,
    /// `ad:`, `tür:`, `tarih:` … every one must hold.
    pub fields: Vec<FieldFilter>,
    /// `-ad:`, `-klasör:` … none may hold.
    pub excluded_fields: Vec<FieldFilter>,
    /// Optional parenthesized Boolean expression tree (evaluated at document level).
    pub expr: Option<BooleanExpr>,
}

impl QueryConstraints {
    pub fn is_empty(&self) -> bool {
        self.required.is_empty()
            && self.excluded.is_empty()
            && self.near.is_empty()
            && self.wildcards.is_empty()
            && self.regexes.is_empty()
            && self.fields.is_empty()
            && self.excluded_fields.is_empty()
            && self.expr.is_none()
    }
}

/// Document fields a query can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FieldName {
    /// The file's own name.
    Name,
    /// Any folder on the way to the file.
    Folder,
    Author,
    /// Document title, e-mail subject, an official letter's "Konu:" line.
    Title,
    /// E-mail sender.
    Sender,
    /// E-mail recipients (To and Cc).
    Recipient,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldFilter {
    /// Every word of the value starts a word of the field.
    Text(FieldName, String),
    /// One of these kinds.
    Kinds(Vec<FileKind>),
    /// A date written in the text, `YYYYMMDD` first and last day.
    TextDate(i64, i64),
    /// The file's modified date, `YYYYMMDD` first and last day.
    Modified(i64, i64),
}

enum FieldKey {
    Text(FieldName),
    Kinds,
    TextDate,
    Modified,
}

/// `ad`, `klasör`, … in either language, any case, with or without
/// Turkish letters.
fn field_key(name: &str) -> Option<FieldKey> {
    let name = crate::turkish::ascii_fold(&crate::turkish::turkish_lower(name));
    Some(match name.as_str() {
        "ad" | "adi" | "dosya" | "name" | "filename" => FieldKey::Text(FieldName::Name),
        "klasor" | "dizin" | "folder" => FieldKey::Text(FieldName::Folder),
        "yazar" | "author" => FieldKey::Text(FieldName::Author),
        "konu" | "baslik" | "title" | "subject" => FieldKey::Text(FieldName::Title),
        "kimden" | "gonderen" | "from" => FieldKey::Text(FieldName::Sender),
        "kime" | "alici" | "to" => FieldKey::Text(FieldName::Recipient),
        "tur" | "tip" | "type" | "kind" => FieldKey::Kinds,
        "tarih" | "date" => FieldKey::TextDate,
        "degisti" | "degistirilme" | "modified" => FieldKey::Modified,
        _ => return None,
    })
}

/// A kind by any of the words people use for it (`resim`, `eposta`, `xlsx`).
pub fn kind_alias(word: &str) -> Option<FileKind> {
    let word = crate::turkish::ascii_fold(&crate::turkish::turkish_lower(word.trim().trim_start_matches('.')));
    Some(match word.as_str() {
        "pdf" => FileKind::Pdf,
        "resim" | "gorsel" | "foto" | "fotograf" | "image" | "png" | "jpg" | "jpeg" | "tif" | "tiff" | "tarama" => FileKind::Image,
        "word" | "belge" | "doc" | "docx" | "odt" | "rtf" => FileKind::Word,
        "excel" | "tablo" | "xls" | "xlsx" | "ods" => FileKind::Excel,
        "sunum" | "powerpoint" | "ppt" | "pptx" | "odp" | "presentation" => FileKind::Presentation,
        "eposta" | "e-posta" | "posta" | "mail" | "email" | "e-mail" | "eml" | "msg" => FileKind::Email,
        "resmi" | "resmiyazi" | "official" | "eyp" | "udf" => FileKind::Official,
        "metin" | "text" | "txt" | "csv" | "html" => FileKind::Text,
        "log" | "gunluk" => FileKind::Log,
        "arsiv" | "archive" | "zip" | "rar" | "7z" | "sikistirilmis" => FileKind::Archive,
        _ => return None,
    })
}

/// The filter a `name:value` pair stands for; `None` keeps it a plain word.
fn field_filter(key: FieldKey, value: &str) -> Option<FieldFilter> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    match key {
        FieldKey::Text(name) => Some(FieldFilter::Text(name, value.to_string())),
        FieldKey::Kinds => {
            let mut kinds = Vec::new();
            for part in value.split([',', ';', '|']).filter(|p| !p.trim().is_empty()) {
                let kind = kind_alias(part)?;
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
            (!kinds.is_empty()).then_some(FieldFilter::Kinds(kinds))
        }
        FieldKey::TextDate => crate::dates::parse_range(value).map(|(a, b)| FieldFilter::TextDate(a, b)),
        FieldKey::Modified => crate::dates::parse_range(value).map(|(a, b)| FieldFilter::Modified(a, b)),
    }
}

use crate::model::FileKind;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedQuery {
    /// What the ranking searches for. Identical to the input when the query
    /// uses no operator.
    pub text: String,
    pub constraints: QueryConstraints,
    /// Extra ranking terms (fuzzy words, full-weight synonyms).
    pub extra: Vec<ExtraTerm>,
}

/// Ranking-only additions a query asks for; they widen what matches,
/// unlike `QueryConstraints`, which narrow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtraTerm {
    /// A word and the indexed words at most this many edits (1 or 2) away.
    Fuzzy(String, u8),
    /// A word's office synonyms at the same weight as the word.
    Synonyms(String),
}

/// `word~`, `word~2` → (word, distance); `word&` → word.
fn fuzzy_suffix(word: &str) -> Option<(&str, u8)> {
    let (base, tail) = word.rsplit_once('~')?;
    let distance = match tail {
        "" => 1,
        "1" => 1,
        "2" => 2,
        _ => return None,
    };
    (base.chars().filter(|c| c.is_alphanumeric()).count() >= 3).then_some((base, distance))
}

fn synonym_suffix(word: &str) -> Option<&str> {
    let base = word.strip_suffix('&')?;
    (base.chars().filter(|c| c.is_alphanumeric()).count() >= 2).then_some(base)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Phrase(String),
    Regex(String),
    LParen,
    RParen,
}

impl Token {
    fn raw(&self) -> &str {
        match self {
            Token::Word(w) | Token::Phrase(w) | Token::Regex(w) => w,
            Token::LParen => "(",
            Token::RParen => ")",
        }
    }

    fn as_text(&self) -> String {
        match self {
            Token::Word(w) => w.clone(),
            Token::Phrase(p) => format!("\"{p}\""),
            Token::Regex(_) | Token::LParen | Token::RParen => String::new(),
        }
    }
}

const MAX_REGEX_LEN: usize = 128;

/// `/pattern/` token: starts and ends with `/`, non-empty, bounded length,
/// no double-slash URL scheme (`http://`).
fn parse_regex_token(word: &str) -> Option<&str> {
    if word.len() < 3 || word.len() > MAX_REGEX_LEN + 2 {
        return None;
    }
    let inner = word.strip_prefix('/')?.strip_suffix('/')?;
    if inner.is_empty() || inner.starts_with('/') {
        return None;
    }
    Some(inner)
}

const MAX_NEAR: u32 = 100;

fn near_distance(word: &str) -> Option<u32> {
    let lower = word.to_lowercase();
    let (name, number) = lower.split_once('/')?;
    if !matches!(name, "w" | "near" | "yakın" | "yakin") {
        return None;
    }
    number.parse::<u32>().ok().filter(|&n| n > 0).map(|n| n.min(MAX_NEAR))
}

fn is_and(word: &str) -> bool {
    matches!(word, "VE" | "AND" | "&&")
}

fn is_or(word: &str) -> bool {
    matches!(word, "VEYA" | "OR" | "||")
}

fn is_not(word: &str) -> bool {
    matches!(word, "DEĞİL" | "DEGIL" | "NOT")
}

/// Splits into words and quoted phrases; a sign glued to a word or phrase
/// (`-kira`, `+"iki kelime"`) is returned with it.
fn lex(query: &str) -> Vec<(Option<char>, Token)> {
    let normalized: String = query.chars().map(|c| if matches!(c, '“' | '”' | '„' | '«' | '»') { '"' } else { c }).collect();
    let mut out = Vec::new();
    let mut chars = normalized.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '(' || c == ')' {
            chars.next();
            out.push((None, if c == '(' { Token::LParen } else { Token::RParen }));
            continue;
        }
        let mut sign = None;
        if c == '-' || c == '+' {
            chars.next();
            match chars.peek() {
                // A sign applies to a word, quote, regex or group, never to a number
                // ("-5 derece") or a lone dash.
                Some(&next) if next.is_alphabetic() || next == '"' || next == '/' || next == '(' => sign = Some(c),
                Some(&next) if !next.is_whitespace() => {
                    let mut word = String::from(c);
                    while let Some(&ch) = chars.peek() {
                        if ch.is_whitespace() || ch == '"' || ch == '(' || ch == ')' {
                            break;
                        }
                        word.push(ch);
                        chars.next();
                    }
                    out.push((None, Token::Word(word)));
                    continue;
                }
                _ => continue,
            }
        }
        if chars.peek() == Some(&'(') {
            chars.next();
            out.push((sign, Token::LParen));
            continue;
        }
        if chars.peek() == Some(&'"') {
            chars.next();
            let mut phrase = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '"' {
                    closed = true;
                    break;
                }
                phrase.push(ch);
            }
            let phrase = phrase.trim().to_string();
            if !phrase.is_empty() {
                // An unclosed quote reads as plain words, as before.
                if closed {
                    out.push((sign, Token::Phrase(phrase)));
                } else {
                    out.extend(phrase.split_whitespace().map(|w| (None, Token::Word(w.to_string()))));
                }
            }
            continue;
        }
        let mut word = String::new();
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() || ch == '"' || ch == '(' || ch == ')' {
                break;
            }
            word.push(ch);
            chars.next();
        }
        if !word.is_empty() {
            if let Some(pattern) = parse_regex_token(&word) {
                out.push((sign, Token::Regex(pattern.to_string())));
            } else {
                out.push((sign, Token::Word(word)));
            }
        }
    }
    out
}

fn has_wildcard(word: &str) -> bool {
    word.contains(['*', '?'])
}

/// The letters before the first wildcard (ranking still uses them).
fn wildcard_stem(word: &str) -> &str {
    word.split(['*', '?']).next().unwrap_or("")
}

fn has_balanced_parens(tokens: &[(Option<char>, Token)]) -> bool {
    let mut depth = 0i32;
    let mut saw = false;
    for (_, tok) in tokens {
        match tok {
            Token::LParen => {
                saw = true;
                depth += 1;
            }
            Token::RParen => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    saw && depth == 0
}

struct AstParser<'a> {
    tokens: &'a [(Option<char>, Token)],
    pos: usize,
    text: Vec<String>,
    extra: Vec<ExtraTerm>,
    regexes: Vec<String>,
}

impl<'a> AstParser<'a> {
    fn peek(&self) -> Option<&'a (Option<char>, Token)> {
        self.tokens.get(self.pos)
    }

    fn parse_or(&mut self) -> Option<BooleanExpr> {
        let mut items = vec![self.parse_and()?];
        while let Some((None, Token::Word(w))) = self.peek() {
            if !is_or(w) {
                break;
            }
            self.pos += 1;
            if let Some(next) = self.parse_and() {
                items.push(next);
            }
        }
        Some(if items.len() == 1 { items.pop().unwrap() } else { BooleanExpr::Or(items) })
    }

    fn parse_and(&mut self) -> Option<BooleanExpr> {
        let mut items = vec![self.parse_unary(false)?];
        loop {
            match self.peek() {
                None | Some((_, Token::RParen)) => break,
                Some((None, Token::Word(w))) if is_or(w) => break,
                Some((None, Token::Word(w))) if is_and(w) => {
                    self.pos += 1;
                    if let Some(next) = self.parse_unary(false) {
                        items.push(next);
                    }
                }
                _ => {
                    if let Some(next) = self.parse_unary(false) {
                        items.push(next);
                    } else {
                        break;
                    }
                }
            }
        }
        Some(if items.len() == 1 { items.pop().unwrap() } else { BooleanExpr::And(items) })
    }

    fn parse_unary(&mut self, negated: bool) -> Option<BooleanExpr> {
        if let Some((None, Token::Word(w))) = self.peek() {
            if is_not(w) {
                self.pos += 1;
                return self.parse_unary(!negated).map(|e| BooleanExpr::Not(Box::new(e)));
            }
        }
        if let Some((Some('-'), _)) = self.peek() {
            // Sign is handled inside parse_primary for this single atom/group.
            return self.parse_primary(true).map(|e| BooleanExpr::Not(Box::new(e)));
        }
        self.parse_primary(negated)
    }

    fn parse_primary(&mut self, negated: bool) -> Option<BooleanExpr> {
        let (sign, tok) = self.peek()?;
        let is_neg = negated || *sign == Some('-');
        match tok {
            Token::LParen => {
                self.pos += 1;
                let inner = self.parse_or();
                if matches!(self.peek(), Some((_, Token::RParen))) {
                    self.pos += 1;
                }
                inner
            }
            Token::RParen => None,
            Token::Regex(pattern) => {
                let pat = pattern.clone();
                self.pos += 1;
                if !is_neg {
                    push_unique(&mut self.regexes, pat.clone());
                }
                Some(BooleanExpr::Regex(pat))
            }
            Token::Phrase(phrase) => {
                let p = phrase.clone();
                self.pos += 1;
                if !is_neg {
                    self.text.push(format!("\"{p}\""));
                }
                Some(BooleanExpr::Phrase(p))
            }
            Token::Word(word) => {
                // Check field filter (`ad:kira`, `konu:"kira artışı"`).
                if let Some((name, value)) = word.split_once(':') {
                    if let Some(key) = field_key(name) {
                        let (value, used) = match (value.is_empty(), self.tokens.get(self.pos + 1)) {
                            (true, Some((None, Token::Phrase(phrase)))) => (phrase.clone(), 2),
                            _ => (value.to_string(), 1),
                        };
                        if let Some(filter) = field_filter(key, &value) {
                            self.pos += used;
                            return Some(BooleanExpr::Field(filter));
                        }
                    }
                }
                // Check proximity: `a YAKIN/5 b`.
                if let (Some((None, Token::Word(op))), Some((_, next))) =
                    (self.tokens.get(self.pos + 1), self.tokens.get(self.pos + 2))
                {
                    if let Some(distance) = near_distance(op) {
                        let left = word.clone();
                        let right = next.raw().to_string();
                        self.pos += 3;
                        if !is_neg {
                            self.text.push(left.clone());
                            self.text.push(right.clone());
                        }
                        return Some(BooleanExpr::Near(left, right, distance));
                    }
                }
                let w = word.clone();
                self.pos += 1;
                if let Some((base, dist)) = fuzzy_suffix(&w) {
                    if !is_neg {
                        self.extra.push(ExtraTerm::Fuzzy(base.to_string(), dist));
                        self.text.push(base.to_string());
                    }
                    return Some(BooleanExpr::Term(base.to_string()));
                }
                if let Some(base) = synonym_suffix(&w) {
                    if !is_neg {
                        self.extra.push(ExtraTerm::Synonyms(base.to_string()));
                        self.text.push(base.to_string());
                    }
                    return Some(BooleanExpr::Term(base.to_string()));
                }
                if has_wildcard(&w) {
                    let stem = wildcard_stem(&w);
                    if !is_neg && stem.chars().count() >= 2 {
                        self.text.push(stem.to_string());
                    }
                    return Some(BooleanExpr::Wildcard(w));
                }
                if !is_neg {
                    self.text.push(w.clone());
                }
                Some(BooleanExpr::Term(w))
            }
        }
    }
}

pub fn parse(query: &str) -> ParsedQuery {
    let tokens = lex(query);
    if has_balanced_parens(&tokens) {
        let mut parser = AstParser {
            tokens: &tokens,
            pos: 0,
            text: Vec::new(),
            extra: Vec::new(),
            regexes: Vec::new(),
        };
        if let Some(expr) = parser.parse_or() {
            let mut constraints = QueryConstraints { expr: Some(expr), ..QueryConstraints::default() };
            constraints.regexes = parser.regexes;
            return ParsedQuery { text: parser.text.join(" "), constraints, extra: parser.extra };
        }
    }
    let mut constraints = QueryConstraints::default();
    let mut extra: Vec<ExtraTerm> = Vec::new();
    let mut text: Vec<String> = Vec::new();
    let mut operator = false;
    let mut i = 0;
    // Whether the previous kept term must be required by a following VE.
    let mut last_kept: Option<Token> = None;
    let mut pending_and = false;
    let mut pending_not = false;
    while i < tokens.len() {
        let (sign, token) = &tokens[i];
        if matches!(token, Token::LParen | Token::RParen) {
            i += 1;
            continue;
        }
        let raw = token.raw();
        if let Token::Regex(pattern) = token {
            operator = true;
            let excluded = *sign == Some('-') || pending_not;
            pending_not = false;
            pending_and = false;
            if excluded {
                // Negated regex expressed as AST Not(Regex).
                let not_rx = BooleanExpr::Not(Box::new(BooleanExpr::Regex(pattern.clone())));
                constraints.expr = Some(match constraints.expr.take() {
                    Some(prev) => BooleanExpr::And(vec![prev, not_rx]),
                    None => not_rx,
                });
            } else {
                push_unique(&mut constraints.regexes, pattern.clone());
            }
            last_kept = None;
            i += 1;
            continue;
        }
        if sign.is_none() {
            if let Token::Word(word) = token {
                if is_and(word) {
                    operator = true;
                    if let Some(previous) = last_kept.take() {
                        push_unique(&mut constraints.required, required_text(&previous));
                    }
                    pending_and = true;
                    i += 1;
                    continue;
                }
                if is_or(word) {
                    operator = true;
                    pending_and = false;
                    i += 1;
                    continue;
                }
                if is_not(word) {
                    operator = true;
                    pending_not = true;
                    i += 1;
                    continue;
                }
                if let Some(distance) = near_distance(word) {
                    operator = true;
                    if let (Some(previous), Some((_, next))) = (last_kept.clone(), tokens.get(i + 1)) {
                        constraints.near.push((previous.raw().to_string(), next.raw().to_string(), distance));
                    }
                    i += 1;
                    continue;
                }
            }
        }
        let excluded = *sign == Some('-') || pending_not;
        let required = *sign == Some('+') || pending_and;
        if let Token::Word(word) = token {
            if let Some((name, value)) = word.split_once(':') {
                if let Some(key) = field_key(name) {
                    // `konu:"kira artışı"`: the quote is the next token.
                    let (value, used) = match (value.is_empty(), tokens.get(i + 1)) {
                        (true, Some((None, Token::Phrase(phrase)))) => (phrase.clone(), 2),
                        _ => (value.to_string(), 1),
                    };
                    if let Some(filter) = field_filter(key, &value) {
                        operator = true;
                        pending_not = false;
                        pending_and = false;
                        if excluded {
                            if !constraints.excluded_fields.contains(&filter) {
                                constraints.excluded_fields.push(filter);
                            }
                        } else if !constraints.fields.contains(&filter) {
                            constraints.fields.push(filter);
                        }
                        last_kept = None;
                        i += used;
                        continue;
                    }
                }
            }
        }
        pending_not = false;
        pending_and = false;
        if excluded {
            operator = true;
            push_unique(&mut constraints.excluded, raw.to_string());
            last_kept = None;
            i += 1;
            continue;
        }
        if let Token::Word(word) = token {
            if let Some((base, distance)) = fuzzy_suffix(word) {
                operator = true;
                if required {
                    push_unique(&mut constraints.required, base.to_string());
                }
                extra.push(ExtraTerm::Fuzzy(base.to_string(), distance));
                text.push(base.to_string());
                last_kept = Some(Token::Word(base.to_string()));
                i += 1;
                continue;
            }
            if let Some(base) = synonym_suffix(word) {
                operator = true;
                if required {
                    push_unique(&mut constraints.required, base.to_string());
                }
                extra.push(ExtraTerm::Synonyms(base.to_string()));
                text.push(base.to_string());
                last_kept = Some(Token::Word(base.to_string()));
                i += 1;
                continue;
            }
            if has_wildcard(word) {
                operator = true;
                if word.chars().filter(|c| c.is_alphanumeric()).count() >= 2 {
                    push_unique(&mut constraints.wildcards, word.clone());
                }
                let stem = wildcard_stem(word);
                if stem.chars().count() >= 2 {
                    text.push(stem.to_string());
                }
                last_kept = None;
                i += 1;
                continue;
            }
        }
        if required {
            operator = true;
            push_unique(&mut constraints.required, required_text(token));
        }
        text.push(token.as_text());
        last_kept = Some(token.clone());
        i += 1;
    }
    if !operator {
        return ParsedQuery { text: query.to_string(), constraints: QueryConstraints::default(), extra };
    }
    ParsedQuery { text: text.join(" "), constraints, extra }
}

fn required_text(token: &Token) -> String {
    token.raw().to_string()
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !value.trim().is_empty() && !list.contains(&value) {
        list.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_query_is_left_alone() {
        for query in ["kira sözleşmesi", "kira ve depozito", "\"kira bedeli\" 2024", "8.158,00 TL", "a-b"] {
            let parsed = parse(query);
            assert_eq!(parsed.text, query);
            assert!(parsed.constraints.is_empty(), "{query}");
        }
    }

    #[test]
    fn signs_and_capital_operators() {
        let parsed = parse("kira -depozito +sözleşme");
        assert_eq!(parsed.text, "kira sözleşme");
        assert_eq!(parsed.constraints.excluded, ["depozito"]);
        assert_eq!(parsed.constraints.required, ["sözleşme"]);

        let parsed = parse("kira VE depozito DEĞİL \"tahliye taahhüdü\"");
        assert_eq!(parsed.text, "kira depozito");
        assert_eq!(parsed.constraints.required, ["kira", "depozito"]);
        assert_eq!(parsed.constraints.excluded, ["tahliye taahhüdü"]);

        let parsed = parse("fatura VEYA makbuz NOT iptal");
        assert_eq!(parsed.text, "fatura makbuz");
        assert!(parsed.constraints.required.is_empty());
        assert_eq!(parsed.constraints.excluded, ["iptal"]);
    }

    #[test]
    fn proximity_and_wildcards() {
        let parsed = parse("kira YAKIN/5 bedel");
        assert_eq!(parsed.text, "kira bedel");
        assert_eq!(parsed.constraints.near, [("kira".to_string(), "bedel".to_string(), 5)]);
        assert_eq!(parse("apple w/3 pear").constraints.near, [("apple".to_string(), "pear".to_string(), 3)]);

        let parsed = parse("sözleş* dilek?e");
        assert_eq!(parsed.text, "sözleş dilek");
        assert_eq!(parsed.constraints.wildcards, ["sözleş*", "dilek?e"]);
    }

    #[test]
    fn fuzzy_and_synonym_suffixes() {
        let parsed = parse("şimşek~ muhasebe~2 kira&");
        assert_eq!(parsed.text, "şimşek muhasebe kira");
        assert!(parsed.constraints.is_empty());
        assert_eq!(
            parsed.extra,
            [
                ExtraTerm::Fuzzy("şimşek".into(), 1),
                ExtraTerm::Fuzzy("muhasebe".into(), 2),
                ExtraTerm::Synonyms("kira".into()),
            ]
        );
        // Too short, or not a distance: left as typed.
        assert_eq!(parse("ab~").extra, []);
        assert_eq!(parse("ab~5").text, "ab~5");
    }

    #[test]
    fn field_filters() {
        let parsed = parse("kira ad:sözleşme Klasör:Muhasebe tür:pdf,Word konu:\"kira artışı\" -klasör:yedek");
        assert_eq!(parsed.text, "kira");
        assert_eq!(
            parsed.constraints.fields,
            [
                FieldFilter::Text(FieldName::Name, "sözleşme".into()),
                FieldFilter::Text(FieldName::Folder, "Muhasebe".into()),
                FieldFilter::Kinds(vec![FileKind::Pdf, FileKind::Word]),
                FieldFilter::Text(FieldName::Title, "kira artışı".into()),
            ]
        );
        assert_eq!(parsed.constraints.excluded_fields, [FieldFilter::Text(FieldName::Folder, "yedek".into())]);

        let parsed = parse("tarih:03.2024 değişti:2023 kimden:ayse yazar:Mehmet");
        assert_eq!(parsed.text, "");
        assert_eq!(
            parsed.constraints.fields,
            [
                FieldFilter::TextDate(20240301, 20240331),
                FieldFilter::Modified(20230101, 20231231),
                FieldFilter::Text(FieldName::Sender, "ayse".into()),
                FieldFilter::Text(FieldName::Author, "Mehmet".into()),
            ]
        );
    }

    #[test]
    fn unknown_or_unreadable_fields_stay_words() {
        for query in ["saat:10", "http://ornek", "tarih:dün", "tür:fotokopi", "ad:"] {
            let parsed = parse(query);
            assert!(parsed.constraints.fields.is_empty(), "{query}: {parsed:?}");
            assert_eq!(parsed.text, query);
        }
    }

    #[test]
    fn stray_signs_and_unclosed_quotes_do_not_break_the_query() {
        for query in ["kira - depozito", "-\"kira bedeli", "sıcaklık -5 derece", "kira +"] {
            let parsed = parse(query);
            assert!(parsed.constraints.is_empty(), "{query}: {parsed:?}");
            assert_eq!(parsed.text, query);
        }
    }

    #[test]
    fn parenthesized_boolean_ast_and_regex_tokens() {
        let parsed = parse("(kira VEYA depozito) VE (2024 VEYA 2025) DEĞİL taslak");
        assert!(parsed.constraints.expr.is_some());
        assert_eq!(
            parsed.constraints.expr,
            Some(BooleanExpr::And(vec![
                BooleanExpr::Or(vec![BooleanExpr::Term("kira".into()), BooleanExpr::Term("depozito".into())]),
                BooleanExpr::Or(vec![BooleanExpr::Term("2024".into()), BooleanExpr::Term("2025".into())]),
                BooleanExpr::Not(Box::new(BooleanExpr::Term("taslak".into()))),
            ]))
        );
        assert!(parsed.text.contains("kira") && parsed.text.contains("depozito") && !parsed.text.contains("taslak"));

        let rx = parse("fatura /TR\\d{2}\\s?\\d{4}/ /E-\\d+-\\d+/");
        assert_eq!(rx.text, "fatura");
        assert_eq!(rx.constraints.regexes, [r"TR\d{2}\s?\d{4}", r"E-\d+-\d+"]);
        // Dates with slashes and URLs are not mistaken for regex tokens.
        let date = parse("12/03/2024 https://ornek.com/a");
        assert!(date.constraints.regexes.is_empty());
    }
}
