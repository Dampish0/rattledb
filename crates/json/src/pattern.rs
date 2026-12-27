//! LIKE_REGEX of SQL/JSON paths: PostgreSQL's regular expressions with the
//! flags that XQuery has.
use super::*;
use regex::Regex;
use std::sync::Arc;

/// A pattern as it was written, and compiled.
#[derive(Clone)]
pub(super) struct Pattern {
    pub text: String,
    /// The flags in the order PostgreSQL writes them, each once.
    pub flags: String,
    regex: Arc<Regex>,
}

impl std::fmt::Debug for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.text) }
}

impl Pattern {
    pub fn new(text: String, flags: &str) -> Res<Pattern> {
        for f in flags.chars() {
            if !"ismxq".contains(f) {
                return Err(err("42601", "invalid input syntax for type jsonpath")
                    .with_detail(format!("Unrecognized flag character \"{}\" in LIKE_REGEX predicate.", f)));
            }
        }
        let has = |f: char| flags.contains(f);
        if has('x') && !has('q') {
            return Err(err("0A000", "XQuery \"x\" flag (expanded regular expressions) is not implemented"));
        }
        let mut options = String::new();
        if has('i') { options.push('i'); }
        // XQuery's dot leaves newlines out unless s is given; ^ and $ see
        // the lines only with m. None of it matters in a literal text.
        match (has('q'), has('s'), has('m')) {
            (true, _, _) => options.push('q'),
            (_, false, true) => options.push('n'),
            (_, false, false) => options.push('p'),
            (_, true, true) => options.push('w'),
            (_, true, false) => {}
        }
        let regex = Arc::new(Regex::compile(&text, &options)?);
        Ok(Pattern { text, flags: "ismxq".chars().filter(|f| has(*f)).collect(), regex })
    }

    pub fn matches(&self, text: &str) -> Res<bool> {
        self.regex.on(text, || false)?.regexp_like()
    }
}
