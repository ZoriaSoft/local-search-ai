//! Tantivy BM25 index with Turkish normalization.
//!
//! One Tantivy document per page. `text` uses Turkish lowercase tokens; `folded`
//! adds ASCII-folded tokens so `sozlesme` finds `sözleşme`. Results are grouped
//! per file (best page wins), matching the lab's per-document evaluation.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use parking_lot::RwLock;

use anyhow::{Context, Result};
use serde::Serialize;
use tantivy::collector::{Collector, SegmentCollector, TopDocs};
use tantivy::columnar::StrColumn;
use tantivy::query::{BooleanQuery, BoostQuery, FuzzyTermQuery, Occur, PhraseQuery, Query, RegexQuery, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TextFieldIndexing, TextOptions, Value,
    FAST, STORED, STRING,
};
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};
use tantivy::{
    doc, DocId, Index, IndexReader, IndexWriter, ReloadPolicy, Score, SegmentOrdinal, SegmentReader,
    TantivyDocument, Term,
};

use crate::model::{ExtractedDocument, FileKind};

/// How long `SearchIndex::writer` waits out a transiently held writer lock.
const WRITER_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
use crate::query::{BooleanExpr, ExtraTerm, FieldFilter, FieldName, QueryConstraints};
use crate::turkish::{ascii_fold, token_spans, tokenize, turkish_lower};

/// Bump whenever the schema or tokenization changes. An index written by
/// another version is discarded on open and rebuilt from the catalog, which
/// stores every page's text — no file is re-read and nothing is re-OCR'd.
/// 1: `path` became a fast field (exact distinct-file counts).
/// 2: `stem` field (Snowball Turkish stems, ASCII-folded).
/// 3: combining marks stay with their base before NFC normalization.
/// 4: field search (`name`, `folder`, `author`, `title`, `sender`,
///    `recipient`) and the dates written on each page (`dates`).
/// 5: `page` becomes a fast field so `search_counted` resolves path + page
///    from mmap'd columnar data instead of reading stored documents from disk.
pub const SCHEMA_VERSION: u32 = 5;
const VERSION_FILE: &str = "arsiv-schema-version";
const PATH_FIELD: &str = "path";

const TURKISH: &str = "turkish";
const TURKISH_FOLDED: &str = "turkish_folded";
const TURKISH_STEM: &str = "turkish_stem";
/// Folded-field matches score below exact Turkish matches.
const FOLDED_BOOST: f32 = 0.6;
/// Query-term stems stripped of one Turkish suffix rank below folded matches.
const STEM_BOOST: f32 = 0.4;
/// Terms continuing a query term (Turkish suffixes attach at the end) rank low.
const PREFIX_BOOST: f32 = 0.25;
/// One-edit typo variants rank below prefix matches.
const TYPO_BOOST: f32 = 0.15;
/// Prefix matching is unsafe below 4 letters (`ev` would eat `evrak`).
const MIN_PREFIX_LEN: usize = 4;
/// A stripped stem must keep at least this many letters to be trusted.
const MIN_STEM_LEN: usize = 4;

/// Folded query-side suffixes, longest first so `si` wins over `i`.
/// Vowel-harmony alternates collapse under folding (ı→i, ü→u), so one
/// spelling per shape suffices. Stems are approximate by design; ranking
/// keeps exact matches on top and the evaluation set decides the cut.
const SUFFIXES: &[&str] = &[
    "lariniz", "leriniz", "larimiz", "lerimiz", "lardan", "lerden", "larinda", "lerinde",
    "sindan", "sinden", "sinda", "sinde", "sina", "sine", "sini", "sinin",
    "mizdan", "mizden", "mizda", "mizde", "miza", "mize", "mizi", "mizin",
    "nizdan", "nizden", "nizda", "nizde", "niza", "nize", "nizi", "nizin",
    "umuz", "unuz", "iniz", "imiz", "inin", "unun",
    "lara", "lere", "lari", "leri", "larin", "lerin", "larim", "lerim",
    "ndan", "nden", "nda", "nde", "nin", "nun",
    "dan", "den", "tan", "ten", "yla", "yle",
    "ina", "ine", "una", "une", "cen",
    "li", "lu", "siz", "suz",
    "la", "le", "ya", "ye", "na", "ne",
    "si", "su", "sa", "se", "ci", "cu",
    "in", "un",
    "a", "e", "i", "u",
];

/// `sozlesmesi` -> `sozlesme`: strip at most one suffix, keeping a real stem.
/// Operates on the folded form so ı/i/u/ü alternations collapse.
fn stem_variants(folded: &str) -> Vec<String> {
    let mut out = Vec::new();
    for suffix in SUFFIXES {
        if let Some(head) = folded.strip_suffix(suffix) {
            let head = head.trim_end_matches(['\'', '’']);
            if head.chars().count() >= MIN_STEM_LEN && !out.iter().any(|v| v == head) {
                out.push(head.to_string());
            }
        }
    }
    out
}

/// English inflections stripped query-side, so an English query meets the
/// base form its documents use: `invoices`→`invoice`, `companies`→`company`,
/// `approved`→`approve`/`approv`, `processing`→`process`. Like the Turkish
/// list it runs on the folded term, keeps at least `MIN_STEM_LEN` letters
/// and ranks as a stem; Turkish words seldom end this way (`-us`/`-is`/`-ss`
/// endings such as `otobus`, `giris` are left alone).
fn english_variants(folded: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |head: String| {
        if head.chars().count() >= MIN_STEM_LEN && head != folded && !out.contains(&head) {
            out.push(head);
        }
    };
    if let Some(head) = folded.strip_suffix("ies") {
        push(format!("{head}y"));
    }
    if let Some(head) = folded.strip_suffix("es") {
        push(head.to_string());
    }
    if let Some(head) = folded.strip_suffix('s') {
        if !["ss", "us", "is"].iter().any(|end| folded.ends_with(end)) {
            push(head.to_string());
        }
    }
    if let Some(head) = folded.strip_suffix("ed") {
        push(format!("{head}e"));
        push(head.to_string());
    }
    if let Some(head) = folded.strip_suffix("ing") {
        push(head.to_string());
    }
    out
}

/// Folded term form used by index and query: apostrophes dropped so
/// `Ankara'da` and `ankarada` meet in the same term.
/// Field-search text: folded words, no positions (only "starts with" is asked).
fn field_options() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default().set_tokenizer(TURKISH_FOLDED).set_index_option(IndexRecordOption::WithFreqs),
    )
}

pub(crate) fn folded_term(term: &str) -> String {
    ascii_fold(term).replace(['\'', '’'], "")
}

/// Snowball Turkish stem of a Turkish-lowercased term, ASCII-folded so
/// diacritic-free queries meet it. After an apostrophe everything is
/// inflection (`Ankara'nın`), so only the head is stemmed — exactly like the
/// bare query `ankara`.
pub fn stem_term(lower: &str) -> String {
    let head = lower.split(['\'', '’']).next().unwrap_or(lower);
    let stemmer = rust_stemmers::Stemmer::create(rust_stemmers::Algorithm::Turkish);
    folded_term(&stemmer.stem(head))
}

/// Query-time matching switches. The defaults are the measured production
/// configuration (measured on the lab corpus); eval flips them for A/B runs.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchOptions {
    /// Prefix continuation, single-suffix stems and one-edit typos.
    pub expand: bool,
    /// The hand-written single-suffix stem clauses (part of `expand`).
    pub legacy_stems: bool,
    /// Boost of the Snowball `stem` field clause; 0 disables it.
    pub stem_boost: f32,
    /// Bonus for multi-word queries whose words all occur, in order, within
    /// `phrase_slop` positions of each other; 0 disables it.
    pub phrase_boost: f32,
    pub phrase_slop: u32,
    /// The same bonus per adjacent word pair, so long queries ("firma adı +
    /// konu") still earn partial credit; 0 disables it.
    pub pair_boost: f32,
    /// Boost of office synonyms (`synonyms.txt`) added to the query; 0 = off.
    pub synonym_boost: f32,
}

/// Lab-measured (2026-10-14): each value is the best of
/// its A/B sweep that lowered no aggregate metric.
impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            expand: true,
            legacy_stems: true,
            // Tiny on purpose: the clause is for recall (inflections the
            // suffix list misses); larger boosts reorder exact hits.
            stem_boost: 0.02,
            phrase_boost: 1.0,
            phrase_slop: 1,
            pair_boost: 0.4,
            synonym_boost: 0.8,
        }
    }
}

/// Hand-written office synonym groups (Turkish-lowercased), parsed once.
fn synonym_groups() -> &'static [Vec<String>] {
    static GROUPS: OnceLock<Vec<Vec<String>>> = OnceLock::new();
    GROUPS.get_or_init(|| parse_synonym_lines(include_str!("synonyms.txt")))
}

/// User-editable corporate synonym groups (Settings + shared `.zoria-index/sozluk.txt`).
fn custom_synonym_store() -> &'static RwLock<Vec<Vec<String>>> {
    static CUSTOM: OnceLock<RwLock<Vec<Vec<String>>>> = OnceLock::new();
    CUSTOM.get_or_init(|| RwLock::new(Vec::new()))
}

pub fn parse_synonym_lines(text: &str) -> Vec<Vec<String>> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.split(',').map(|w| turkish_lower(w.trim())).filter(|w| !w.is_empty()).collect())
        .filter(|group: &Vec<String>| group.len() > 1)
        .collect()
}

/// Replaces the active custom corporate synonym groups (takes effect immediately).
pub fn set_custom_synonyms(text: &str) {
    *custom_synonym_store().write() = parse_synonym_lines(text);
}

/// The other members of every synonym group (built-in + custom) containing `term`.
/// Inflected queries (`faturası`, `faturaları`) are reduced with the single-suffix
/// stripper; Snowball stems are too irregular for lookup (`fatura`→`fatur`
/// but `faturaları`→`fatura`).
pub fn synonyms_of(term: &str) -> Vec<String> {
    let folded = folded_term(term);
    let mut forms = stem_variants(&folded);
    forms.push(folded);
    let mut out = Vec::new();
    let custom = custom_synonym_store().read();
    for group in synonym_groups().iter().chain(custom.iter()) {
        let hit = group.iter().any(|w| forms.contains(&folded_term(w)));
        if hit {
            for word in group {
                if !forms.contains(&folded_term(word)) && !out.contains(word) {
                    out.push(word.clone());
                }
            }
        }
    }
    out
}

/// Compiles a user `/regex/` pattern with strict memory/DFA bounds so a
/// pathological pattern can never stall search.
pub fn compile_safe_regex(pattern: &str) -> Option<regex::Regex> {
    if pattern.is_empty() || pattern.len() > 128 {
        return None;
    }
    regex::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .dfa_size_limit(1 << 20)
        .build()
        .ok()
}

/// True when a regex pattern only matches single alphanumeric tokens (no
/// whitespace, hyphen, slash, or dot separators) so Tantivy's `RegexQuery`
/// can evaluate it directly on the inverted index.
pub fn regex_is_single_token(pattern: &str) -> bool {
    !pattern.contains([' ', '\t', '-', '/', '.', ',', ':'])
        && !pattern.contains("\\s")
        && !pattern.contains("\\W")
        && !pattern.contains("\\D")
}

/// Quote-aware segments of a query: `(unquoted, quoted)`, with straight and
/// curly double quotes normalised to `"` and a trailing unclosed quote treated
/// as unquoted text. Quoted parts are required phrases (`quoted_phrases`);
/// unquoted parts can still carry exact requirements of their own
/// (`digit_part_clauses`).
fn quote_segments(query: &str) -> (Vec<String>, Vec<String>) {
    let normalized: String = query.chars().map(|c| if matches!(c, '“' | '”' | '„' | '«' | '»') { '"' } else { c }).collect();
    let parts: Vec<&str> = normalized.split('"').collect();
    // Odd-indexed parts are inside quotes; a trailing unclosed one is not.
    let closed = if parts.len() % 2 == 0 { parts.len() - 1 } else { parts.len() };
    let mut unquoted: Vec<String> = parts[..closed].iter().step_by(2).map(|s| s.to_string()).collect();
    if closed < parts.len() {
        unquoted.push(parts[closed].to_string());
    }
    let quoted = parts[..closed].iter().skip(1).step_by(2).map(|s| s.to_string()).collect();
    (unquoted, quoted)
}

/// Quoted parts of a query (`"kira sözleşmesi"`): each must occur as an exact
/// phrase (diacritic-insensitive, apostrophes folded). Straight and curly
/// double quotes are accepted; an unclosed quote is ignored.
pub fn quoted_phrases(query: &str) -> Vec<Vec<String>> {
    quote_segments(query)
        .1
        .into_iter()
        .map(|part| tokenize(&part).into_iter().map(|(s, e)| folded_term(&turkish_lower(&part[s..e]))).collect::<Vec<_>>())
        .filter(|tokens: &Vec<String>| !tokens.is_empty())
        .collect()
}

/// Required clauses for all-digit space-separated query parts (amounts
/// `8.158,00`, dates `13.11.2024`, document numbers `2031/4417`, plate
/// numbers `37`/`955`): the default tokenizer splits such a part into
/// pieces (`9.731,45` → `9 731 45`) that BM25 then matches independently,
/// so a page holding the pieces anywhere — never adjacent — ranked as a
/// hit. A numeric part must instead occur the way the user wrote it:
/// several digits as a slop-0 phrase on `folded` (any separator, no
/// interleaved word), a single one as a term. Letter parts next to them
/// (`TL`, `TEST`) stay optional `Should`s.
///
/// Parts whose sub-tokens include letters (`ÖR-CAHNFY-27454`,
/// `TC-2024-8871`) get no clause: the lab measured a strict phrase here
/// costs numeric recall (OCR corrupts code letters, `OGĞRDN`→`OGĞRODN`,
/// `O`→`0`), and a required digit run alone still loses codes OCR broke
/// numerically (`66337`→`66VT`). Their rare letter tokens already
/// discriminate, so they keep the plain OR.
/// The boost is 0: the clause only filters which pages may hit, it does
/// not re-score the ones that do.
/// Parsed numeric requirements shared by page queries and filename fallback.
/// A multipart amount/date must keep its tokens adjacent. Filenames retain
/// their established single-number substring match (`2023` in `20231117`).
pub(crate) struct NumericRequirements {
    runs: Vec<Vec<String>>,
}

impl NumericRequirements {
    pub(crate) fn new(query: &str) -> Self {
        let mut runs = Vec::new();
        for segment in quote_segments(query).0 {
            for part in segment.split_whitespace() {
                if !part.bytes().any(|b| b.is_ascii_digit()) {
                    continue;
                }
                let terms: Vec<String> = token_spans(part)
                    .map(|(s, e)| folded_term(&turkish_lower(&part[s..e])))
                    .collect();
                if !terms.is_empty() && terms.iter().all(|t| t.bytes().all(|b| b.is_ascii_digit())) {
                    runs.push(terms);
                }
            }
        }
        Self { runs }
    }

    #[cfg(test)]
    fn matches(&self, text: &str) -> bool {
        self.matches_runs(text, false)
    }

    pub(crate) fn matches_filename(&self, name: &str) -> bool {
        self.matches_runs(name, true)
    }

    fn matches_runs(&self, text: &str, multipart_only: bool) -> bool {
        self.runs.iter().filter(|run| !multipart_only || run.len() > 1).all(|run| {
            token_spans(text).any(|(start, end)| {
                if !numeric_token_matches(&text[start..end], &run[0]) {
                    return false;
                }
                let tail = &text[end..];
                let mut following = token_spans(tail);
                run[1..].iter().all(|required| {
                    following.next().is_some_and(|(s, e)| numeric_token_matches(&tail[s..e], required))
                })
            })
        })
    }
}

fn numeric_token_matches(token: &str, required: &str) -> bool {
    token.chars().filter(|&ch| !matches!(ch, '\'' | '’')).eq(required.chars())
}

fn digit_part_clauses(query: &str, folded: Field) -> Vec<Box<dyn Query>> {
    NumericRequirements::new(query).runs.into_iter().map(|terms| {
        let clause: Box<dyn Query> = if terms.len() == 1 {
            Box::new(TermQuery::new(Term::from_field_text(folded, &terms[0]), IndexRecordOption::Basic))
        } else {
            Box::new(PhraseQuery::new(terms.iter().map(|t| Term::from_field_text(folded, t)).collect()))
        };
        Box::new(BoostQuery::new(clause, 0.0)) as Box<dyn Query>
    }).collect()
}

/// Folded query tokens in order, duplicates kept (for proximity).
fn folded_sequence(query: &str) -> Vec<String> {
    tokenize(query).into_iter().map(|(s, e)| folded_term(&turkish_lower(&query[s..e]))).collect()
}

/// Escapes the folded term for use as a regex literal (terms are lowercase
/// alphanumerics, but `+`/`(`-style chars could sneak through `is_word`).
fn regex_syntax_escape(term: &str) -> String {
    term.chars()
        .flat_map(|c| {
            if c.is_alphanumeric() {
                vec![c]
            } else {
                vec!['\\', c]
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
enum TokenForm {
    Lower,
    Folded,
    Stem,
}

#[derive(Clone)]
struct TurkishTokenizer {
    form: TokenForm,
}

struct TurkishStream {
    tokens: Vec<Token>,
    index: usize,
}

impl Tokenizer for TurkishTokenizer {
    type TokenStream<'a> = TurkishStream;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> TurkishStream {
        let tokens = tokenize(text)
            .into_iter()
            .enumerate()
            .map(|(position, (start, end))| {
                let lower = turkish_lower(&text[start..end]);
                Token {
                    offset_from: start,
                    offset_to: end,
                    position,
                    text: match self.form {
                        TokenForm::Lower => lower,
                        TokenForm::Folded => folded_term(&lower),
                        TokenForm::Stem => stem_term(&lower),
                    },
                    position_length: 1,
                }
            })
            .collect();
        TurkishStream { tokens, index: 0 }
    }
}

impl TokenStream for TurkishStream {
    fn advance(&mut self) -> bool {
        self.index += 1;
        self.index <= self.tokens.len()
    }
    fn token(&self) -> &Token {
        &self.tokens[self.index - 1]
    }
    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.index - 1]
    }
}

/// Query terms exactly as the indexers produce them.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut seen = Vec::new();
    for (s, e) in tokenize(query) {
        let term = turkish_lower(&query[s..e]);
        if !seen.contains(&term) {
            seen.push(term);
        }
    }
    seen
}

#[derive(Clone, Copy)]
struct Fields {
    path: Field,
    page: Field,
    kind: Field,
    modified: Field,
    text: Field,
    folded: Field,
    stem: Field,
    name: Field,
    folder: Field,
    author: Field,
    title: Field,
    sender: Field,
    recipient: Field,
    /// `YYYYMMDD` of every date written on the page.
    dates: Field,
}

pub struct SearchIndex {
    index: Index,
    reader: IndexReader,
    fields: Fields,
    options: RwLock<SearchOptions>,
    /// The on-disk index was from another schema version and was discarded.
    discarded_stale: bool,
}

/// Ranked best-page hits for the requested window plus the exact number of
/// distinct files matching the query and filters.
#[derive(Clone, Debug)]
pub struct SearchResults {
    pub hits: Vec<PageHit>,
    pub total_files: usize,
    /// Every distinct file the query matched (not just the window) — the
    /// hybrid fusion uses it to tell vector-only hits from buried BM25 ones.
    pub matched_paths: HashSet<String>,
}

/// Collects the distinct `path` values of matching pages (one file has many
/// page documents, so a plain Count over-counts).
struct DistinctPaths;

struct DistinctPathsInSegment {
    column: Option<StrColumn>,
    ords: HashSet<u64>,
}

impl Collector for DistinctPaths {
    type Fruit = HashSet<String>;
    type Child = DistinctPathsInSegment;

    fn for_segment(&self, _: SegmentOrdinal, segment: &SegmentReader) -> tantivy::Result<Self::Child> {
        Ok(DistinctPathsInSegment { column: segment.fast_fields().str(PATH_FIELD)?, ords: HashSet::new() })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, fruits: Vec<HashSet<String>>) -> tantivy::Result<HashSet<String>> {
        Ok(fruits.into_iter().flatten().collect())
    }
}

impl SegmentCollector for DistinctPathsInSegment {
    type Fruit = HashSet<String>;

    fn collect(&mut self, doc: DocId, _: Score) {
        if let Some(column) = &self.column {
            self.ords.extend(column.term_ords(doc));
        }
    }

    fn harvest(self) -> HashSet<String> {
        let Some(column) = self.column else { return HashSet::new() };
        let mut out = HashSet::with_capacity(self.ords.len());
        for ord in self.ords {
            let mut path = String::new();
            if column.ord_to_str(ord, &mut path).unwrap_or(false) {
                out.insert(path);
            }
        }
        out
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageHit {
    pub path: String,
    pub page: usize,
    pub score: f32,
}

#[derive(Clone, Debug)]
pub struct SearchFilter<'a> {
    pub kinds: &'a [FileKind],
    pub modified_after: Option<i64>,
    pub modified_before: Option<i64>,
    /// Operator terms that widen the match (`word~`, `word&`).
    pub extra: &'a [ExtraTerm],
}

impl SearchIndex {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let version = std::fs::read_to_string(dir.join(VERSION_FILE))
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok());
        let discarded_stale = dir.join("meta.json").exists() && version != Some(SCHEMA_VERSION);
        if discarded_stale {
            for entry in std::fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path)?;
                } else {
                    std::fs::remove_file(&path)?;
                }
            }
        }
        let text_options = |tokenizer: &str| {
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer(tokenizer)
                    .set_index_option(IndexRecordOption::WithFreqsAndPositions),
            )
        };
        let mut builder = Schema::builder();
        let fields = Fields {
            path: builder.add_text_field(PATH_FIELD, STRING | STORED | FAST),
            page: builder.add_u64_field("page", STORED | FAST),
            kind: builder.add_text_field("kind", STRING | STORED),
            modified: builder.add_i64_field(
                "modified",
                NumericOptions::default().set_indexed().set_fast().set_stored(),
            ),
            text: builder.add_text_field("text", text_options(TURKISH)),
            folded: builder.add_text_field("folded", text_options(TURKISH_FOLDED)),
            stem: builder.add_text_field("stem", text_options(TURKISH_STEM)),
            name: builder.add_text_field("name", field_options()),
            folder: builder.add_text_field("folder", field_options()),
            author: builder.add_text_field("author", field_options()),
            title: builder.add_text_field("title", field_options()),
            sender: builder.add_text_field("sender", field_options()),
            recipient: builder.add_text_field("recipient", field_options()),
            dates: builder.add_i64_field("dates", NumericOptions::default().set_indexed()),
        };
        let schema = builder.build();
        let directory = tantivy::directory::MmapDirectory::open(dir)?;
        let index = Index::open_or_create(directory, schema).context("Cannot open search index")?;
        index.tokenizers().register(TURKISH, TurkishTokenizer { form: TokenForm::Lower });
        index.tokenizers().register(TURKISH_FOLDED, TurkishTokenizer { form: TokenForm::Folded });
        index.tokenizers().register(TURKISH_STEM, TurkishTokenizer { form: TokenForm::Stem });
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        std::fs::write(dir.join(VERSION_FILE), SCHEMA_VERSION.to_string())?;
        Ok(Self { index, reader, fields, options: RwLock::new(SearchOptions::default()), discarded_stale })
    }

    /// True when `open` threw away an index from another schema version; the
    /// caller must re-add every document (the engine does so from the catalog).
    pub fn discarded_stale(&self) -> bool {
        self.discarded_stale
    }

    /// The single index writer. Tantivy's writer lock is an `flock` on
    /// `.tantivy-writer.lock`; on Unix a child process being spawned at that
    /// moment (Tesseract, any `Command`) holds a copy of the descriptor until
    /// its `exec`, so the lock can outlive the dropped writer for a few
    /// milliseconds. `LockBusy` is therefore retried for up to 2 s before it
    /// is reported; a writer really held elsewhere still fails.
    pub fn writer(&self) -> Result<IndexWriter> {
        let deadline = std::time::Instant::now() + WRITER_LOCK_WAIT;
        loop {
            match self.index.writer(100_000_000) {
                Err(tantivy::TantivyError::LockFailure(tantivy::directory::error::LockError::LockBusy, _))
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return Ok(result?),
            }
        }
    }

    pub fn reload(&self) -> Result<()> {
        Ok(self.reader.reload()?)
    }

    pub fn delete_path(&self, writer: &IndexWriter, path: &str) {
        writer.delete_term(Term::from_field_text(self.fields.path, path));
    }

    pub fn add(&self, writer: &IndexWriter, path: &str, modified: i64, document: &ExtractedDocument) -> Result<()> {
        self.delete_path(writer, path);
        let fields = crate::fields::doc_fields(path, document);
        // Failed pages carry no text; the catalog keeps them for the UI.
        for page in document.pages.iter().filter(|p| !p.is_failed()) {
            let mut doc = doc!(
                self.fields.path => path,
                self.fields.page => page.index as u64,
                self.fields.kind => document.kind.as_str(),
                self.fields.modified => modified,
                self.fields.text => page.text.as_str(),
                self.fields.folded => page.text.as_str(),
                self.fields.stem => page.text.as_str(),
                self.fields.name => fields.name.as_str(),
                self.fields.folder => fields.folder.as_str(),
            );
            for (field, values) in [
                (self.fields.author, &fields.author),
                (self.fields.title, &fields.title),
                (self.fields.sender, &fields.sender),
                (self.fields.recipient, &fields.recipient),
            ] {
                for value in values {
                    doc.add_text(field, value);
                }
            }
            for date in crate::dates::find_dates(&page.text) {
                doc.add_i64(self.fields.dates, date);
            }
            writer.add_document(doc)?;
        }
        Ok(())
    }

    pub fn page_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }
    /// Enables/disables inflection expansion (stem + prefix clauses).
    pub fn set_expansion(&self, enabled: bool) {
        self.options.write().expand = enabled;
    }

    pub fn options(&self) -> SearchOptions {
        *self.options.read()
    }

    pub fn set_options(&self, options: SearchOptions) {
        *self.options.write() = options;
    }

    /// BM25 OR-query over Turkish + folded fields; best page per file, ranked.
    /// With expansion on, each query term also matches its single-suffix stem
    /// (`sözleşmesi`→`sözleşme`) and indexed terms that continue it
    /// (`sözleşme`→`sözleşmesi/sözleşmenin/…`), all on the folded field.
    pub fn search(&self, query: &str, filter: &SearchFilter, max_files: usize) -> Result<Vec<PageHit>> {
        Ok(self.search_counted(query, filter, max_files)?.hits)
    }

    /// A word and its inflections on the folded field: strict prefix for
    /// ≥4 letters (Turkish suffixes attach at the end), exact otherwise.
    fn word_forms(&self, folded: &str) -> Box<dyn Query> {
        if folded.chars().count() >= MIN_PREFIX_LEN {
            if let Ok(query) = RegexQuery::from_pattern(&format!("{}.*", regex_syntax_escape(folded)), self.fields.folded) {
                return Box::new(query);
            }
        }
        Box::new(TermQuery::new(Term::from_field_text(self.fields.folded, folded), IndexRecordOption::WithFreqs))
    }

    /// The clauses shared by ranked search and exact file counts. Keeping
    /// them together makes coverage count the same matches as normal search.
    fn matching_query(&self, query: &str, filter: &SearchFilter) -> Option<BooleanQuery> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return None;
        }
        let options = self.options();
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for term in &terms {
            clauses.push((
                Occur::Should,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.fields.text, term),
                    IndexRecordOption::WithFreqs,
                )),
            ));
            let folded = folded_term(term);
            clauses.push((
                Occur::Should,
                Box::new(BoostQuery::new(
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.fields.folded, &folded),
                        IndexRecordOption::WithFreqs,
                    )),
                    FOLDED_BOOST,
                )),
            ));
            if options.stem_boost > 0.0 {
                clauses.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        Box::new(TermQuery::new(
                            Term::from_field_text(self.fields.stem, &stem_term(term)),
                            IndexRecordOption::WithFreqs,
                        )),
                        options.stem_boost,
                    )),
                ));
            }
            if options.expand {
                // Strict prefix (edit-free): `kira` reaches `kirası` but never `kiraz`.
                // Applied to the term AND each stem so `sözleşmesi` (stem
                // `sözleşme`) still finds `sözleşmenin`.
                let mut bases = vec![folded.clone()];
                if options.legacy_stems {
                    for variant in stem_variants(&folded).into_iter().chain(english_variants(&folded)) {
                        if !bases.contains(&variant) {
                            bases.push(variant);
                        }
                    }
                }
                for base in bases {
                    clauses.push((
                        Occur::Should,
                        Box::new(BoostQuery::new(
                            Box::new(TermQuery::new(
                                Term::from_field_text(self.fields.folded, &base),
                                IndexRecordOption::WithFreqs,
                            )),
                            STEM_BOOST,
                        )),
                    ));
                    if base.chars().count() >= MIN_PREFIX_LEN {
                        let pattern = format!("{}.*", regex_syntax_escape(&base));
                        if let Ok(query) = RegexQuery::from_pattern(&pattern, self.fields.folded) {
                            clauses.push((
                                Occur::Should,
                                Box::new(BoostQuery::new(Box::new(query), PREFIX_BOOST)),
                            ));
                        }
                    }
                }
                // One-edit typo tolerance on the folded term, ranked lowest.
                if folded.chars().count() >= 5 {
                    clauses.push((
                        Occur::Should,
                        Box::new(BoostQuery::new(
                            Box::new(FuzzyTermQuery::new(
                                Term::from_field_text(self.fields.folded, &folded),
                                1,
                                true,
                            )),
                            TYPO_BOOST,
                        )),
                    ));
                }
            }
        }
        if options.synonym_boost > 0.0 {
            let mut added: Vec<String> = Vec::new();
            for term in &terms {
                for synonym in synonyms_of(term) {
                    let folded = folded_term(&synonym);
                    if terms.iter().any(|t| folded_term(t) == folded) || added.contains(&folded) {
                        continue;
                    }
                    clauses.push((Occur::Should, Box::new(BoostQuery::new(self.word_forms(&folded), options.synonym_boost))));
                    added.push(folded);
                }
            }
        }
        for extra in filter.extra {
            match extra {
                ExtraTerm::Fuzzy(word, distance) => {
                    for term in Self::part_terms(word) {
                        clauses.push((
                            Occur::Should,
                            Box::new(FuzzyTermQuery::new(
                                Term::from_field_text(self.fields.folded, &term),
                                (*distance).clamp(1, 2),
                                true,
                            )),
                        ));
                    }
                }
                ExtraTerm::Synonyms(word) => {
                    for term in Self::part_terms(word) {
                        for synonym in synonyms_of(&term) {
                            clauses.push((Occur::Should, self.word_forms(&folded_term(&turkish_lower(&synonym)))));
                        }
                    }
                }
            }
        }
        let sequence = folded_sequence(query);
        let mut proximity: Vec<(&[String], f32)> = Vec::new();
        if options.phrase_boost > 0.0 && sequence.len() >= 2 {
            proximity.push((&sequence[..], options.phrase_boost));
        }
        if options.pair_boost > 0.0 && sequence.len() >= 3 {
            proximity.extend(sequence.windows(2).map(|pair| (pair, options.pair_boost)));
        }
        for (words, boost) in proximity {
            let terms = words.iter().map(|t| Term::from_field_text(self.fields.folded, t)).collect();
            let mut phrase = PhraseQuery::new(terms);
            phrase.set_slop(options.phrase_slop);
            clauses.push((Occur::Should, Box::new(BoostQuery::new(Box::new(phrase), boost))));
        }
        let text_query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
        let mut must: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, text_query)];
        for phrase in quoted_phrases(query) {
            let mut terms: Vec<Term> = phrase.iter().map(|t| Term::from_field_text(self.fields.folded, t)).collect();
            let required: Box<dyn Query> = if terms.len() == 1 {
                Box::new(TermQuery::new(terms.remove(0), IndexRecordOption::Basic))
            } else {
                Box::new(PhraseQuery::new(terms))
            };
            must.push((Occur::Must, required));
        }
        for clause in digit_part_clauses(query, self.fields.folded) {
            must.push((Occur::Must, clause));
        }
        if !filter.kinds.is_empty() {
            let kinds = filter
                .kinds
                .iter()
                .map(|k| {
                    (
                        Occur::Should,
                        Box::new(TermQuery::new(
                            Term::from_field_text(self.fields.kind, k.as_str()),
                            IndexRecordOption::Basic,
                        )) as Box<dyn Query>,
                    )
                })
                .collect();
            must.push((Occur::Must, Box::new(BooleanQuery::new(kinds))));
        }
        if filter.modified_after.is_some() || filter.modified_before.is_some() {
            let lower = filter.modified_after.unwrap_or(i64::MIN);
            let upper = filter.modified_before.unwrap_or(i64::MAX);
            must.push((
                Occur::Must,
                Box::new(tantivy::query::RangeQuery::new(
                    std::ops::Bound::Included(Term::from_field_i64(self.fields.modified, lower)),
                    std::ops::Bound::Included(Term::from_field_i64(self.fields.modified, upper)),
                )),
            ));
        }
        Some(BooleanQuery::new(must))
    }

    /// One required/excluded part (a word with its inflections, or an exact
    /// phrase) as a query on the folded field.
    fn part_query(&self, part: &str) -> Option<Box<dyn Query>> {
        let mut terms = Self::part_terms(part);
        match terms.len() {
            0 => None,
            1 => Some(self.word_forms(&terms.remove(0))),
            _ => Some(Box::new(PhraseQuery::new(terms.iter().map(|t| Term::from_field_text(self.fields.folded, t)).collect()))),
        }
    }

    fn part_terms(part: &str) -> Vec<String> {
        tokenize(part).into_iter().map(|(s, e)| folded_term(&turkish_lower(&part[s..e]))).filter(|t| !t.is_empty()).collect()
    }

    /// `kir*`, `dilek?e` as a regex over folded words.
    fn wildcard_query(&self, pattern: &str) -> Option<Box<dyn Query>> {
        let mut regex = String::new();
        let mut literal = String::new();
        let flush = |literal: &mut String, regex: &mut String| {
            if !literal.is_empty() {
                regex.push_str(&regex_syntax_escape(&folded_term(&turkish_lower(literal))));
                literal.clear();
            }
        };
        for ch in pattern.chars() {
            match ch {
                '*' => {
                    flush(&mut literal, &mut regex);
                    regex.push_str(".*");
                }
                '?' => {
                    flush(&mut literal, &mut regex);
                    regex.push('.');
                }
                c if c.is_alphanumeric() => literal.push(c),
                _ => {}
            }
        }
        flush(&mut literal, &mut regex);
        RegexQuery::from_pattern(&regex, self.fields.folded).ok().map(|q| Box::new(q) as Box<dyn Query>)
    }

    /// Document-level operator constraints (`crate::query`): the files every
    /// positive constraint allows (`None` when there is none) and the files
    /// an excluded part rules out. A file is one or more page documents, so
    /// "must not contain" holds for the whole file, as in dtSearch.
    ///
    /// Multi-token regexes (e.g. `/E-\d+-\d+/`, `/TR\d{2}\s?\d{4}/`) are
    /// evaluated via `regex_eval` (supplied by the engine over catalog text).
    pub fn constraint_paths(&self, constraints: &QueryConstraints) -> Result<(Option<HashSet<String>>, HashSet<String>)> {
        self.constraint_paths_with(constraints, &|_| Ok(HashSet::new()))
    }

    pub fn constraint_paths_with(
        &self,
        constraints: &QueryConstraints,
        regex_eval: &dyn Fn(&str) -> Result<HashSet<String>>,
    ) -> Result<(Option<HashSet<String>>, HashSet<String>)> {
        let searcher = self.reader.searcher();
        let mut allowed: Option<HashSet<String>> = None;
        let mut ruled_out = HashSet::new();
        if let Some(expr) = &constraints.expr {
            let (expr_allowed, expr_excluded) = self.eval_boolean_expr(&searcher, expr, regex_eval)?;
            allowed = expr_allowed;
            ruled_out.extend(expr_excluded);
        }
        let mut positive: Vec<Option<Box<dyn Query>>> = Vec::new();
        positive.extend(constraints.required.iter().map(|part| self.part_query(part)));
        positive.extend(constraints.wildcards.iter().map(|pattern| self.wildcard_query(pattern)));
        for (left, right, distance) in &constraints.near {
            let (a, b) = (Self::part_terms(left), Self::part_terms(right));
            if a.is_empty() || b.is_empty() {
                continue;
            }
            let slop = distance.saturating_sub(1) + (a.len() + b.len()).saturating_sub(2) as u32;
            let phrase = |first: &[String], second: &[String]| -> Box<dyn Query> {
                let terms = first.iter().chain(second).map(|t| Term::from_field_text(self.fields.folded, t)).collect();
                let mut query = PhraseQuery::new(terms);
                query.set_slop(slop);
                Box::new(query)
            };
            positive.push(Some(Box::new(BooleanQuery::new(vec![(Occur::Should, phrase(&a, &b)), (Occur::Should, phrase(&b, &a))]))));
        }
        for query in positive {
            let found = match query {
                Some(query) => searcher.search(&query, &DistinctPaths)?,
                None => HashSet::new(),
            };
            allowed = Some(match allowed.take() {
                Some(current) => current.intersection(&found).cloned().collect(),
                None => found,
            });
        }
        // Only evaluate top-level `regexes` when not already evaluated inside `expr`.
        if constraints.expr.is_none() {
            for pattern in &constraints.regexes {
                let found = self.eval_regex(&searcher, pattern, regex_eval)?;
                allowed = Some(match allowed.take() {
                    Some(current) => current.intersection(&found).cloned().collect(),
                    None => found,
                });
            }
        }
        for filter in &constraints.fields {
            let found = match self.field_query(filter) {
                Some(query) => searcher.search(&query, &DistinctPaths)?,
                None => HashSet::new(),
            };
            allowed = Some(match allowed.take() {
                Some(current) => current.intersection(&found).cloned().collect(),
                None => found,
            });
        }
        for part in &constraints.excluded {
            if let Some(query) = self.part_query(part) {
                ruled_out.extend(searcher.search(&query, &DistinctPaths)?);
            }
        }
        for filter in &constraints.excluded_fields {
            if let Some(query) = self.field_query(filter) {
                ruled_out.extend(searcher.search(&query, &DistinctPaths)?);
            }
        }
        Ok((allowed, ruled_out))
    }

    fn eval_regex(
        &self,
        searcher: &tantivy::Searcher,
        pattern: &str,
        regex_eval: &dyn Fn(&str) -> Result<HashSet<String>>,
    ) -> Result<HashSet<String>> {
        if compile_safe_regex(pattern).is_none() {
            return Ok(HashSet::new());
        }
        if regex_is_single_token(pattern) {
            let folded = folded_term(&turkish_lower(pattern));
            if let Ok(query) = RegexQuery::from_pattern(&folded, self.fields.folded) {
                return Ok(searcher.search(&query, &DistinctPaths)?);
            }
        }
        regex_eval(pattern)
    }

    /// Evaluates a parenthesized `BooleanExpr` at document level, returning
    /// `(allowed_paths, excluded_paths)`.
    fn eval_boolean_expr(
        &self,
        searcher: &tantivy::Searcher,
        expr: &BooleanExpr,
        regex_eval: &dyn Fn(&str) -> Result<HashSet<String>>,
    ) -> Result<(Option<HashSet<String>>, HashSet<String>)> {
        match expr {
            BooleanExpr::Term(w) | BooleanExpr::Phrase(w) => {
                let set = match self.part_query(w) {
                    Some(q) => searcher.search(&q, &DistinctPaths)?,
                    None => HashSet::new(),
                };
                Ok((Some(set), HashSet::new()))
            }
            BooleanExpr::Wildcard(pat) => {
                let set = match self.wildcard_query(pat) {
                    Some(q) => searcher.search(&q, &DistinctPaths)?,
                    None => HashSet::new(),
                };
                Ok((Some(set), HashSet::new()))
            }
            BooleanExpr::Near(left, right, distance) => {
                let (a, b) = (Self::part_terms(left), Self::part_terms(right));
                if a.is_empty() || b.is_empty() {
                    return Ok((Some(HashSet::new()), HashSet::new()));
                }
                let slop = distance.saturating_sub(1) + (a.len() + b.len()).saturating_sub(2) as u32;
                let phrase = |first: &[String], second: &[String]| -> Box<dyn Query> {
                    let terms = first.iter().chain(second).map(|t| Term::from_field_text(self.fields.folded, t)).collect();
                    let mut query = PhraseQuery::new(terms);
                    query.set_slop(slop);
                    Box::new(query)
                };
                let q = BooleanQuery::new(vec![(Occur::Should, phrase(&a, &b)), (Occur::Should, phrase(&b, &a))]);
                Ok((Some(searcher.search(&q, &DistinctPaths)?), HashSet::new()))
            }
            BooleanExpr::Regex(pattern) => Ok((Some(self.eval_regex(searcher, pattern, regex_eval)?), HashSet::new())),
            BooleanExpr::Field(filter) => {
                let set = match self.field_query(filter) {
                    Some(q) => searcher.search(&q, &DistinctPaths)?,
                    None => HashSet::new(),
                };
                Ok((Some(set), HashSet::new()))
            }
            BooleanExpr::Not(inner) => {
                let (inner_allowed, _) = self.eval_boolean_expr(searcher, inner, regex_eval)?;
                Ok((None, inner_allowed.unwrap_or_default()))
            }
            BooleanExpr::And(children) => {
                let mut allowed: Option<HashSet<String>> = None;
                let mut excluded = HashSet::new();
                for child in children {
                    let (a, e) = self.eval_boolean_expr(searcher, child, regex_eval)?;
                    excluded.extend(e);
                    if let Some(set) = a {
                        allowed = Some(match allowed.take() {
                            Some(cur) => cur.intersection(&set).cloned().collect(),
                            None => set,
                        });
                    }
                }
                if let Some(set) = allowed.as_mut() {
                    set.retain(|p| !excluded.contains(p));
                }
                Ok((allowed, excluded))
            }
            BooleanExpr::Or(children) => {
                let mut union = HashSet::new();
                for child in children {
                    let (a, _) = self.eval_boolean_expr(searcher, child, regex_eval)?;
                    if let Some(set) = a {
                        union.extend(set);
                    }
                }
                Ok((Some(union), HashSet::new()))
            }
        }
    }

    /// One `ad:` / `tür:` / `tarih:` … filter as a page query. A text field
    /// matches when every word of the value starts a word of the field
    /// (`ad:sözleş` finds `Kira_Sözleşmesi.pdf`); words are folded like the
    /// text, so `klasör:muhasebe` also finds `MUHASEBE`.
    fn field_query(&self, filter: &FieldFilter) -> Option<Box<dyn Query>> {
        match filter {
            FieldFilter::Text(name, value) => {
                let field = match name {
                    FieldName::Name => self.fields.name,
                    FieldName::Folder => self.fields.folder,
                    FieldName::Author => self.fields.author,
                    FieldName::Title => self.fields.title,
                    FieldName::Sender => self.fields.sender,
                    FieldName::Recipient => self.fields.recipient,
                };
                let terms = Self::part_terms(value);
                if terms.is_empty() {
                    return None;
                }
                let words = terms
                    .iter()
                    .map(|term| {
                        let mut forms: Vec<(Occur, Box<dyn Query>)> = vec![(
                            Occur::Should,
                            Box::new(TermQuery::new(Term::from_field_text(field, term), IndexRecordOption::Basic)),
                        )];
                        if term.chars().count() >= 2 {
                            if let Ok(prefix) = RegexQuery::from_pattern(&format!("{}.*", regex_syntax_escape(term)), field) {
                                forms.push((Occur::Should, Box::new(prefix)));
                            }
                        }
                        (Occur::Must, Box::new(BooleanQuery::new(forms)) as Box<dyn Query>)
                    })
                    .collect();
                Some(Box::new(BooleanQuery::new(words)))
            }
            FieldFilter::Kinds(kinds) => Some(Box::new(BooleanQuery::new(
                kinds
                    .iter()
                    .map(|kind| {
                        (
                            Occur::Should,
                            Box::new(TermQuery::new(Term::from_field_text(self.fields.kind, kind.as_str()), IndexRecordOption::Basic))
                                as Box<dyn Query>,
                        )
                    })
                    .collect(),
            ))),
            FieldFilter::TextDate(first, last) => Some(Box::new(tantivy::query::RangeQuery::new(
                std::ops::Bound::Included(Term::from_field_i64(self.fields.dates, *first)),
                std::ops::Bound::Included(Term::from_field_i64(self.fields.dates, *last)),
            ))),
            FieldFilter::Modified(first, last) => {
                let (from, to) = crate::dates::local_seconds((*first, *last));
                Some(Box::new(tantivy::query::RangeQuery::new(
                    std::ops::Bound::Included(Term::from_field_i64(self.fields.modified, from)),
                    std::ops::Bound::Included(Term::from_field_i64(self.fields.modified, to)),
                )))
            }
        }
    }

    /// Exact distinct-file count with the same query semantics as search.
    /// Coverage needs membership only: no BM25 scores, top-page window, or
    /// stored page documents need to be computed or loaded here.
    pub fn count_files(&self, query: &str, filter: &SearchFilter) -> Result<usize> {
        let Some(query) = self.matching_query(query, filter) else {
            return Ok(0);
        };
        Ok(self.reader.searcher().search(&query, &DistinctPaths)?.len())
    }

    /// `search` plus the exact number of matching files.
    pub fn search_counted(&self, query: &str, filter: &SearchFilter, max_files: usize) -> Result<SearchResults> {
        let Some(query) = self.matching_query(query, filter) else {
            return Ok(SearchResults { hits: Vec::new(), total_files: 0, matched_paths: HashSet::new() });
        };
        let searcher = self.reader.searcher();
        if max_files == 0 {
            let matched_paths = searcher.search(&query, &DistinctPaths)?;
            return Ok(SearchResults { hits: Vec::new(), total_files: matched_paths.len(), matched_paths });
        }
        // Grow only as far as the live page count. `usize::MAX` requests the
        // complete BM25 set for fusion without overflowing the first window.
        let pages = usize::try_from(searcher.num_docs()).unwrap_or(usize::MAX).max(1);
        let mut window = max_files.saturating_mul(8).max(64).min(pages);
        let mut matched_paths: Option<HashSet<String>> = None;
        loop {
            let top = if matched_paths.is_none() {
                let (top, files) =
                    searcher.search(&query, &(TopDocs::with_limit(window).order_by_score(), DistinctPaths))?;
                matched_paths = Some(files);
                top
            } else {
                searcher.search(&query, &TopDocs::with_limit(window).order_by_score())?
            };
            let exhausted = top.len() < window || window == pages;
            let cutoff = top.last().map(|(score, _)| *score);
            let mut best: HashMap<String, PageHit> = HashMap::new();
            // Resolve `path` and `page` from columnar fast fields (O(1) mmap
            // lookup) instead of reading stored documents from disk per hit.
            let segments = searcher.segment_readers();
            let seg_paths: Vec<Option<StrColumn>> =
                segments.iter().map(|s| s.fast_fields().str(PATH_FIELD).ok().flatten()).collect();
            let seg_pages: Vec<Option<tantivy::columnar::Column<u64>>> =
                segments.iter().map(|s| s.fast_fields().u64("page").ok()).collect();
            let mut ord_cache: Vec<HashMap<u64, String>> = vec![HashMap::new(); segments.len()];
            for (score, address) in top {
                let seg = address.segment_ord as usize;
                let fast = match (seg_paths.get(seg).and_then(|c| c.as_ref()), seg_pages.get(seg).and_then(|c| c.as_ref())) {
                    (Some(path_col), Some(page_col)) => {
                        let page = page_col.first(address.doc_id).unwrap_or(0) as usize;
                        path_col.term_ords(address.doc_id).next().and_then(|ord| {
                            if let Some(cached) = ord_cache[seg].get(&ord) {
                                return Some((cached.clone(), page));
                            }
                            let mut buf = String::new();
                            path_col.ord_to_str(ord, &mut buf).ok().filter(|&ok| ok).map(|_| {
                                ord_cache[seg].insert(ord, buf.clone());
                                (buf, page)
                            })
                        })
                    }
                    _ => None,
                };
                let (path, page) = match fast {
                    Some(pair) => pair,
                    None => {
                        let stored: TantivyDocument = searcher.doc(address)?;
                        let path = stored
                            .get_first(self.fields.path)
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let page = stored.get_first(self.fields.page).and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        (path, page)
                    }
                };
                match best.get_mut(&path) {
                    Some(hit) if score > hit.score || (score == hit.score && page < hit.page) => {
                        hit.page = page;
                        hit.score = score;
                    }
                    Some(_) => {}
                    None => { best.insert(path.clone(), PageHit { path, page, score }); }
                }
            }
            let mut hits: Vec<PageHit> = best.into_values().collect();
            hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.path.cmp(&b.path)).then_with(|| a.page.cmp(&b.page)));
            // A tie cut by TopDocs can omit a lexicographically earlier file
            // or an earlier equally good page. Include that entire score
            // tier before choosing the requested, path-stable window.
            let complete_window = hits.get(max_files - 1)
                .is_some_and(|last| cutoff.is_some_and(|score| score < last.score));
            if exhausted || complete_window {
                hits.truncate(max_files);
                let matched_paths = matched_paths.unwrap_or_default();
                return Ok(SearchResults { hits, total_files: matched_paths.len(), matched_paths });
            }
            window = window.saturating_mul(4).min(pages);
        }
    }
}

/// Decides which tokens of a text a query matched, mirroring the search
/// clauses: exact, folded, single-suffix stem, a continuation of a ≥4-letter
/// query word, a one-edit typo, a shared Snowball stem, or an office synonym. Built once per
/// query; reused for every snippet and page.
pub struct Matcher {
    terms: Vec<String>,
    folded: Vec<String>,
    /// Short folded synonyms that match exactly rather than by prefix.
    exact: Vec<String>,
    /// Folded prefixes whose continuations match.
    prefixes: Vec<String>,
    snowball: Vec<String>,
    /// One-edit folded query words, as in FuzzyTermQuery (including swaps).
    fuzzy: Vec<usize>,
    /// Each Snowball stem minus its last letter. Snowball only strips
    /// suffixes (and may soften the final consonant, `kitabı`→`kitap`), so a
    /// token can share a stem only if it starts with this; checking it first
    /// keeps the stemmer off almost every token of a page.
    snowball_heads: Vec<String>,
    /// Fast byte search for pages past `SNIPPET_SCAN_BYTES` (see `anchors`),
    /// built on first use: anchors of ≥3 bytes, then the shorter ones.
    /// Both `None`: the query has no usable anchor.
    locator: OnceLock<[Option<aho_corasick::AhoCorasick>; 2]>,
    /// Compiled `/regex/` patterns from the query for snippet & page highlighting.
    regexes: Vec<regex::Regex>,
}

impl Matcher {
    pub fn new(terms: &[String], options: &SearchOptions) -> Self {
        Self::with_regexes(terms, options, &[])
    }

    pub fn with_regexes(terms: &[String], options: &SearchOptions, patterns: &[String]) -> Self {
        let compiled_regexes: Vec<regex::Regex> = patterns.iter().filter_map(|p| compile_safe_regex(p)).collect();
        let folded: Vec<String> = terms.iter().map(|t| folded_term(t)).collect();
        let mut exact = Vec::new();
        let mut prefixes = Vec::new();
        if options.expand {
            prefixes.extend(folded.iter().filter(|t| t.chars().count() >= MIN_PREFIX_LEN).cloned());
            if options.legacy_stems {
                prefixes.extend(folded.iter().flat_map(|t| stem_variants(t).into_iter().chain(english_variants(t))));
            }
        }
        if options.synonym_boost > 0.0 {
            for synonym in terms.iter().flat_map(|t| synonyms_of(t)) {
                let synonym = folded_term(&synonym);
                if synonym.chars().count() >= MIN_PREFIX_LEN {
                    prefixes.push(synonym);
                } else {
                    exact.push(synonym);
                }
            }
        }
        let snowball: Vec<String> =
            if options.stem_boost > 0.0 { terms.iter().map(|t| stem_term(t)).collect() } else { Vec::new() };
        // A digit is never a softened consonant, so a numeric stem is its own
        // head. Without this a one-digit term (`8` of `8.158,00`) has an
        // empty head and every token of a page goes through the stemmer —
        // the main cost of number queries on large log pages.
        let snowball_heads = snowball
            .iter()
            .map(|stem| {
                if !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()) {
                    stem.clone()
                } else {
                    stem.chars().take(stem.chars().count().saturating_sub(1)).collect()
                }
            })
            .collect();
        let fuzzy = if options.expand {
            folded.iter().enumerate().filter_map(|(i, t)| (t.chars().count() >= 5).then_some(i)).collect()
        } else {
            Vec::new()
        };
        Self { terms: terms.to_vec(), folded, exact, prefixes, snowball, fuzzy, snowball_heads, locator: OnceLock::new(), regexes: compiled_regexes }
    }

    /// Raw anchors guaranteed to occur in every candidate (ASCII case aside).
    /// Fold-produced letters (`â`→`a`, `K`→`k`, etc.) are not raw anchors.
    /// Fuzzy words contribute two invariant characters: one substitution or
    /// deletion cannot remove both, and a swap preserves each character.
    /// If a matching form has no safe anchor, the tail uses a lazy token scan.
    fn anchors(&self) -> Option<Vec<String>> {
        let invariant = |ch: char| ch.is_ascii_alphanumeric() && !"acgikosu".contains(ch);
        let mut anchors = Vec::new();
        let needles = self.folded.iter().chain(&self.exact).chain(&self.prefixes).chain(&self.snowball_heads);
        for needle in needles {
            let lower = needle.to_lowercase();
            let best = lower.split(|ch| !invariant(ch)).max_by_key(|run| run.len()).unwrap_or("");
            if best.is_empty() {
                return None;
            }
            anchors.push(best.to_string());
        }
        for &index in &self.fuzzy {
            let mut chars = self.folded[index].chars().filter(|ch| invariant(*ch));
            anchors.push(chars.next()?.to_string());
            anchors.push(chars.next()?.to_string());
        }
        anchors.sort();
        anchors.dedup();
        (!anchors.is_empty()).then_some(anchors)
    }

    /// Strong (≥3-byte) and weak anchor automata. A short anchor such as
    /// `00` occurs on every log line; searching the strong ones first over
    /// the whole remainder finds `158` of `8.158,00` at the end of a page
    /// before the weak pass spends its unit budget.
    fn locators(&self) -> &[Option<aho_corasick::AhoCorasick>; 2] {
        self.locator.get_or_init(|| {
            let Some(mut anchors) = (if self.terms.is_empty() { None } else { self.anchors() }) else {
                return [None, None];
            };
            // Apostrophe removal can split any otherwise invariant run in
            // raw text. Such units must be checked even without a run hit.
            anchors.extend(["'".to_string(), "’".to_string()]);
            let build = |strong: bool| {
                let set: Vec<&String> = anchors.iter().filter(|a| (a.chars().count() >= 3) == strong).collect();
                if set.is_empty() {
                    return None;
                }
                aho_corasick::AhoCorasick::builder().ascii_case_insensitive(true).build(set).ok()
            };
            [build(true), build(false)]
        })
    }

    /// Jump to matching units when every matching form has a safe anchor;
    /// otherwise scan lazily. Neither a missing anchor nor a common anchor
    /// may silently discard a late match (including a one-edit typo).
    fn ranges_from<'a>(&'a self, text: &'a str, from: usize) -> impl Iterator<Item = (usize, usize)> + 'a {
        let [strong, weak] = self.locators();
        let from = from.min(text.len());
        let fallback = if strong.is_none() && weak.is_none() { &text[from..] } else { "" };
        self.anchored(text, from, strong.as_ref())
            .chain(self.anchored(text, from, weak.as_ref()))
            .chain(self.iter_ranges(fallback).map(move |(s, e)| (from + s, from + e)))
    }

    fn anchored<'a>(
        &'a self,
        text: &'a str,
        from: usize,
        locator: Option<&'a aho_corasick::AhoCorasick>,
    ) -> impl Iterator<Item = (usize, usize)> + 'a {
        let mut position = from.min(text.len());
        std::iter::from_fn(move || {
            let locator = locator?;
            if position >= text.len() {
                return None;
            }
            let found = locator.find(aho_corasick::Input::new(text).range(position..))?;
            let start = text[position..found.start()]
                .char_indices()
                .rev()
                .find(|(_, ch)| ch.is_whitespace())
                .map_or(position, |(i, ch)| position + i + ch.len_utf8());
            let end = text[found.end()..].find(char::is_whitespace).map_or(text.len(), |i| found.end() + i);
            position = end;
            Some((start, end))
        }).flat_map(move |(start, end)| self.iter_ranges(&text[start..end]).map(move |(s, e)| (start + s, start + e)))
    }

    /// Highlights for a full page view. Pages up to `SNIPPET_SCAN_BYTES` get
    /// every match; larger pages get the matches of the first
    /// `SNIPPET_SCAN_BYTES` plus anchor-located ones after it, at most
    /// `MAX_PAGE_HIGHLIGHTS`, with a lazy fallback when raw anchors are unsafe.
    pub fn page_ranges(&self, text: &str) -> Vec<(usize, usize)> {
        let mut ranges = if text.len() <= SNIPPET_SCAN_BYTES {
            self.ranges(text)
        } else {
            let (prefix, resume) = self.prefix_ranges(text);
            let mut ranges: Vec<(usize, usize)> = prefix.take(MAX_PAGE_HIGHLIGHTS).collect();
            let mut seen: HashSet<(usize, usize)> = HashSet::new();
            for range in self.ranges_from(text, resume) {
                if ranges.len() >= MAX_PAGE_HIGHLIGHTS {
                    break;
                }
                if seen.insert(range) {
                    ranges.push(range);
                }
            }
            ranges
        };
        if !self.regexes.is_empty() {
            let scan_limit = text.len().min(SNIPPET_SCAN_BYTES);
            let slice = &text[..floor_char(text, scan_limit)];
            for re in &self.regexes {
                for m in re.find_iter(slice).take(MAX_PAGE_HIGHLIGHTS) {
                    if m.start() < m.end() {
                        ranges.push((m.start(), m.end()));
                    }
                }
            }
            ranges.sort_unstable();
            ranges.dedup();
            ranges.truncate(MAX_PAGE_HIGHLIGHTS);
        } else if text.len() > SNIPPET_SCAN_BYTES {
            ranges.sort_unstable();
        }
        ranges
    }

    /// Matches inside the first `SNIPPET_SCAN_BYTES` (whole units only; a
    /// unit cut by the budget is left out) and the offset where the cut unit
    /// starts, i.e. where `ranges_from` has to resume.
    fn prefix_ranges<'a>(&'a self, text: &'a str) -> (impl Iterator<Item = (usize, usize)> + 'a, usize) {
        let resume = scan_boundary(text);
        let mut position = 0;
        let ranges = text[..resume]
            .split_inclusive(char::is_whitespace)
            .map(move |part| {
                let offset = position;
                position += part.len();
                (offset, part)
            })
            .flat_map(move |(offset, part)| self.iter_ranges(part).map(move |(s, e)| (offset + s, offset + e)));
        (ranges, resume)
    }

    /// Byte ranges of matching tokens in `text` (full-page highlighting).
    pub fn ranges(&self, text: &str) -> Vec<(usize, usize)> {
        self.iter_ranges(text).collect()
    }

    /// Matching stays lazy: snippets can stop before visiting the next token.
    fn iter_ranges<'a>(&'a self, text: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
        let input = self.scanned(text);
        token_spans(input).filter(move |&(start, end)| self.matches(&lower_for_match(&input[start..end])))
    }

    /// The part of `text` a token pass visits: nothing for a query without
    /// terms (an empty query must never walk a multi-MB page).
    fn scanned<'a>(&self, text: &'a str) -> &'a str {
        if self.terms.is_empty() {
            ""
        } else {
            text
        }
    }

    fn matches(&self, lower: &str) -> bool {
        if self.terms.iter().any(|t| t == lower) {
            return true;
        }
        // ASCII tokens without apostrophes are already folded. Most log
        // words/numbers therefore need no allocation on the rejected path.
        let folded = if lower.is_ascii() && !lower.contains('\'') {
            Cow::Borrowed(lower)
        } else {
            Cow::Owned(folded_term(lower))
        };
        self.folded.iter().any(|t| t == folded.as_ref())
            || self.exact.iter().any(|t| t == folded.as_ref())
            || self.prefixes.iter().any(|p| folded.starts_with(p.as_str()))
            || self.fuzzy.iter().any(|&i| one_edit_apart(&self.folded[i], folded.as_ref()))
            || (self.snowball_heads.iter().any(|head| folded.starts_with(head.as_str()))
                && self.snowball.contains(&stem_term(lower)))
    }
}

/// Distance ≤1 in Unicode scalar values, with adjacent swaps costing one
/// (the same semantics as FuzzyTermQuery::new(..., 1, true)). Only the first
/// mismatch branches; suffix checks are linear and allocate no token buffers.
fn one_edit_apart(left: &str, right: &str) -> bool {
    let mut a = left.chars();
    let mut b = right.chars();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(_), None) => return a.next().is_none(),
            (None, Some(_)) => return b.next().is_none(),
            (Some(x), Some(y)) if x == y => {}
            (Some(x), Some(y)) => {
                return a.clone().eq(b.clone())
                    || a.clone().eq(std::iter::once(y).chain(b.clone()))
                    || std::iter::once(x).chain(a.clone()).eq(b.clone())
                    || (a.next() == Some(y) && b.next() == Some(x) && a.eq(b));
            }
        }
    }
}

fn scan_boundary(text: &str) -> usize {
    let end = floor_char(text, text.len().min(SNIPPET_SCAN_BYTES));
    if end < text.len() && !text[end..].starts_with(char::is_whitespace) {
        text[..end].rfind(char::is_whitespace).map_or(0, |i| i + text[i..].chars().next().map_or(1, char::len_utf8))
    } else {
        end
    }
}

/// Character ranges of query-term matches inside `text` (byte offsets), with
/// the production options. Prefer one `Matcher` when scanning many texts.
pub fn match_ranges(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
    Matcher::new(terms, &SearchOptions::default()).ranges(text)
}

pub fn match_ranges_with(text: &str, terms: &[String], options: &SearchOptions) -> Vec<(usize, usize)> {
    Matcher::new(terms, options).ranges(text)
}

/// Convert a byte range in `text` to UTF-16 code-unit offsets for JavaScript.
pub fn utf16_range(text: &str, start: usize, end: usize) -> (usize, usize) {
    let a = text[..start].encode_utf16().count();
    (a, a + text[start..end].encode_utf16().count())
}

/// Hard limit for snippet matching and lead-text emptiness checks. The
/// catalog/full document view still keeps and highlights the complete page.
const SNIPPET_SCAN_BYTES: usize = 256 * 1024;
/// Highlights returned for one page larger than `SNIPPET_SCAN_BYTES`.
const MAX_PAGE_HIGHLIGHTS: usize = 2_000;

/// `utf16_range` for many ascending ranges in one pass over `text`.
pub fn utf16_ranges(text: &str, ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(ranges.len());
    let (mut byte, mut unit) = (0usize, 0usize);
    for &(start, end) in ranges {
        if start < byte {
            out.push(utf16_range(text, start, end));
            continue;
        }
        unit += text[byte..start].encode_utf16().count();
        let len = text[start..end].encode_utf16().count();
        out.push((unit, unit + len));
        unit += len;
        byte = end;
    }
    out
}

fn lower_for_match(token: &str) -> Cow<'_, str> {
    if token.is_ascii() {
        if !token.bytes().any(|b| b.is_ascii_uppercase()) {
            return Cow::Borrowed(token);
        }
        // Turkish uppercase I must become dotless ı, including in ASCII
        // input. Other ASCII capitals can use the cheaper lowercase path.
        if !token.contains('I') {
            return Cow::Owned(token.to_ascii_lowercase());
        }
    }
    Cow::Owned(turkish_lower(token))
}

/// The existing no-match fallback: byte-width prefix, whitespace compacted,
/// no highlights. Check only a bounded prefix for text, so whitespace-only
/// multi-megabyte pages also stay cheap.
pub fn lead_snippet(text: &str, width: usize) -> Vec<(String, Vec<(usize, usize)>)> {
    let scan_end = floor_char(text, text.len().min(SNIPPET_SCAN_BYTES));
    if text[..scan_end].trim().is_empty() {
        return Vec::new();
    }
    let end = ceil_char(text, width.min(scan_end));
    vec![(text[..end].split_whitespace().collect::<Vec<_>>().join(" "), Vec::new())]
}

/// An excerpt around the first written date that falls in one of `ranges`
/// (`YYYYMMDD` bounds, see `crate::dates`), with every such date marked.
/// `None` when the scanned text holds no date in the ranges.
pub fn date_snippet(text: &str, ranges: &[(i64, i64)], width: usize) -> Option<(String, Vec<(usize, usize)>)> {
    let wanted = |value: i64| ranges.iter().any(|&(first, last)| (first..=last).contains(&value));
    let scan_end = floor_char(text, text.len().min(SNIPPET_SCAN_BYTES));
    let scanned = &text[..scan_end];
    let (_, start, _) = crate::dates::find_date_spans(scanned).into_iter().find(|&(value, _, _)| wanted(value))?;
    let window_start = floor_char(text, start.saturating_sub(width / 3));
    let window_start = text[window_start..start]
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(window_start, |(i, ch)| window_start + i + ch.len_utf8())
        .min(start);
    let window_end = ceil_char(text, start.saturating_add(width).min(text.len()));
    let compact: String = text[window_start..window_end].split_whitespace().collect::<Vec<_>>().join(" ");
    let highlights = crate::dates::find_date_spans(&compact)
        .into_iter()
        .filter(|&(value, _, _)| wanted(value))
        .map(|(_, a, b)| utf16_range(&compact, a, b))
        .collect();
    Some((compact, highlights))
}

/// Which single-term matchers (one per query term, as `Matcher::new(&[t])`)
/// occur in `text`. Scan a complete-unit prefix once, then locate only the
/// still-missing terms in the tail with each matcher's safe anchors.
pub fn terms_present(text: &str, matchers: &[Matcher]) -> Vec<bool> {
    let mut found = vec![false; matchers.len()];
    let mut left = matchers.iter().filter(|m| !m.terms.is_empty()).count();
    if left == 0 {
        return found;
    }
    let end = scan_boundary(text);
    // Each first visit checks every matcher still missing. Finding other
    // terms later cannot make this exact raw token provide new information.
    // Borrow tokens and cap the memo: large logs often repeat their words,
    // while ordinary pages and early hits should allocate nothing here.
    const MEMO_LIMIT: usize = 2048;
    const MEMO_SAMPLE: usize = 128;
    let mut memo_on = end >= 16 * 1024;
    let mut sampled = 0usize;
    let mut repeats = 0usize;
    let mut seen: Option<HashSet<&str>> = None;
    for (n, (start, stop)) in token_spans(&text[..end]).enumerate() {
        let token = &text[start..stop];
        if memo_on && n >= 64 {
            let repeated = {
                let seen = seen.get_or_insert_with(|| HashSet::with_capacity(MEMO_LIMIT));
                if seen.len() < MEMO_LIMIT {
                    !seen.insert(token)
                } else {
                    seen.contains(token)
                }
            };
            // Unique-heavy pages do not repay a lookup for every token.
            // Sample visits, including repeats, and stop memoizing those
            // pages; all later tokens then follow the original scan.
            if sampled < MEMO_SAMPLE {
                sampled += 1;
                repeats += repeated as usize;
                if sampled == MEMO_SAMPLE && repeats < 16 {
                    memo_on = false;
                    seen = None;
                }
            }
            if repeated {
                continue;
            }
            // Once full, unknown tokens still take the normal matching path.
        }
        let lower = lower_for_match(token);
        for (i, matcher) in matchers.iter().enumerate() {
            if !found[i] && !matcher.terms.is_empty() && matcher.matches(&lower) {
                found[i] = true;
                left -= 1;
            }
        }
        if left == 0 {
            break;
        }
    }
    if left > 0 && end < text.len() {
        for (i, matcher) in matchers.iter().enumerate() {
            if !found[i] && !matcher.terms.is_empty() && matcher.ranges_from(text, end).next().is_some() {
                found[i] = true;
            }
        }
    }
    found
}

/// Up to `max` snippets around matches, each ~`width` bytes. Matching
/// tokenizes at most 256 KiB, ending on a complete whitespace-delimited unit
/// (never a partial word); beyond that, safe anchors locate matching units.
/// When a form has no safe anchor, matching resumes lazily in the tail.
pub fn snippets(text: &str, matcher: &Matcher, max: usize, width: usize) -> Vec<(String, Vec<(usize, usize)>)> {
    if max == 0 || matcher.terms.is_empty() {
        return lead_snippet(text, width);
    }
    // The first SNIPPET_SCAN_BYTES are matched unit by unit; after that,
    // anchor search jumps straight to candidate units (`ranges_from`), so a
    // match at the end of a multi-MB page is still shown.
    let (prefix, resume) = matcher.prefix_ranges(text);
    let ranges = prefix.chain(matcher.ranges_from(text, resume));
    let mut out = Vec::new();
    let mut covered_until = 0usize;
    for (start, _) in ranges {
        if start < covered_until {
            continue;
        }
        let window_start = floor_char(text, start.saturating_sub(width / 3));
        let window_start = text[window_start..start]
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(window_start, |(i, ch)| window_start + i + ch.len_utf8())
            .min(start);
        let window_end = ceil_char(text, start.saturating_add(width).min(text.len()));
        let slice = &text[window_start..window_end];
        let compact: String = slice.split_whitespace().collect::<Vec<_>>().join(" ");
        let highlights = matcher
            .ranges(&compact)
            .into_iter()
            .map(|(s, e)| utf16_range(&compact, s, e))
            .collect();
        out.push((compact, highlights));
        // Break here: asking the iterator for another match first could
        // scan the entire remaining prefix after the final wanted snippet.
        if out.len() >= max || window_end == text.len() {
            break;
        }
        covered_until = window_end;
    }
    if out.is_empty() {
        return lead_snippet(text, width);
    }
    out
}

fn floor_char(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char(text: &str, mut index: usize) -> usize {
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Summary numbers for one extracted document, used by the catalog.
pub struct PageStats {
    pub pages: usize,
    pub ocr: usize,
    pub low_confidence: usize,
    pub failed: usize,
}

pub fn page_stats(document: &ExtractedDocument, floor: f32) -> PageStats {
    PageStats {
        pages: document.pages.len(),
        ocr: document.ocr_pages(),
        low_confidence: document.low_confidence_pages(floor),
        failed: document.failed_pages(),
    }
}

#[cfg(test)]
mod date_snippet_tests {
    use super::*;

    #[test]
    fn date_snippets_mark_the_dates_in_range() {
        let text = "Sayın ilgili,\n\n01.01.2020 tarihli dilekçeniz ve   12 Mart 2024 günlü ödeme ile 15.03.2024 kaydı incelendi.";
        let (snippet, highlights) = date_snippet(text, &[(20240301, 20240331)], 220).unwrap();
        let marked: Vec<String> = highlights
            .iter()
            .map(|&(a, b)| String::from_utf16(&snippet.encode_utf16().collect::<Vec<_>>()[a..b]).unwrap())
            .collect();
        assert_eq!(marked, ["12 Mart 2024", "15.03.2024"]);
        assert!(!snippet.contains('\n'));
        assert!(date_snippet(text, &[(20250101, 20251231)], 220).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PageText, TextSource};

    /// Result and fastest wall time of `runs` calls. Bounds on cheap,
    /// bounded work are checked against the best run: one descheduled
    /// thread under the parallel test load (48 test threads) must
    /// not fail a test about how much work a call does.
    fn fastest_of<T>(runs: usize, mut work: impl FnMut() -> T) -> (T, std::time::Duration) {
        let mut best = std::time::Duration::MAX;
        let mut last = None;
        for _ in 0..runs.max(1) {
            let started = std::time::Instant::now();
            last = Some(work());
            best = best.min(started.elapsed());
        }
        (last.expect("at least one run"), best)
    }

    /// The pre-memo coverage pass, kept as a behavioral oracle. Its token
    /// boundary, normalization and matching must agree with the optimized pass.
    fn terms_present_reference(text: &str, matchers: &[Matcher]) -> Vec<bool> {
        let mut found = vec![false; matchers.len()];
        let mut left = matchers.iter().filter(|m| !m.terms.is_empty()).count();
        if left == 0 {
            return found;
        }
        for (start, stop) in token_spans(text) {
            let lower = lower_for_match(&text[start..stop]);
            for (i, matcher) in matchers.iter().enumerate() {
                if !found[i] && !matcher.terms.is_empty() && matcher.matches(&lower) {
                    found[i] = true;
                    left -= 1;
                }
            }
            if left == 0 {
                break;
            }
        }
        found
    }

    fn document(text: &str) -> ExtractedDocument {
        ExtractedDocument {
            kind: FileKind::Pdf,
            pages: vec![PageText::new(0, text.into(), TextSource::TextLayer, None)],
            ocr_language: None,
            meta: Default::default(),
        }
    }

    #[test]
    fn field_filters_find_files_by_name_folder_subject_kind_and_dates() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        let kira = r"D:\Arşiv\Muhasebe\Kira_Sözleşmesi.pdf";
        let not = r"D:\Arşiv\Yedek\not.pdf";
        index.add(&writer, kira, 1_700_000_000, &document("KONU : Kira artışı\n12.03.2024 tarihli yazı")).unwrap();
        index.add(&writer, not, 1_600_000_000, &document("5 Ocak 2023 tutanağı")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let paths = |query: &str| -> Vec<String> {
            let parsed = crate::query::parse(query);
            let (allowed, ruled_out) = index.constraint_paths(&parsed.constraints).unwrap();
            let mut paths: Vec<String> = allowed.unwrap_or_default().into_iter().filter(|p| !ruled_out.contains(p)).collect();
            paths.sort();
            paths
        };
        assert_eq!(paths("ad:sözleş"), [kira]);
        assert_eq!(paths("ad:SOZLESMESI tür:pdf"), [kira]);
        assert_eq!(paths("klasör:muhasebe"), [kira]);
        assert_eq!(paths("klasör:arşiv"), [kira, not]);
        assert_eq!(paths("konu:\"kira artışı\""), [kira]);
        assert_eq!(paths("tarih:03.2024"), [kira]);
        assert_eq!(paths("tarih:05.01.2023"), [not]);
        assert_eq!(paths("tarih:2022..2024 -klasör:yedek"), [kira]);
        assert!(paths("ad:fatura").is_empty());
        assert!(paths("tür:word").is_empty());
        assert!(paths("tarih:2025").is_empty());
    }

    #[test]
    fn turkish_case_and_ascii_folded_queries_find_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "a.pdf", 10, &document("KİRA SÖZLEŞMESİ ISPARTA şubesi")).unwrap();
        index.add(&writer, "b.pdf", 10, &document("Isparta dışında ilgisiz metin")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        for query in ["sözleşmesi", "SOZLESMESI", "Sözleşmesi"] {
            let hits = index.search(query, &filter, 10).unwrap();
            assert_eq!(hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["a.pdf"], "{query}");
        }
        // Dotless capital I must not collapse to dotted i.
        let hits = index.search("ısparta", &filter, 10).unwrap();
        assert_eq!(hits.len(), 2);
        let hits = index.search("isparta", &filter, 10).unwrap();
        assert!(hits.len() == 2, "folded field still bridges ı/i for ASCII typists");
    }

    /// English plurals and verb forms meet the base form documents use,
    /// and the snippet highlights it; exact matches still rank first.
    #[test]
    fn english_inflections_find_the_base_form() {
        assert_eq!(english_variants("invoices"), ["invoic", "invoice"]);
        assert_eq!(english_variants("companies"), ["company", "compani", "companie"]);
        assert_eq!(english_variants("approved"), ["approve", "approv"]);
        assert_eq!(english_variants("processing"), ["process"]);
        assert!(english_variants("otobus").is_empty() && english_variants("giris").is_empty());
        assert!(english_variants("address").is_empty(), "-ss is not a plural");

        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "base.pdf", 10, &document("Monthly invoice for the company, approve and process")).unwrap();
        index.add(&writer, "plural.pdf", 10, &document("All invoices of the companies were approved")).unwrap();
        index.add(&writer, "other.pdf", 10, &document("Unrelated meeting notes")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        for (query, first) in [("invoices", "plural.pdf"), ("companies", "plural.pdf"), ("approved", "plural.pdf"), ("processing", "base.pdf")] {
            let hits: Vec<String> = index.search(query, &filter, 10).unwrap().into_iter().map(|h| h.path).collect();
            assert_eq!(hits.first().map(String::as_str), Some(first), "{query}: {hits:?}");
            assert!(hits.contains(&"base.pdf".to_string()), "{query} reaches the base form: {hits:?}");
            assert!(!hits.contains(&"other.pdf".to_string()), "{query}: {hits:?}");
        }
        let matcher = Matcher::new(&query_terms("invoices"), &SearchOptions::default());
        assert!(matcher.matches("invoice"));
        let matcher = Matcher::new(&query_terms("approved"), &SearchOptions::default());
        assert!(matcher.matches("approve"));
    }

    #[test]
    fn reindexing_a_path_replaces_its_pages() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "a.pdf", 1, &document("eski tablo")).unwrap();
        writer.commit().unwrap();
        index.add(&writer, "a.pdf", 2, &document("yeni kalem")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        assert!(index.search("tablo", &filter, 10).unwrap().is_empty());
        assert_eq!(index.search("kalem", &filter, 10).unwrap().len(), 1);
    }

    #[test]
    fn snippet_highlights_are_utf16_offsets() {
        let text = "Önceki satır. Ankara'da imzalanan sözleşme 𝄞 burada.";
        let terms = query_terms("sozlesme");
        let snips = snippets(text, &Matcher::new(&terms, &SearchOptions::default()), 3, 80);
        let (snippet, highlights) = &snips[0];
        let units: Vec<u16> = snippet.encode_utf16().collect();
        let (s, e) = highlights[0];
        assert_eq!(String::from_utf16(&units[s..e]).unwrap(), "sözleşme");
    }

    #[test]
    fn huge_page_snippets_stop_after_the_early_match() {
        let mut text = "Başlık 𝄞 Ankara'da ÜCRET 4471923 ödendi. ".to_string();
        text.push_str(&"2024-11-13 INFO order 8158 processed normally\n".repeat(125_000));
        assert!(text.len() >= 5 * 1024 * 1024);
        let matcher = Matcher::new(&query_terms("ücret"), &SearchOptions::default());
        let (result, took) = fastest_of(3, || snippets(&text, &matcher, 1, 100));
        assert!(took < std::time::Duration::from_secs(1), "early snippet scanned the huge tail: {took:?}");
        assert_eq!(result.len(), 1);
        let (excerpt, highlights) = &result[0];
        let units: Vec<u16> = excerpt.encode_utf16().collect();
        let words: Vec<String> = highlights.iter().map(|&(s, e)| String::from_utf16(&units[s..e]).unwrap()).collect();
        assert_eq!(words, ["ÜCRET"]);
        assert!(excerpt.starts_with("𝄞 Ankara'da ÜCRET 4471923 ödendi."));
    }

    #[test]
    fn matches_beyond_the_budget_are_found_by_anchor_search() {
        let mut text = "Özet\n\tburada. ".to_string();
        text.push_str(&"normal satır ".repeat(SNIPPET_SCAN_BYTES / 6));
        text.push_str("4471923 ücret");
        let matcher = Matcher::new(&query_terms("4471923"), &SearchOptions::default());
        assert_eq!(snippets(&text, &matcher, 2, 28), vec![("satır 4471923 ücret".to_string(), vec![(6, 13)])]);
        // No match anywhere: still the compacted lead text.
        let none = Matcher::new(&query_terms("9999999"), &SearchOptions::default());
        assert_eq!(snippets(&text, &none, 2, 28), vec![("Özet burada. normal satır".to_string(), vec![])]);
    }

    #[test]
    fn an_8_mb_log_shows_its_last_line_match_quickly() {
        let line = "2026-10-15 07:12:44 INFO worker=3 istek tamamlandı süre=12ms durum=200\n";
        let mut text = line.repeat(8 * 1024 * 1024 / line.len());
        text.push_str("2026-10-15 23:59:59 ERROR Fatura 8.158,00 TL 00 TEST 123 SÖZLEŞMESİ başarısız\n");
        assert!(text.len() > 8 * 1024 * 1024);
        let options = SearchOptions::default();
        for (query, word) in [("8.158,00", "158"), ("test 123", "TEST"), ("sözleşme", "SÖZLEŞMESİ"), ("sozlesme", "SÖZLEŞMESİ")] {
            let matcher = Matcher::new(&query_terms(query), &options);
            // Best of three: one descheduled thread under the full parallel
            // test load (130 ms seen, 34 ms alone) is not what this measures.
            let (result, took) = fastest_of(3, || snippets(&text, &matcher, 2, 80));
            // The 50 ms target holds for release builds (`cargo test --release`);
            // unoptimized dependencies (aho-corasick) are ~20x slower: debug
            // runs take 0.3-0.6 s on a 48-thread Windows PC under the full parallel test
            // load, so the 5 s debug budget keeps an ~8x margin.
            let budget = if cfg!(debug_assertions) { 5_000 } else { 50 };
            assert!(took < std::time::Duration::from_millis(budget), "{query}: {took:?}");
            eprintln!("8 MB log, {query}: {took:?}");
            let (excerpt, highlights) = &result[0];
            assert!(excerpt.contains("Fatura 8.158,00") || excerpt.contains("SÖZLEŞMESİ"), "{query}: {excerpt}");
            let units: Vec<u16> = excerpt.encode_utf16().collect();
            let words: Vec<String> =
                highlights.iter().map(|&(s, e)| String::from_utf16(&units[s..e]).unwrap()).collect();
            assert!(words.iter().any(|w| w == word), "{query}: {words:?}");
            let page = matcher.page_ranges(&text);
            assert!(!page.is_empty() && page.len() <= MAX_PAGE_HIGHLIGHTS);
            assert!(page.iter().all(|&(s, e)| matcher.ranges(&text[s..e]) == [(0, e - s)]), "{query}: exact tokens only");
        }
        // A word in every line: page highlights stop at the cap.
        let matcher = Matcher::new(&query_terms("worker"), &options);
        assert_eq!(matcher.page_ranges(&text).len(), MAX_PAGE_HIGHLIGHTS);
    }

    #[test]
    fn page_ranges_equal_full_ranges_on_ordinary_pages_and_utf16_batches_agree() {
        let text = "Önce 𝄞  Ankara'da\n\tÜCRET   ödendi. ücretler kira";
        let matcher = Matcher::new(&query_terms("ankara ücret"), &SearchOptions::default());
        assert_eq!(matcher.page_ranges(text), matcher.ranges(text));
        let ranges = matcher.ranges(text);
        let one_by_one: Vec<_> = ranges.iter().map(|&(s, e)| utf16_range(text, s, e)).collect();
        assert_eq!(utf16_ranges(text, &ranges), one_by_one);
        // Past the budget the page view finds the same tokens as a full scan.
        let big = " ".repeat(SNIPPET_SCAN_BYTES) + text;
        assert_eq!(matcher.page_ranges(&big), matcher.ranges(&big));
    }

    #[test]
    fn numeric_terms_match_the_same_tokens_with_their_own_stem_head() {
        let text = "8 158 00 TL 8'de 158'i 00'dan 18 80 1580 tutar=8.158,00 TLye 00 TEST 123 00'si 0 0 12 123'te têst ağ 8.";
        for query in ["8.158,00 TL", "00 TEST 123", "8", "2026-10-15", "kira 3"] {
            let matcher = Matcher::new(&query_terms(query), &SearchOptions::default());
            assert!(
                matcher.snowball.iter().zip(&matcher.snowball_heads).all(|(stem, head)| !head.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit())),
                "{query}: numeric heads are never empty"
            );
            // The previous rule (every stem minus its last letter) matches
            // exactly the same tokens; only the stemmer runs less often.
            let mut previous = Matcher::new(&query_terms(query), &SearchOptions::default());
            previous.snowball_heads =
                previous.snowball.iter().map(|stem| stem.chars().take(stem.chars().count().saturating_sub(1)).collect()).collect();
            assert_eq!(matcher.ranges(text), previous.ranges(text), "{query}");
        }
    }

    #[test]
    fn coverage_token_memo_matches_the_reference_on_turkish_and_bounded_pages() {
        let ordinary = "ISPARTA İstanbul ıslak İSTANBUL Ankara'da ANKARA’DA Sözleşmelerimizin makbuz";
        let repeated = ordinary.repeat(400);
        let late = "ISPARTA ıslak ANKARA'da makbuz ".repeat(600) + "İSTANBUL Sözleşmelerimizin";
        let cut = "x ".repeat((SNIPPET_SCAN_BYTES - 1) / 2) + "ücret İstanbul";
        for options in [
            SearchOptions::default(),
            SearchOptions { expand: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() },
        ] {
            for query in ["ısparta istanbul ıslak", "ankara sözleşmeler fatura", "ü ücret istanbul", "00 TEST 123", ""] {
                let mut matchers: Vec<_> = query_terms(query).iter().map(|term| Matcher::new(std::slice::from_ref(term), &options)).collect();
                matchers.push(Matcher::new(&[], &options));
                for text in ["", ordinary, repeated.as_str(), late.as_str(), cut.as_str()] {
                    assert_eq!(terms_present(text, &matchers), terms_present_reference(text, &matchers),
                        "query={query:?}, bytes={}, options={options:?}", text.len());
                }
            }
        }
        let mut unique: String = (0..2300).map(|n| format!("benzersiz{n:04} ")).collect();
        unique.push_str("benzersiz0100 hedef");
        // The unique sample disables memoization. Repeats and a late match
        // must still be visited afterwards. The repeated prefix keeps the
        // other fixture's memo enabled until all 2,048 entries fill: cached
        // repeats are skipped there, while the new final match is not.
        let kept_memo = "ornek ".repeat(256) + &unique;
        let options = SearchOptions { expand: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() };
        let matchers: Vec<_> = query_terms("zqxvra yklmta hedef").iter().map(|term| Matcher::new(std::slice::from_ref(term), &options)).collect();
        for text in [&unique, &kept_memo] {
            assert!(text.len() > 16 * 1024 && text.len() < SNIPPET_SCAN_BYTES);
            assert_eq!(terms_present(text, &matchers), vec![false, false, true]);
            assert_eq!(terms_present(text, &matchers), terms_present_reference(text, &matchers));
        }
        assert_eq!(terms_present(&repeated, &[]), terms_present_reference(&repeated, &[]));
    }

    /// Opt-in timing evidence, without a scheduler-dependent speed assertion:
    /// ARSIV_COVERAGE_BENCH=1 cargo test --release -p arsiv-core coverage_token_memo_benchmark -- --nocapture
    #[test]
    fn coverage_token_memo_benchmark() {
        if std::env::var("ARSIV_COVERAGE_BENCH").as_deref() != Ok("1") {
            return;
        }
        let mut repeated = "2024-11-13 INFO order 8158 processed normally ".repeat(SNIPPET_SCAN_BYTES / 20);
        repeated.truncate(SNIPPET_SCAN_BYTES);
        let mut unique: String = (0..30_000).map(|n| format!("word{n:06} ")).collect();
        unique.truncate(SNIPPET_SCAN_BYTES);
        let options = SearchOptions::default();
        let matchers: Vec<_> = query_terms("00 TEST 123").iter().map(|term| Matcher::new(std::slice::from_ref(term), &options)).collect();
        for (name, text) in [("repeated", repeated), ("unique", unique)] {
            let expected = terms_present_reference(&text, &matchers);
            assert_eq!(expected, vec![false; 3], "the same three query terms miss in both fixtures");
            let mut old = Vec::new();
            let mut new = Vec::new();
            for _ in 0..3 {
                let started = std::time::Instant::now();
                let previous = terms_present_reference(std::hint::black_box(text.as_str()), &matchers);
                old.push(started.elapsed().as_secs_f64() * 1000.0);
                let started = std::time::Instant::now();
                let current = terms_present(std::hint::black_box(text.as_str()), &matchers);
                new.push(started.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(previous, expected);
                assert_eq!(current, expected);
            }
            old.sort_by(f64::total_cmp);
            new.sort_by(f64::total_cmp);
            eprintln!("coverage-token-memo {name} bytes={} runs=3 old_ms_fastest={:.3} old_ms_median={:.3} new_ms_fastest={:.3} new_ms_median={:.3}",
                text.len(), old[0], old[1], new[0], new[1]);
        }
    }

    #[test]
    fn anchors_skip_letters_that_folding_can_produce() {
        let options = SearchOptions { expand: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() };
        let anchors = |q: &str| Matcher::new(&query_terms(q), &options).anchors();
        assert_eq!(anchors("4471923"), Some(vec!["4471923".to_string()]));
        assert_eq!(anchors("sözleşme"), Some(vec!["zle".to_string()]));
        assert_eq!(anchors("ücret"), Some(vec!["ret".to_string()]));
        assert_eq!(anchors("su"), None, "every letter has a Turkish variant");
    }

    #[test]
    fn cut_utf8_or_apostrophe_tokens_are_never_partial_matches() {
        let options = SearchOptions { expand: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() };
        for (tail, query, bytes_before_cut) in [("ücretinde", "ücret", 6), ("Ankara'da", "ankara", 7), ("𝄞ücretinde", "ücret", 9)] {
            let prefix = " ".repeat(SNIPPET_SCAN_BYTES - bytes_before_cut);
            let text = prefix + tail;
            let matcher = Matcher::new(&query_terms(query), &options);
            let result = snippets(&text, &matcher, 2, 80);
            assert!(result.iter().all(|(_, highlights)| highlights.is_empty()), "partial match in {tail}");
        }
    }

    #[test]
    fn huge_whitespace_and_unbroken_tokens_have_bounded_fallbacks() {
        let matcher = Matcher::new(&query_terms("ücret"), &SearchOptions::default());
        let whitespace = " ".repeat(5 * 1024 * 1024);
        let token = "x".repeat(5 * 1024 * 1024) + " ücret";
        let other = Matcher::new(&query_terms("kira"), &SearchOptions::default());
        assert!(snippets(&whitespace, &matcher, 2, 80).is_empty());
        assert_eq!(snippets(&token, &matcher, 2, 80), vec![("ücret".to_string(), vec![(0, 5)])]);
        assert_eq!(snippets(&token, &other, 2, 80), vec![("x".repeat(80), vec![])]);
    }

    #[test]
    fn ordinary_snippet_text_and_utf16_apostrophe_highlights_are_unchanged() {
        let matcher = Matcher::new(&query_terms("ankara ücret"), &SearchOptions::default());
        assert_eq!(
            snippets("Önce 𝄞  Ankara'da\n\tÜCRET   ödendi.", &matcher, 2, 80),
            vec![("𝄞 Ankara'da ÜCRET ödendi.".to_string(), vec![(3, 12), (13, 18)])],
        );
        assert_eq!(lead_snippet("  𝄞 ÜCRET\nAnkara’da", 6), vec![("𝄞".to_string(), vec![])]);
        assert_eq!(snippets("ücret var", &matcher, 0, 80), vec![("ücret var".to_string(), vec![])]);
        assert_eq!(snippets("önce\u{2003}ücret ödendi", &matcher, 1, 12)[0].1.len(), 1);
    }

    #[test]
    fn empty_queries_return_no_full_document_highlights() {
        // Structural, not a stopwatch: a 100 ms bound on a debug build
        // failed under the parallel test load. What matters
        // is that a query without terms visits none of the page.
        let matcher = Matcher::new(&[], &SearchOptions::default());
        let text = "x ".repeat(5 * 1024 * 1024 / 2);
        assert!(matcher.scanned(&text).is_empty(), "an empty query must not tokenize the page");
        assert!(matcher.ranges(&text).is_empty());
        assert!(matcher.page_ranges(&text).is_empty());
        assert!(matcher.locators().iter().all(Option::is_none), "no anchor search either");
        assert!(!Matcher::new(&query_terms("x"), &SearchOptions::default()).scanned(&text).is_empty());
    }

    #[test]
    fn ascii_match_fast_paths_preserve_turkish_and_unicode_normalization() {
        for text in ["log123", "INFO", "ORDER", "ISPARTA", "Ankara'da", "ANKARA’DA", "ÜCRET", "u\u{308}cret", "I\u{307}", "Café"] {
            assert_eq!(lower_for_match(text).as_ref(), turkish_lower(text), "{text}");
        }
        assert!(matches!(lower_for_match("log123"), Cow::Borrowed(_)));
    }

    #[test]
    fn inflected_queries_find_base_forms_and_vice_versa() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "a.pdf", 10, &document("Kira sözleşmesi imzalandı")).unwrap();
        index.add(&writer, "b.pdf", 10, &document("Sözleşmenin süresi bir yıldır")).unwrap();
        index.add(&writer, "c.pdf", 10, &document("Kiraz mevsimi geldi")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };

        // Query-side stem + prefix: "sözleşmesi" must reach "sözleşmenin" too.
        let hits = index.search("sözleşmesi", &filter, 10).unwrap();
        assert!(hits.iter().any(|h| h.path == "b.pdf"), "inflected doc missed: {hits:?}");
        // Base query "sözleşme" must find both inflected docs.
        let hits = index.search("sözleşme", &filter, 10).unwrap();
        assert_eq!(hits.len(), 2, "expected a+b, got {hits:?}");
        // "kiraz" is an accepted false-positive of strict prefix on a 4-char
        // term — it must rank below the true hit, never alone on top.
        let hits = index.search("kira", &filter, 10).unwrap();
        assert_eq!(hits.first().map(|h| h.path.as_str()), Some("a.pdf"), "kiraz outranked kira: {hits:?}");

        // Matching off: only exact/folded terms match — no doc contains the
        // bare base form, so "sözleşme" returns empty.
        let literal = SearchOptions { expand: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() };
        index.set_options(literal);
        assert!(index.search("sözleşme", &filter, 10).unwrap().is_empty());
        assert_eq!(index.search("sözleşmesi", &filter, 10).unwrap().len(), 1);
        index.set_options(SearchOptions::default());
    }

    fn multi_page(pages: &[&str]) -> ExtractedDocument {
        ExtractedDocument {
            kind: FileKind::Pdf,
            pages: pages
                .iter()
                .enumerate()
                .map(|(i, t)| PageText::new(i, t.to_string(), TextSource::TextLayer, None))
                .collect(),
            ocr_language: None,
            meta: Default::default(),
        }
    }

    /// All-digit query parts must occur the way the user wrote them:
    /// `9.731,45` is `9 731 45` adjacent, not the pieces
    /// scattered over a page; letter parts (`TL`, `TEST`) stay optional and
    /// alphanumeric code parts are not pinned (OCR corrupts letters).
    #[test]
    fn digit_parts_require_their_tokens_adjacent() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "invoice.pdf", 10, &document("TOPLAM TUTAR 8.158,00 TL olarak ödenecektir")).unwrap();
        index.add(&writer, "scattered.pdf", 10, &document("Adet 8, satır 158, oran %00 TL ve başka metin")).unwrap();
        index.add(&writer, "receipt.pdf", 10, &document("Örnek ödeme belgesi ÖR-CAHNFY-27454 tutar")).unwrap();
        index.add(&writer, "scattered-code.pdf", 10, &document("ÖR kodu CAHNFY ile ve numara 27454 ayrı")).unwrap();
        index.add(&writer, "date.pdf", 10, &document("Sözleşme tarihi 13.11.2024 olarak geçiyor")).unwrap();
        index.add(&writer, "scattered-date.pdf", 10, &document("13 Kasım listesi, madde 11, yıl 2024")).unwrap();
        index.add(&writer, "parts.pdf", 10, &document("Sıra 9 sonra 731 en sonda 45 rakamları")).unwrap();
        index.add(&writer, "whole.pdf", 10, &document("Tutar 9.731,45 net ödenir")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        // Amount: adjacent hits; pieces scattered over one page do not match.
        // `TL` is not required (documents still rank without it).
        let hits = index.search("8.158,00 TL", &filter, 10).unwrap();
        assert_eq!(hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["invoice.pdf"]);
        let hits = index.search("8.158,00", &filter, 10).unwrap();
        assert_eq!(hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["invoice.pdf"]);
        // The reported bug: parts alone in the same document must not match.
        assert_eq!(index.search("9.731,45", &filter, 10).unwrap().iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["whole.pdf"]);
        // Alphanumeric codes are not pinned (OCR corrupts letters): the
        // exact code still ranks first, a page of scattered pieces may
        // follow behind it.
        assert_eq!(index.search("ÖR-CAHNFY-27454", &filter, 10).unwrap()[0].path, "receipt.pdf");
        // Date.
        assert_eq!(index.search("13.11.2024", &filter, 10).unwrap().iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["date.pdf"]);
    }

    /// Plate-style queries keep letter parts optional while every digit part
    /// is required: the synthetic `00 TEST 123` matches 00+123 without TEST.
    #[test]
    fn plate_queries_require_each_digit_part_only() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "plate.pdf", 10, &document("Test plakası 00 TEST 123 olarak kayıtlı")).unwrap();
        index.add(&writer, "no-code.pdf", 10, &document("00 otobüsü, kapı 123")).unwrap();
        index.add(&writer, "half.pdf", 10, &document("TEST 123 otobüsü geçti")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let hits = index.search("00 TEST 123", &filter, 10).unwrap();
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["plate.pdf", "no-code.pdf"], "TEST optional, 00 and 123 required");
    }

    #[test]
    fn total_counts_distinct_files_beyond_the_requested_window() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        for i in 0..40 {
            // Three matching pages per file: a page count would say 120.
            let doc = multi_page(&["fatura bir", "fatura iki", "fatura üç", "ilgisiz"]);
            index.add(&writer, &format!("f{i}.pdf"), 10, &doc).unwrap();
        }
        index.add(&writer, "x.pdf", 10, &document("kalem")).unwrap();
        writer.commit().unwrap();
        // Second segment re-adding a file must not double count it.
        index.add(&writer, "f0.pdf", 11, &multi_page(&["fatura yeni"])).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let result = index.search_counted("fatura", &filter, 5).unwrap();
        assert_eq!(result.hits.len(), 5);
        assert_eq!(result.total_files, 40);
        assert_eq!(index.count_files("fatura", &filter).unwrap(), result.total_files);
        let word = [FileKind::Word];
        let filtered = SearchFilter { kinds: &word, modified_after: None, modified_before: None, extra: &[] };
        assert_eq!(index.search_counted("fatura", &filtered, 5).unwrap().total_files, 0);
    }

    /// Counting skips scoring and stored-page reads, while every clause
    /// (including required phrases/digits and filters) must stay identical.
    #[test]
    fn count_only_matches_ranked_totals_for_all_query_clauses_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "invoice.pdf", 10, &multi_page(&[
            "Kira sözleşmesi fatura 8.158,00 TL tarih 13.11.2024",
            "Fatura sözleşmelerimizin tamamı",
            "Fatura başka sayfada",
        ])).unwrap();
        index.add(&writer, "scattered.pdf", 20, &document("Kira uzun açıklama sözleşmesi tutar 8 adet 158 oran 00 TL")).unwrap();
        index.add(&writer, "receipt.pdf", 30, &document("Makbuz icar kontrat")).unwrap();
        index.add(&writer, "inflected.pdf", 40, &document("Sözleşmelerimizin tamamı ektedir")).unwrap();
        let mut word = document("Fatura kira sözleşmesi 8.158,00 TL");
        word.kind = FileKind::Word;
        index.add(&writer, "invoice.docx", 20, &word).unwrap();
        index.add(&writer, "unrelated.pdf", 50, &document("İlgisiz metin")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let pdf = [FileKind::Pdf];
        let word = [FileKind::Word];
        let filters = [
            SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] },
            SearchFilter { kinds: &pdf, modified_after: None, modified_before: None, extra: &[] },
            SearchFilter { kinds: &word, modified_after: None, modified_before: None, extra: &[] },
            SearchFilter { kinds: &[], modified_after: Some(20), modified_before: Some(30), extra: &[] },
            SearchFilter { kinds: &pdf, modified_after: Some(20), modified_before: Some(20), extra: &[] },
            SearchFilter { kinds: &[], modified_after: Some(50), modified_before: None, extra: &[] },
            SearchFilter { kinds: &[], modified_after: None, modified_before: Some(10), extra: &[] },
        ];
        let literal = SearchOptions { expand: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() };
        for options in [
            SearchOptions::default(),
            literal,
            SearchOptions { stem_boost: 0.5, ..literal },
            SearchOptions { synonym_boost: 0.8, ..literal },
        ] {
            index.set_options(options);
            for filter in &filters {
                for query in [
                    "", "   ", "!!!", "fatura", "makbuz", "sözleşmeler", "sozlesmesi",
                    "kira sözleşmesi", "kira kira", "\"kira sözleşmesi\"", "“kira sözleşmesi”",
                    "8.158,00 TL", "13.11.2024", "ÖR-CAHNFY-27454", "bulunmayan",
                ] {
                    let ranked = index.search_counted(query, filter, 1).unwrap();
                    assert_eq!(index.count_files(query, filter).unwrap(), ranked.total_files,
                        "query={query:?}, options={options:?}, kinds={:?}, after={:?}, before={:?}",
                        filter.kinds, filter.modified_after, filter.modified_before);
                }
            }
        }
        index.set_options(literal);
        assert_eq!(index.count_files("fatura", &filters[0]).unwrap(), 2, "matching pages count once per file");
        assert_eq!(index.count_files("\"kira sözleşmesi\"", &filters[0]).unwrap(), 2, "phrase adjacency is required");
        assert_eq!(index.count_files("8.158,00 TL", &filters[0]).unwrap(), 2, "scattered digits are excluded");
        assert_eq!(index.count_files("fatura", &filters[4]).unwrap(), 0, "kind and inclusive date filters intersect");
        index.set_options(SearchOptions { synonym_boost: 0.8, ..literal });
        assert_eq!(index.count_files("fatura", &filters[0]).unwrap(), 3, "synonym-only matches are counted");
    }

    #[test]
    fn count_only_tracks_committed_additions_replacements_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let verify = |expected| {
            assert_eq!(index.count_files("kalem", &filter).unwrap(), expected);
            assert_eq!(index.search_counted("kalem", &filter, 1).unwrap().total_files, expected);
        };
        verify(0);
        index.add(&writer, "a.pdf", 10, &multi_page(&["kalem bir", "kalem iki"])).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        verify(1);
        index.add(&writer, "b.pdf", 20, &document("kalem üç")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        verify(2);
        // Replacing an existing path also removes its matching old pages.
        index.add(&writer, "a.pdf", 30, &document("defter")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        verify(1);
        index.delete_path(&writer, "b.pdf");
        writer.commit().unwrap();
        index.reload().unwrap();
        verify(0);
    }

    #[test]
    fn the_writer_waits_out_a_briefly_held_lock_but_not_a_real_one() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let held = index.writer().unwrap();
        let started = std::time::Instant::now();
        let error = index.writer().err().expect("a writer that stays alive must not be shared");
        assert!(format!("{error:#}").contains("LockBusy"), "{error:#}");
        assert!(started.elapsed() >= WRITER_LOCK_WAIT, "gave up after {:?}", started.elapsed());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(150));
                drop(held);
            });
            index.writer().expect("lock released while waiting");
        });
    }

    #[test]
    fn an_index_from_another_schema_version_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        {
            let index = SearchIndex::open(dir.path()).unwrap();
            assert!(!index.discarded_stale());
            let mut writer = index.writer().unwrap();
            index.add(&writer, "a.pdf", 1, &document("fatura")).unwrap();
            writer.commit().unwrap();
        }
        let reopened = SearchIndex::open(dir.path()).unwrap();
        assert!(!reopened.discarded_stale());
        assert_eq!(reopened.page_count(), 1);
        drop(reopened);
        // Simulate an index written by 0.1.0 (no version marker).
        std::fs::remove_file(dir.path().join(VERSION_FILE)).unwrap();
        let rebuilt = SearchIndex::open(dir.path()).unwrap();
        assert!(rebuilt.discarded_stale());
        assert_eq!(rebuilt.page_count(), 0);
        let version = std::fs::read_to_string(dir.path().join(VERSION_FILE)).unwrap();
        assert_eq!(version, SCHEMA_VERSION.to_string());
    }

    #[test]
    fn snowball_stems_join_inflected_forms() {
        for (a, b) in [
            ("sözleşmelerimizin", "sözleşme"),
            ("faturaları", "faturalar"),
            ("kiracının", "kiracı"),
            ("dilekçesini", "dilekçe"),
            ("ankara'nın", "ankara"),
        ] {
            assert_eq!(stem_term(a), stem_term(b), "{a} vs {b}");
        }
        // Folded on both sides: ASCII queries meet diacritic text.
        assert_eq!(stem_term("sözleşmesi"), stem_term("sozlesmesi"), "ascii query");
    }

    #[test]
    fn the_stem_field_finds_inflections_the_suffix_list_misses() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "a.pdf", 10, &document("Sözleşmelerimizin tamamı ektedir")).unwrap();
        index.add(&writer, "b.pdf", 10, &document("İlgisiz metin")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let stems_only = SearchOptions { expand: false, legacy_stems: false, stem_boost: 0.5, ..SearchOptions::default() };
        index.set_options(SearchOptions { stem_boost: 0.0, ..stems_only });
        assert!(index.search("sözleşmeler", &filter, 10).unwrap().is_empty());
        index.set_options(stems_only);
        let hits = index.search("sözleşmeler", &filter, 10).unwrap();
        assert_eq!(hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["a.pdf"]);
        let ranges = match_ranges_with("Sözleşmelerimizin tamamı", &query_terms("sözleşmeler"), &stems_only);
        assert_eq!(ranges, [(0, "Sözleşmelerimizin".len())]);
    }

    #[test]
    fn quoted_phrases_are_parsed_and_unclosed_quotes_ignored() {
        assert_eq!(quoted_phrases(r#"fatura "Kira Sözleşmesi" 2026"#), [vec!["kira".to_string(), "sozlesmesi".into()]]);
        assert_eq!(quoted_phrases("“Ankara'da” ve \"tek\""), [vec!["ankarada".to_string()], vec!["tek".into()]]);
        assert!(quoted_phrases(r#"kira "sözleşmesi"#).is_empty());
        assert!(quoted_phrases(r#"kira "" bedeli"#).is_empty());
    }

    #[test]
    fn quoted_phrase_is_required_and_proximity_ranks_close_words_first() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        // far.pdf repeats both words (higher BM25) but never side by side.
        index.add(&writer, "far.pdf", 10, &document("kira kira kira bu yıl ödendi uzun uzun süre sonra yeni bir sözleşmesi sözleşmesi yapıldı")).unwrap();
        index.add(&writer, "near.pdf", 10, &document("Bu kira sözleşmesi bir yıllıktır ve uzun bir metnin parçasıdır burada")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let ranked = |q: &str| index.search(q, &filter, 10).unwrap().into_iter().map(|h| h.path).collect::<Vec<_>>();

        assert_eq!(ranked("\"kira sözleşmesi\""), ["near.pdf"]);
        assert_eq!(ranked("“KIRA SOZLESMESI”"), ["near.pdf"], "folded, curly quotes");
        assert_eq!(ranked("kira sözleşmesi").len(), 2, "unquoted stays OR");

        index.set_options(SearchOptions { phrase_boost: 0.0, pair_boost: 0.0, ..SearchOptions::default() });
        assert_eq!(ranked("kira sözleşmesi")[0], "far.pdf", "fixture must favour far.pdf without proximity");
        index.set_options(SearchOptions::default());
        assert_eq!(ranked("kira sözleşmesi")[0], "near.pdf", "proximity is on by default");
    }

    /// Long queries rarely occur whole; adjacent word pairs still earn credit.
    #[test]
    fn adjacent_query_pairs_earn_proximity_credit() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "far.pdf", 10, &document("kira ödendi yıl geçti uzun süre sonra sözleşmesi yenilendi kira")).unwrap();
        index.add(&writer, "near.pdf", 10, &document("yeni kira sözleşmesi imzalandı ve bir yıl uzun sürdü")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let top = |options: SearchOptions| {
            index.set_options(options);
            index.search("yıl kira sözleşmesi uzun", &filter, 10).unwrap()[0].path.clone()
        };
        let base = SearchOptions { phrase_boost: 0.0, pair_boost: 0.0, ..SearchOptions::default() };
        assert_eq!(top(base), "far.pdf", "fixture must favour far.pdf without proximity");
        assert_eq!(top(SearchOptions { pair_boost: 0.4, ..base }), "near.pdf", "pair kira+sözleşmesi");
    }

    #[test]
    fn synonym_groups_parse_and_match_inflected_queries() {
        let groups = synonym_groups();
        assert!(groups.len() >= 45, "{}", groups.len());
        let mut seen = std::collections::HashSet::new();
        for word in groups.iter().flatten() {
            assert!(seen.insert(folded_term(word)), "{word} is in two groups");
        }
        assert_eq!(synonyms_of("fatura"), ["makbuz"]);
        assert_eq!(synonyms_of("faturası"), ["makbuz"], "inflected query");
        assert_eq!(synonyms_of("SOZLESME".to_lowercase().as_str()), ["mukavele", "kontrat", "anlaşma", "mutabakat"]);
        assert_eq!(synonyms_of("faturaları"), ["makbuz"], "plural inflection");
        assert!(synonyms_of("kiraz").is_empty(), "kiraz is not kira");
        assert!(synonyms_of("ankara").is_empty());
    }

    #[test]
    fn synonyms_reach_documents_without_the_query_word_and_rank_below_it() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "makbuz.pdf", 10, &document("Tahsilat makbuzları ektedir")).unwrap();
        index.add(&writer, "fatura.pdf", 10, &document("Fatura ektedir")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let ranked = |q: &str| index.search(q, &filter, 10).unwrap().into_iter().map(|h| h.path).collect::<Vec<_>>();
        index.set_options(SearchOptions { synonym_boost: 0.0, ..SearchOptions::default() });
        assert_eq!(ranked("fatura"), ["fatura.pdf"]);
        let options = SearchOptions::default();
        assert!(options.synonym_boost > 0.0, "synonyms are on by default");
        index.set_options(options);
        assert_eq!(ranked("fatura"), ["fatura.pdf", "makbuz.pdf"]);
        let terms = query_terms("fatura");
        assert_eq!(match_ranges_with("Tahsilat makbuzları", &terms, &options), [(9, "Tahsilat makbuzları".len())]);
    }

    #[test]
    fn apostrophe_forms_fold_to_the_same_term() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        index.add(&writer, "a.pdf", 10, &document("Sözleşme Ankara'da imzalandı")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let hits = index.search("ankarada", &filter, 10).unwrap();
        assert_eq!(hits.len(), 1, "apostrophe fold failed: {hits:?}");
    }

    #[test]
    fn quoted_nfc_and_nfd_terms_find_both_forms_with_original_utf16_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let literal = SearchOptions { expand: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() };
        index.set_options(literal);
        let nfc = "𝄞 ÜCRET İSTANBUL";
        let nfd = "𝄞 U\u{308}CRET I\u{307}STANBUL";
        let mut writer = index.writer().unwrap();
        index.add(&writer, "nfc.pdf", 10, &document(nfc)).unwrap();
        index.add(&writer, "nfd.pdf", 10, &document(nfd)).unwrap();
        index.add(&writer, "separated.pdf", 10, &document("ÜCRET başka İSTANBUL")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        for query in ["\"ücret istanbul\"", "“U\u{308}CRET I\u{307}STANBUL”"] {
            let mut paths: Vec<_> = index.search(query, &filter, 10).unwrap().into_iter().map(|h| h.path).collect();
            paths.sort();
            assert_eq!(paths, ["nfc.pdf", "nfd.pdf"], "{query}");
            let matcher = Matcher::new(&query_terms(query), &literal);
            assert_eq!(utf16_ranges(nfc, &matcher.page_ranges(nfc)), [(3, 8), (9, 17)]);
            assert_eq!(utf16_ranges(nfd, &matcher.page_ranges(nfd)), [(3, 9), (10, 19)]);
            let snips = snippets(nfd, &matcher, 1, 100);
            let (text, ranges) = &snips[0];
            let units: Vec<_> = text.encode_utf16().collect();
            let words: Vec<_> = ranges.iter().map(|&(s, e)| String::from_utf16(&units[s..e]).unwrap()).collect();
            assert_eq!(words, ["U\u{308}CRET", "I\u{307}STANBUL"]);
        }
    }

    #[test]
    fn one_edit_matches_agree_with_search_snippets_coverage_and_preview() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let options = SearchOptions {
            expand: true, legacy_stems: false, stem_boost: 0.0, synonym_boost: 0.0,
            phrase_boost: 0.0, pair_boost: 0.0, ..SearchOptions::default()
        };
        index.set_options(options);
        let variants = ["zavxeklm", "zavrxeklm", "zaveklm", "zaverklm", "zavreklm"];
        let mut writer = index.writer().unwrap();
        for (i, word) in variants.iter().enumerate() {
            index.add(&writer, &format!("{i}.pdf"), 1, &document(&format!("𝄞 {word} satırı"))).unwrap();
        }
        index.add(&writer, "two-edits.pdf", 1, &document("zaxbeklm")).unwrap();
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let hits = index.search("zavreklm", &filter, 100).unwrap();
        assert_eq!(hits.len(), variants.len(), "{hits:?}");
        assert!(hits.iter().all(|h| h.path != "two-edits.pdf"));
        let terms = query_terms("zavreklm");
        let matcher = Matcher::new(&terms, &options);
        for word in variants {
            let text = format!("𝄞 {word} satırı");
            assert_eq!(terms_present(&text, &[Matcher::new(&terms, &options)]), [true]);
            assert_eq!(utf16_ranges(&text, &matcher.page_ranges(&text)), [(3, 3 + word.len())]);
            let snips = snippets(&text, &matcher, 1, 100);
            let (excerpt, ranges) = &snips[0];
            let units: Vec<_> = excerpt.encode_utf16().collect();
            assert_eq!(ranges.len(), 1);
            assert_eq!(String::from_utf16(&units[ranges[0].0..ranges[0].1]).unwrap(), word);
        }
        let literal = SearchOptions { expand: false, ..options };
        index.set_options(literal);
        assert_eq!(index.search("zavreklm", &filter, 100).unwrap().len(), 1);
        assert!(Matcher::new(&terms, &literal).ranges("zaverklm").is_empty());
        assert!(one_edit_apart("𐐨bcde", "𐐨bced"));
        assert!(!one_edit_apart("𐐨bcde", "𐐨xced"));
        assert!(!one_edit_apart("abcde", "abc"));
    }

    #[test]
    fn tail_typo_matches_survive_common_or_unavailable_raw_anchors() {
        let options = SearchOptions { legacy_stems: false, stem_boost: 0.0, synonym_boost: 0.0, ..SearchOptions::default() };
        for (query, word, repeated) in [
            ("zavreklm", "zaverklm", "zznotmatch "),
            ("suici", "siuci", "normal satır "),
        ] {
            let text = repeated.repeat(35_000) + "𝄞 " + word;
            assert!(text.len() > SNIPPET_SCAN_BYTES);
            let terms = query_terms(query);
            let matcher = Matcher::new(&terms, &options);
            assert_eq!(terms_present(&text, &[Matcher::new(&terms, &options)]), [true], "{query}");
            let actual = matcher.page_ranges(&text);
            assert_eq!(actual, matcher.ranges(&text), "{query}: preview must not lose the tail");
            assert_eq!(actual.len(), 1);
            assert_eq!(&text[actual[0].0..actual[0].1], word);
            let snips = snippets(&text, &matcher, 1, 100);
            let (excerpt, ranges) = &snips[0];
            let units: Vec<_> = excerpt.encode_utf16().collect();
            assert_eq!(ranges.len(), 1);
            assert_eq!(String::from_utf16(&units[ranges[0].0..ranges[0].1]).unwrap(), word);
        }
        let literal = SearchOptions { expand: false, ..options };
        let word = "f’r’e’q’u’e’n’c’y";
        let text = "normal ".repeat(50_000) + word;
        let matcher = Matcher::new(&query_terms("frequency"), &literal);
        assert_eq!(matcher.page_ranges(&text), matcher.ranges(&text));
        assert_eq!(matcher.page_ranges(&text).len(), 1);
    }

    #[test]
    fn lexical_windows_and_best_pages_are_stable_across_complete_score_ties() {
        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let mut writer = index.writer().unwrap();
        for i in (0..100).rev() {
            index.add(&writer, &format!("f{i:03}.pdf"), 1, &multi_page(&["zavreklm", "zavreklm", "zavreklm"])).unwrap();
        }
        writer.commit().unwrap();
        index.reload().unwrap();
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let complete = index.search_counted("zavreklm", &filter, usize::MAX).unwrap();
        assert_eq!(complete.hits.len(), 100);
        assert_eq!(complete.total_files, 100);
        assert!(complete.hits.iter().all(|h| h.page == 0));
        assert_eq!(complete.hits[0].path, "f000.pdf");
        for limit in [0, 1, 5, 30, 100] {
            let limited = index.search_counted("zavreklm", &filter, limit).unwrap();
            assert_eq!(limited.total_files, 100);
            assert_eq!(limited.hits.iter().map(|h| (&h.path, h.page)).collect::<Vec<_>>(),
                complete.hits[..limit].iter().map(|h| (&h.path, h.page)).collect::<Vec<_>>());
        }
    }

    #[test]
    fn filename_numeric_parts_share_query_adjacency_without_losing_number_prefixes() {
        let amount = NumericRequirements::new("8.158,00 TL");
        assert!(amount.matches_filename("report_8_158_00.txt"));
        assert!(!amount.matches_filename("report_8_foo_158_bar_00.txt"));
        assert!(amount.matches("Tutar 8.158,00 TL"));
        assert!(!amount.matches("8 adet, 158 sıra, 00 oran"));
        let date = NumericRequirements::new("2023");
        assert!(date.matches_filename("IMG_20231117.jpg"));
        assert!(!date.matches("20231117"));
        assert!(NumericRequirements::new("ÖR-CAHNFY-27454").matches_filename("OCR garbled the code"));
        assert!(NumericRequirements::new("12'34").matches("12’34"));
        assert!(NumericRequirements::new("\"8.158,00\"").matches_filename("handled by the separate exact phrase requirement"));
    }
}
