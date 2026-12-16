//! Turkish search normalization, mirroring the measured laboratory rules.
//!
//! `İ`→`i` and `I`→`ı` are applied *before* Unicode lowercasing; generic
//! lowercasing alone maps `I` to `i`, which corrupts Turkish words.

use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// NFC + Turkish-aware lowercase.
pub fn turkish_lower(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.nfc() {
        match ch {
            'I' => out.push('ı'),
            'İ' => out.push('i'),
            other => out.extend(other.to_lowercase()),
        }
    }
    out.nfc().collect()
}

/// Sort key for Turkish alphabetical order, case-insensitive: ç after c,
/// ğ after g, ı before i, ö after o, ş after s, ü after u. A run of digits
/// sorts by its value ("rapor 9" before "rapor 10"); punctuation and spaces
/// come before letters.
pub fn collation_key(text: &str) -> Vec<u32> {
    const ALPHABET: &str = "abcçdefgğhıijklmnoöpqrsştuüvwxyz";
    let lower = turkish_lower(text);
    let mut key = Vec::with_capacity(lower.len() + 4);
    let mut chars = lower.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_digit() {
            let mut digits = vec![ch];
            while let Some(&next) = chars.peek() {
                if !next.is_ascii_digit() {
                    break;
                }
                digits.push(next);
                chars.next();
            }
            let start = digits.iter().position(|d| *d != '0').unwrap_or(digits.len() - 1);
            let significant = &digits[start..];
            key.push(100);
            key.push(significant.len() as u32);
            key.extend(significant.iter().map(|d| *d as u32));
            continue;
        }
        let base = match ch {
            'â' => 'a',
            'î' => 'i',
            'û' => 'u',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'á' | 'à' | 'ä' => 'a',
            'ó' | 'ò' => 'o',
            'ú' | 'ù' => 'u',
            'í' | 'ì' | 'ï' => 'i',
            'ñ' => 'n',
            other => other,
        };
        if let Some(index) = ALPHABET.chars().position(|a| a == base) {
            key.push(1_000 + index as u32);
        } else if base.is_alphanumeric() {
            key.push(10_000 + base as u32);
        } else if base.is_whitespace() {
            key.push(1);
        } else {
            key.push(2 + (base as u32).min(90));
        }
    }
    key
}

/// Search-only ASCII folding of Turkish letters (never for OCR scoring).
pub fn ascii_fold(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            'ç' => 'c',
            'ğ' => 'g',
            'ı' => 'i',
            'ö' => 'o',
            'ş' => 's',
            'ü' => 'u',
            'â' => 'a',
            'î' => 'i',
            'û' => 'u',
            'Ç' => 'C',
            'Ğ' => 'G',
            'İ' => 'I',
            'Ö' => 'O',
            'Ş' => 'S',
            'Ü' => 'U',
            'Â' => 'A',
            'Î' => 'I',
            'Û' => 'U',
            other => other,
        })
        .collect()
}

/// Content-word tokens; internal apostrophes stay inside a token (Ankara'da).
pub fn tokenize(text: &str) -> Vec<(usize, usize)> {
    token_spans(text).collect()
}

/// Lazy form of `tokenize`, so consumers such as snippets can stop without
/// scanning or allocating spans for the rest of a large page.
pub fn token_spans(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || loop {
        let (start, ch) = chars.next()?;
        if !is_word(ch) {
            continue;
        }
        let mut end = start + ch.len_utf8();
        while let Some(&(index, next)) = chars.peek() {
            if is_word(next) || is_combining_mark(next) {
                end = index + next.len_utf8();
                chars.next();
            } else if next == '\'' || next == '’' {
                let mut lookahead = chars.clone();
                lookahead.next();
                match lookahead.peek() {
                    Some(&(_, after)) if is_word(after) => {
                        chars.next();
                    }
                    _ => break,
                }
            } else {
                break;
            }
        }
        return Some((start, end));
    })
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decomposed_marks_belong_to_the_original_word_span() {
        let text = "𝄞 U\u{308}CRET I\u{307}STANBUL Ankara’da\u{302} \u{308}son";
        let tokens: Vec<&str> = token_spans(text).map(|(s, e)| &text[s..e]).collect();
        assert_eq!(tokens, ["U\u{308}CRET", "I\u{307}STANBUL", "Ankara’da\u{302}", "son"]);
        assert_eq!(turkish_lower(tokens[0]), "ücret");
        assert_eq!(turkish_lower(tokens[1]), "istanbul");
        assert_eq!(turkish_lower(tokens[2]), "ankara’dâ");
    }

    #[test]
    fn dotted_and_dotless_i_keep_turkish_meaning() {
        assert_eq!(turkish_lower("ISPARTA İSTANBUL ışık"), "ısparta istanbul ışık");
        assert_eq!(turkish_lower("SÖZLEŞMESİ"), "sözleşmesi");
    }

    #[test]
    fn collation_follows_the_turkish_alphabet_and_number_values() {
        let mut names = vec!["dosya10.pdf", "Şubat.pdf", "çizelge.pdf", "Ilık.pdf", "İzin.pdf", "cari.pdf", "dosya2.pdf", "saat.pdf", "dosya002.pdf", "ödeme.pdf", "Ozan.pdf"];
        names.sort_by_cached_key(|n| collation_key(n));
        assert_eq!(
            names,
            ["cari.pdf", "çizelge.pdf", "dosya2.pdf", "dosya002.pdf", "dosya10.pdf", "Ilık.pdf", "İzin.pdf", "Ozan.pdf", "ödeme.pdf", "saat.pdf", "Şubat.pdf"]
        );
    }

    #[test]
    fn ascii_folding_matches_unaccented_queries() {
        assert_eq!(ascii_fold(&turkish_lower("Öğrenci Şirketi")), "ogrenci sirketi");
    }

    #[test]
    fn apostrophe_suffix_stays_in_token_but_trailing_quote_does_not() {
        let text = "Ankara'da T.C.'nin 'alıntı'";
        let tokens: Vec<&str> = tokenize(text).into_iter().map(|(s, e)| &text[s..e]).collect();
        assert_eq!(tokens, ["Ankara'da", "T", "C", "nin", "alıntı"]);
    }
}
