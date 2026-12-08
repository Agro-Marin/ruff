use bstr::ByteSlice;
use memchr::memmem::Finder;
use unicode_normalization::UnicodeNormalization;

use crate::tokenizer::{is_identifier_continuation, is_identifier_start};

#[derive(Debug, Clone)]
pub struct NameMatcher<'a> {
    finder: Finder<'a>,
    identifier: Option<&'a str>,
}

impl<'a> NameMatcher<'a> {
    pub fn new(name: &'a str) -> Self {
        Self {
            finder: Finder::new(name),
            identifier: Some(name),
        }
    }

    pub fn keyword(keyword: &'a str) -> Self {
        Self {
            finder: Finder::new(keyword),
            identifier: None,
        }
    }

    pub fn may_match(&self, source: &str) -> bool {
        let bytes = source.as_bytes();
        let len = self.finder.needle().len();
        if self
            .finder
            .find_iter(bytes)
            .any(|start| has_identifier_boundaries(bytes, start, start + len))
        {
            return true;
        }

        let Some(name) = self.identifier else {
            return false;
        };
        unicode_identifiers(source).any(|word| word.nfkc().eq(name.chars()))
    }
}

fn unicode_identifiers(mut source: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        loop {
            let index = source.as_bytes().find_non_ascii_byte()?;
            let (ascii, rest) = source.split_at(index);
            let mut chars = rest.chars();
            let first = chars.next()?;
            if !is_identifier_continuation(first) {
                source = chars.as_str();
                continue;
            }

            let start = ascii.trim_end_matches(is_identifier_continuation).len();
            let remaining = chars
                .as_str()
                .trim_start_matches(is_identifier_continuation);
            let word = &source[start..source.len() - remaining.len()];
            source = remaining;
            if word.starts_with(is_identifier_start) {
                return Some(word);
            }
        }
    })
}

fn has_identifier_boundaries(source: &[u8], start: usize, end: usize) -> bool {
    (start == 0 || !is_ascii_identifier_continue(source[start - 1]))
        && source
            .get(end)
            .is_none_or(|byte| !is_ascii_identifier_continue(*byte))
}

fn is_ascii_identifier_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

#[cfg(test)]
mod tests {
    use super::NameMatcher;

    #[test]
    fn identifier_boundaries() {
        let matcher = NameMatcher::new("x");
        assert!(matcher.may_match("x"));
        assert!(matcher.may_match("x = 1"));
        assert!(matcher.may_match("obj.x"));
        assert!(matcher.may_match("x()"));
        assert!(matcher.may_match("exclude = x"));
        assert!(matcher.may_match("xx + x"));

        assert!(!matcher.may_match(""));
        assert!(!matcher.may_match("exclude = 10"));
        assert!(!matcher.may_match("ax"));
        assert!(!matcher.may_match("x1"));
        assert!(!matcher.may_match("1x"));
        assert!(!matcher.may_match("_x"));
        assert!(!matcher.may_match("x_"));
    }

    #[test]
    fn strings_and_comments_are_candidates() {
        let matcher = NameMatcher::new("name");
        assert!(matcher.may_match(r#""name""#));
        assert!(matcher.may_match("# name"));
    }

    #[test]
    fn unrelated_unicode_does_not_match() {
        let matcher = NameMatcher::new("C");
        assert!(!matcher.may_match("# note — a comment"));
        assert!(!matcher.may_match("# café"));
        assert!(!matcher.may_match("# 中文"));
        assert!(!matcher.may_match("# שלום"));
        assert!(!matcher.may_match("# 🦀"));
        assert!(!matcher.may_match("# q\u{301}"));
        assert!(matcher.may_match("# café\nC = 1"));
        assert!(NameMatcher::new("café").may_match("café = 1"));
    }

    #[test]
    fn normalization_can_change_identifiers() {
        let matcher = NameMatcher::new("C");
        assert!(matcher.may_match("𝒞 = 1"));
        assert!(matcher.may_match("Ｃ = 1"));
        assert!(NameMatcher::new("ffi").may_match("ﬃ = 1"));
        assert!(NameMatcher::new("café").may_match("cafe\u{301} = 1"));
    }

    #[test]
    fn non_identifier_punctuation() {
        let matcher = NameMatcher::new("C");
        assert!(!matcher.may_match("# …"));
        assert!(matcher.may_match("obj.C  # …"));
    }

    #[test]
    fn normalized_whole_identifier() {
        let source = "obj.myＣache";
        assert!(!NameMatcher::new("C").may_match(source));
        assert!(NameMatcher::new("myCache").may_match(source));
        assert!(!NameMatcher::new("C").may_match("obj.Ｃβ"));
        assert!(!NameMatcher::new("f").may_match("obj.ﬃ"));
        assert!(NameMatcher::new("C").may_match(r#"x: "models.Ｃ""#));
    }

    #[test]
    fn skips_to_the_next_unicode_identifier() {
        let source = "ascii…1Ｃ 𝒞β / myＣache — cafe\u{301}";
        let words: Vec<_> = super::unicode_identifiers(source).collect();
        assert_eq!(words, ["𝒞β", "myＣache", "cafe\u{301}"]);
    }

    #[test]
    fn keyword_matches_exact_text() {
        let matcher = NameMatcher::keyword("class");
        assert!(matcher.may_match("class C: pass"));
        assert!(matcher.may_match("class Café: pass"));
        assert!(matcher.may_match("# class"));
        assert!(matcher.may_match(r#""class""#));
        assert!(matcher.may_match("éclass = 1"));
        assert!(!matcher.may_match("# café"));
        assert!(!matcher.may_match("ｃｌａｓｓ = 1"));
        assert!(!matcher.may_match("subclass = 1"));
    }
}
