//! Text processing for the labeller: sentence units, tokens, speech-to-text
//! tolerant name matching and the small cue lexicons.

use super::types::Span;

/// A word of a unit with its place in the original text.
#[derive(Clone, Debug)]
pub struct Tok {
    /// Lowercased.
    pub lower: String,
    pub span: Span,
    pub capitalized: bool,
    /// First word of its sentence (a capital there says nothing about names).
    pub sentence_start: bool,
}

pub fn word_count(s: &str) -> usize {
    s.split_whitespace().count()
}

/// Alphanumeric runs of `text` (an apostrophe inside a word stays: "don't").
pub fn tokenize(text: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut start: Option<usize> = None;
    let mut sentence_start = true;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i <= chars.len() {
        let (pos, c) = chars.get(i).copied().unwrap_or((text.len(), ' '));
        let in_word = c.is_alphanumeric()
            || (c == '\''
                && start.is_some()
                && chars.get(i + 1).is_some_and(|n| n.1.is_alphanumeric()));
        if in_word {
            if start.is_none() {
                start = Some(pos);
            }
        } else {
            if let Some(s) = start.take() {
                let word = &text[s..pos];
                toks.push(Tok {
                    lower: word.to_lowercase(),
                    span: Span::new(s, pos),
                    capitalized: word.chars().next().is_some_and(|c| c.is_uppercase()),
                    sentence_start,
                });
                sentence_start = false;
            }
            if matches!(c, '.' | '!' | '?' | '\n') {
                sentence_start = true;
            }
        }
        i += 1;
    }
    toks
}

pub const STOPWORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "if", "so", "to", "of", "in", "on", "for", "with", "at",
    "by", "from", "it", "its", "is", "are", "was", "were", "be", "been", "being", "this", "that",
    "these", "those", "i", "me", "my", "we", "our", "you", "your", "he", "she", "they", "them",
    "do", "does", "did", "have", "has", "had", "will", "would", "can", "could", "should", "just",
    "also", "then", "than", "there", "here", "what", "which", "who", "how", "why", "when", "where",
    "not", "no", "yes", "as", "up", "out", "about", "into", "over", "some", "any", "all", "more",
    "make", "let", "lets", "need", "want", "like", "get", "got", "see", "now", "one", "thing",
    "things", "please", "okay", "ok", "really", "very", "much", "too", "still", "again", "going",
    "gonna", "think", "know", "way", "use", "using", "work", "working", "new",
];

pub fn is_stopword(w: &str) -> bool {
    STOPWORDS.contains(&w)
}

/// Content words of a unit: lowercase, no stopwords, at least 3 characters.
pub fn content_terms(text: &str) -> Vec<String> {
    tokenize(text)
        .into_iter()
        .map(|t| t.lower)
        .filter(|w| w.chars().count() >= 3 && !is_stopword(w))
        .collect()
}

/// `word` without its plural or possessive ending.
pub fn singular(word: &str) -> String {
    let word = word.strip_suffix("'s").unwrap_or(word);
    match word.strip_suffix("ies") {
        Some(stem) if stem.len() > 2 => format!("{stem}y"),
        _ => match word.strip_suffix('s') {
            Some(stem) if stem.len() > 2 && !stem.ends_with(['s', 'u', 'i']) => stem.to_owned(),
            _ => word.to_owned(),
        },
    }
}

// ---- units ----

fn list_marker_len(line: &str) -> Option<usize> {
    let t = line.trim_start();
    let lead = line.len() - t.len();
    let first = t.chars().next()?;
    if matches!(first, '-' | '*' | '•') {
        let space = t[first.len_utf8()..]
            .chars()
            .next()
            .filter(|c| c.is_whitespace())?;
        return Some(lead + first.len_utf8() + space.len_utf8());
    }
    if first.is_ascii_digit() {
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        let rest = &t[digits..];
        if rest.starts_with('.') || rest.starts_with(')') {
            let space = rest[1..].chars().next().filter(|c| c.is_whitespace())?;
            return Some(lead + digits + 1 + space.len_utf8());
        }
    }
    None
}

const ABBREVIATIONS: &[&str] = &[
    "e.g", "i.e", "vs", "etc", "mr", "mrs", "dr", "approx", "fig",
];

fn ends_with_abbreviation(s: &str) -> bool {
    let lower = s.to_lowercase();
    ABBREVIATIONS.iter().any(|a| {
        lower.ends_with(a)
            && lower[..lower.len() - a.len()]
                .chars()
                .last()
                .is_none_or(|c| !c.is_alphanumeric())
    })
}

/// Cuts `text` into sentence units, as spans of `text` (trimmed, in order).
/// Fenced code blocks and list items stay whole. A fragment under 4 words joins
/// its neighbour unless `names_project` says it names one. A run-on over 60 words
/// is cut at its commas and conjunctions.
pub fn split_units(text: &str, names_project: &dyn Fn(&str) -> bool) -> Vec<Span> {
    let mut raw: Vec<Span> = Vec::new();
    let mut atomic: Vec<bool> = Vec::new();
    let mut offset = 0usize;
    let mut in_fence = false;
    let mut fence_start = 0usize;
    for line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_fence {
                raw.push(Span::new(fence_start, line_start + line.trim_end().len()));
                atomic.push(true);
                in_fence = false;
            } else {
                in_fence = true;
                fence_start = line_start;
            }
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if let Some(marker) = list_marker_len(line) {
            raw.push(Span::new(
                line_start + marker,
                line_start + line.trim_end().len(),
            ));
            atomic.push(true);
            continue;
        }
        // sentence split inside one line
        let line_trim_end = line.trim_end().len();
        let mut sent_start = line.len() - line.trim_start().len();
        let bytes: Vec<(usize, char)> = line[..line_trim_end].char_indices().collect();
        for (k, &(i, c)) in bytes.iter().enumerate() {
            if matches!(c, '.' | '!' | '?') {
                let next = bytes.get(k + 1).map(|x| x.1);
                let boundary = next.is_none_or(char::is_whitespace);
                if boundary && !(c == '.' && ends_with_abbreviation(&line[sent_start..i])) {
                    let end = i + c.len_utf8();
                    if end > sent_start {
                        raw.push(Span::new(line_start + sent_start, line_start + end));
                        atomic.push(false);
                    }
                    sent_start = end;
                    while let Some(ch) = line[sent_start..line_trim_end].chars().next() {
                        if ch.is_whitespace() {
                            sent_start += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                }
            }
        }
        if sent_start < line_trim_end {
            raw.push(Span::new(
                line_start + sent_start,
                line_start + line_trim_end,
            ));
            atomic.push(false);
        }
    }
    if in_fence {
        // unterminated fence: keep what was typed as one unit
        raw.push(Span::new(fence_start, text.trim_end().len()));
        atomic.push(true);
    }

    // join short fragments to a neighbour
    let mut merged: Vec<(Span, bool)> = Vec::new();
    let mut pending: Option<Span> = None;
    for (span, at) in raw.into_iter().zip(atomic) {
        let words = word_count(span.slice(text));
        let short = !at && words < 4 && !names_project(span.slice(text));
        if short {
            pending = Some(match pending {
                Some(p) => Span::new(p.start as usize, span.end as usize),
                None => span,
            });
            continue;
        }
        let span = match pending.take() {
            Some(p) => Span::new(p.start as usize, span.end as usize),
            None => span,
        };
        merged.push((span, at));
    }
    if let Some(p) = pending {
        match merged.last_mut() {
            Some((last, _)) => *last = Span::new(last.start as usize, p.end as usize),
            None => merged.push((p, false)),
        }
    }

    // cut run-ons
    let mut out = Vec::new();
    for (span, at) in merged {
        if at || word_count(span.slice(text)) <= 60 {
            out.push(span);
        } else {
            out.extend(cut_run_on(text, span));
        }
    }
    out
}

fn cut_run_on(text: &str, span: Span) -> Vec<Span> {
    let s = span.slice(text);
    let mut cuts: Vec<usize> = Vec::new(); // byte offsets inside s where a new unit starts
    let mut words_since = 0usize;
    let mut last_candidate: Option<usize> = None;
    let mut pos = 0usize;
    for word in s.split_inclusive(char::is_whitespace) {
        let w = word.trim();
        words_since += 1;
        let end = pos + word.len();
        let boundary = w.ends_with(',') || w.ends_with(';');
        let next_is_conj = s[end..].split_whitespace().next().is_some_and(|n| {
            matches!(
                n.to_lowercase().as_str(),
                "and" | "but" | "then" | "so" | "because"
            )
        });
        if (boundary || next_is_conj) && words_since >= 12 {
            last_candidate = Some(end);
        }
        if words_since >= 45 {
            let cut = last_candidate.unwrap_or(end);
            if cut < s.len() {
                cuts.push(cut);
            }
            words_since = 0;
            last_candidate = None;
        }
        pos = end;
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    for cut in cuts.into_iter().chain(std::iter::once(s.len())) {
        let piece = &s[start..cut];
        let lead = piece.len() - piece.trim_start().len();
        let trail = piece.trim_end().len();
        if trail > lead {
            out.push(Span::new(
                span.start as usize + start + lead,
                span.start as usize + start + trail,
            ));
        }
        start = cut;
    }
    out
}

// ---- phonetic key ----

/// A Metaphone-style key: words that sound alike collapse to one key
/// ("tidepool"/"tied pool"). Not full Double Metaphone; it only has to catch what
/// a speech-to-text engine does to a name.
pub fn phonetic(word: &str) -> String {
    let w: Vec<char> = word
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    if w.is_empty() {
        return String::new();
    }
    let mut i = 0;
    let mut out = String::new();
    match (w[0], w.get(1)) {
        ('k' | 'g' | 'p', Some('n')) | ('w', Some('r')) => i = 1,
        ('x', _) => {
            out.push('s');
            i = 1;
        }
        ('w', Some('h')) => i = 1,
        _ => {}
    }
    let is_vowel = |c: char| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u');
    let mut prev = '\0';
    while i < w.len() {
        let c = w[i];
        let next = w.get(i + 1).copied().unwrap_or('\0');
        let after = w.get(i + 2).copied().unwrap_or('\0');
        if c == prev && c != 'c' {
            i += 1;
            continue;
        }
        let push = |s: &str, out: &mut String| out.push_str(s);
        match c {
            'a' | 'e' | 'i' | 'o' | 'u' => {
                if i == 0 {
                    push("a", &mut out);
                }
            }
            'b' => {
                if !(prev == 'm' && i + 1 == w.len()) {
                    push("b", &mut out)
                }
            }
            'c' => {
                if next == 'i' && after == 'a' || (next == 'h') {
                    push("x", &mut out);
                    if next == 'h' {
                        i += 1;
                    }
                } else if matches!(next, 'e' | 'i' | 'y') {
                    push("s", &mut out);
                } else if next == 'k' {
                    push("k", &mut out);
                    i += 1;
                } else {
                    push("k", &mut out);
                }
            }
            'd' => {
                if next == 'g' && matches!(after, 'e' | 'i' | 'y') {
                    push("j", &mut out);
                    i += 1;
                } else {
                    push("t", &mut out);
                }
            }
            'g' => {
                if next == 'h' && !is_vowel(after) {
                    // silent gh (night, light)
                } else if next == 'n' && i + 2 >= w.len() {
                    // sign
                } else if matches!(next, 'e' | 'i' | 'y') {
                    push("j", &mut out);
                } else {
                    push("k", &mut out);
                }
            }
            'h' => {
                if is_vowel(next) && !matches!(prev, 'c' | 's' | 'p' | 't' | 'g') {
                    push("h", &mut out);
                }
            }
            'k' => {
                if prev != 'c' {
                    push("k", &mut out)
                }
            }
            'p' => {
                if next == 'h' {
                    push("f", &mut out);
                    i += 1;
                } else {
                    push("p", &mut out);
                }
            }
            'q' => push("k", &mut out),
            's' => {
                if next == 'h' || (next == 'i' && matches!(after, 'o' | 'a')) {
                    push("x", &mut out);
                    if next == 'h' {
                        i += 1;
                    }
                } else {
                    push("s", &mut out);
                }
            }
            't' => {
                if next == 'h' {
                    push("0", &mut out);
                    i += 1;
                } else if next == 'i' && matches!(after, 'o' | 'a') {
                    push("x", &mut out);
                } else {
                    push("t", &mut out);
                }
            }
            'v' => push("f", &mut out),
            'w' | 'y' => {
                if is_vowel(next) {
                    push(&c.to_string(), &mut out);
                }
            }
            'x' => push("ks", &mut out),
            'z' => push("s", &mut out),
            _ => push(&c.to_string(), &mut out),
        }
        prev = c;
        i += 1;
    }
    out
}

// ---- name matching ----

/// Words a person says between the parts of a written name ("bloc dot geo").
const NAME_GLUE: &[&str] = &["dot", "dash", "hyphen", "underscore"];

/// An alias prepared for matching.
#[derive(Clone, Debug)]
pub struct AliasForm {
    /// Lowercase, letters and digits only, no spaces: "tidepool".
    pub joined: String,
    pub phon: String,
    pub token_count: usize,
    /// A plain English word: counts only when it reads as a name.
    pub common: bool,
}

pub const COMMON_WORDS: &[&str] = &[
    "wallet", "punch", "mice", "orchard", "lumen", "harbor", "bridge", "garden", "market",
    "signal", "spark", "pilot", "atlas", "compass", "ledger", "beacon", "canvas", "forge", "relay",
    "summit", "river", "stone", "light", "paper", "cloud", "field", "table", "board", "house",
    "story", "dash", "flow", "pulse", "echo", "nest", "loop", "grid", "link", "mint", "plan",
];

impl AliasForm {
    pub fn new(text: &str) -> Option<AliasForm> {
        let toks: Vec<String> = tokenize(text).into_iter().map(|t| t.lower).collect();
        if toks.is_empty() {
            return None;
        }
        let joined: String = toks.concat();
        if joined.chars().count() < 2 {
            return None;
        }
        let common = toks.len() == 1
            && (joined.chars().count() <= 3 || COMMON_WORDS.contains(&joined.as_str()));
        Some(AliasForm {
            phon: phonetic(&joined),
            joined,
            token_count: toks.len(),
            common,
        })
    }
}

/// Words that, right after a name, show it is being used as a name.
const NAME_FOLLOWERS: &[&str] = &[
    "project",
    "repo",
    "app",
    "service",
    "agent",
    "dashboard",
    "backend",
];

/// The best match of any alias form against the words of a unit: `(score, span,
/// alias index)`, score in (0, 1]. 1.0 is an exact spoken or written match;
/// sound-alike and near-spelling matches score less.
pub fn best_alias_match(toks: &[Tok], aliases: &[AliasForm]) -> Option<(f32, Span, usize)> {
    alias_matches(toks, aliases)
        .into_iter()
        .max_by(|a, b| a.0.total_cmp(&b.0).then(b.2.cmp(&a.2)))
}

/// For each alias form that matches, its best `(score, span, alias index)`.
pub fn alias_matches(toks: &[Tok], aliases: &[AliasForm]) -> Vec<(f32, Span, usize)> {
    // Drop "dot"/"dash" glue words that sit between two other words.
    let filtered: Vec<&Tok> = toks
        .iter()
        .enumerate()
        .filter(|(i, t)| !(NAME_GLUE.contains(&t.lower.as_str()) && *i > 0 && *i + 1 < toks.len()))
        .map(|(_, t)| t)
        .collect();
    let mut best: Vec<Option<(f32, Span, usize)>> = vec![None; aliases.len()];
    for start in 0..filtered.len() {
        let mut joined = String::new();
        for len in 1..=3usize {
            let Some(tok) = filtered.get(start + len - 1) else {
                break;
            };
            joined.push_str(&tok.lower);
            let wlen = joined.chars().count();
            let mut phon: Option<String> = None;
            for (ai, alias) in aliases.iter().enumerate() {
                // windows far from the alias's own word count are noise
                if alias.token_count.abs_diff(len) > 1 {
                    continue;
                }
                let alen = alias.joined.chars().count();
                let score = if joined == alias.joined {
                    1.0
                } else if wlen.abs_diff(alen) > 2 || wlen < 4 || alen < 4 {
                    continue;
                } else {
                    let p = phon.get_or_insert_with(|| phonetic(&joined));
                    if !p.is_empty() && p.len() >= 3 && *p == alias.phon {
                        0.9
                    } else if joined.chars().next() == alias.joined.chars().next() {
                        let jw = strsim::jaro_winkler(&joined, &alias.joined);
                        if jw >= 0.92 {
                            0.8 + (jw as f32 - 0.92) * 0.5
                        } else {
                            continue;
                        }
                    } else {
                        continue;
                    }
                };
                if alias.common {
                    let first = filtered[start];
                    let follower = filtered
                        .get(start + len)
                        .is_some_and(|n| NAME_FOLLOWERS.contains(&n.lower.as_str()));
                    let reads_as_name = (first.capitalized && !first.sentence_start) || follower;
                    if !reads_as_name {
                        continue;
                    }
                }
                let span = Span::new(filtered[start].span.start as usize, tok.span.end as usize);
                if best[ai].as_ref().is_none_or(|b| score > b.0) {
                    best[ai] = Some((score, span, ai));
                }
            }
        }
    }
    best.into_iter().flatten().collect()
}

// ---- cues ----

fn lower_starts(text: &str) -> String {
    text.trim_start().to_lowercase()
}

/// 0..1: how clearly the unit announces a change of subject.
pub fn switch_cue(text: &str) -> f32 {
    let l = lower_starts(text);
    const STRONG: &[&str] = &[
        "separately",
        "switching to",
        "switch to",
        "moving on",
        "moving to",
        "on to ",
        "next up",
        "another thing",
        "different thing",
        "one more thing",
        "unrelated",
        "now for ",
        "new topic",
        "different project",
        "in other news",
        "also for ",
        "for the other",
    ];
    if STRONG.iter().any(|c| l.starts_with(c)) {
        return 1.0;
    }
    const MEDIUM: &[&str] = &[
        "also",
        "next",
        "okay",
        "alright",
        "now ",
        "and then",
        "meanwhile",
        "by the way",
    ];
    if MEDIUM.iter().any(|c| l.starts_with(c)) {
        return 0.5;
    }
    // "For Foo," / "In Foo:" openers
    let first = l.split_whitespace().next().unwrap_or("");
    if matches!(first, "for" | "on" | "in" | "regarding" | "about")
        && (l.contains(',') || l.contains(':'))
    {
        let head = l.split([',', ':']).next().unwrap_or("");
        if word_count(head) <= 4 {
            return 0.6;
        }
    }
    0.0
}

pub fn general_cue(text: &str) -> f32 {
    let l = text.to_lowercase();
    const CUES: &[&str] = &[
        "from now on",
        "going forward",
        "every project",
        "all projects",
        "all of the projects",
        "all agents",
        "every agent",
        "across the fleet",
        "the fleet",
        "standing rule",
        "as a rule",
        "in general",
        "whenever you",
        "every time you",
        "never ever",
        "always make sure",
        "every task",
        "all tasks",
        "for everything",
    ];
    let hits = CUES.iter().filter(|c| l.contains(**c)).count();
    (hits as f32 * 0.7).min(1.0)
}

pub fn noise_cue(text: &str) -> f32 {
    let l = text.to_lowercase();
    const CUES: &[&str] = &[
        "tell him",
        "tell her",
        "text him",
        "text her",
        "my mom",
        "my dad",
        "my wife",
        "my brother",
        "dinner",
        "lunch",
        "birthday",
        "happy birthday",
        "love you",
        "call me back",
        "see you",
        "this weekend",
        "tonight",
        "groceries",
        "doctor",
        "flight",
        "hotel",
        "reminder to myself",
    ];
    let hits = CUES.iter().filter(|c| l.contains(**c)).count();
    (hits as f32 * 0.5).min(1.0)
}

/// Whether a unit reads as a decision (used by the "decisions only" search filter).
pub fn decision_cue(text: &str) -> bool {
    let l = text.to_lowercase();
    const CUES: &[&str] = &[
        "let's",
        "lets ",
        "instead of",
        "don't",
        "do not",
        "never",
        "always",
        "switch to",
        "from now on",
        "remove",
        "we should",
        "i decided",
        "decided to",
        "actually",
        "rather than",
        "going with",
        "go with",
        "drop the",
        "stop ",
    ];
    CUES.iter().any(|c| l.contains(c))
}

pub fn is_question(text: &str) -> bool {
    text.trim_end().ends_with('?')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(text: &str) -> Vec<String> {
        split_units(text, &|_| false)
            .into_iter()
            .map(|s| s.slice(text).to_string())
            .collect()
    }

    #[test]
    fn sentences_split_and_spans_slice_back_to_the_original() {
        let text = "Fix the login page. Then ship the release candidate today! Does it build? Yes it does build fine.";
        let u = units(text);
        assert_eq!(
            u,
            vec![
                "Fix the login page.",
                "Then ship the release candidate today!",
                "Does it build? Yes it does build fine.",
            ]
        );
    }

    #[test]
    fn short_fragments_join_a_neighbour_unless_they_name_a_project() {
        let text = "Make the importer much faster for large files. Thanks. Next, update the docs for the export command.";
        let u = units(text);
        assert_eq!(u.len(), 2, "{u:?}");
        assert!(u[1].starts_with("Thanks. Next,"), "{u:?}");
        let named: Vec<String> = split_units(text, &|s| s.contains("Thanks"))
            .into_iter()
            .map(|s| s.slice(text).to_string())
            .collect();
        assert_eq!(named.len(), 3, "{named:?}");
        assert_eq!(named[1], "Thanks.");
    }

    #[test]
    fn list_markers_followed_by_wide_whitespace_keep_the_item_text() {
        for gap in ['\u{202F}', '\u{00A0}', '\u{3000}', ' '] {
            let bullet = format!("-{gap}fix the failing importer test\n*{gap}update the docs page");
            assert_eq!(
                units(&bullet),
                vec!["fix the failing importer test", "update the docs page"],
                "bullet gap {gap:?}"
            );
            for close in ['.', ')'] {
                let numbered = format!("1{close}{gap}fix the failing importer test\n12{close}{gap}update the docs page");
                assert_eq!(
                    units(&numbered),
                    vec!["fix the failing importer test", "update the docs page"],
                    "numbered gap {gap:?} {close:?}"
                );
            }
        }
    }

    #[test]
    fn code_blocks_and_list_items_stay_whole() {
        let text = "Here is the change.\n```rust\nfn main() {\n    println!(\"a. b. c.\");\n}\n```\n- first item. with a dot\n- second item\nAnd that is all of it for now.";
        let u = units(text);
        assert!(
            u.iter()
                .any(|s| s.starts_with("```rust") && s.ends_with("```")),
            "{u:?}"
        );
        assert!(u.contains(&"first item. with a dot".to_string()), "{u:?}");
        assert!(u.contains(&"second item".to_string()), "{u:?}");
    }

    #[test]
    fn abbreviations_decimals_and_dotted_names_do_not_split() {
        let text = "Use a fast store, e.g. sqlite version 3.45 for the bloc.geo service today. Then test it.";
        let u = units(text);
        assert_eq!(u.len(), 1, "{u:?}");
    }

    #[test]
    fn run_ons_over_sixty_words_are_cut_near_a_comma_or_conjunction() {
        let sentence: Vec<String> = (0..130)
            .map(|i| {
                if i % 20 == 19 {
                    format!("word{i},")
                } else {
                    format!("word{i}")
                }
            })
            .collect();
        let text = sentence.join(" ");
        let u = units(&text);
        assert!(u.len() >= 3, "{}", u.len());
        for piece in &u {
            assert!(word_count(piece) <= 60, "{}", word_count(piece));
        }
        // nothing lost, nothing duplicated
        let rejoined = u.join(" ");
        assert_eq!(rejoined, text);
    }

    #[test]
    fn units_never_overlap_and_stay_on_char_boundaries() {
        let text = "Ça va très bien aujourd'hui, merci beaucoup. 日本語の文です。 Another plain sentence goes here? Okay.";
        let spans = split_units(text, &|_| false);
        let mut prev_end = 0u32;
        for s in &spans {
            assert!(s.start >= prev_end);
            assert!(
                text.is_char_boundary(s.start as usize) && text.is_char_boundary(s.end as usize)
            );
            prev_end = s.end;
        }
        assert!(!spans.is_empty());
    }

    #[test]
    fn phonetic_keys_collapse_sound_alikes() {
        assert_eq!(phonetic("tidepool"), phonetic("tidepoole"));
        assert_eq!(phonetic("night"), phonetic("nite"));
        assert_eq!(phonetic("phone"), phonetic("fone"));
        assert_eq!(phonetic("knight"), phonetic("night"));
        assert_ne!(phonetic("tidepool"), phonetic("harbor"));
    }

    fn matches(text: &str, aliases: &[&str]) -> Option<(f32, String, usize)> {
        let forms: Vec<AliasForm> = aliases.iter().filter_map(|a| AliasForm::new(a)).collect();
        best_alias_match(&tokenize(text), &forms)
            .map(|(s, sp, i)| (s, sp.slice(text).to_string(), i))
    }

    #[test]
    fn names_match_exact_split_dotted_and_misheard() {
        let (s, w, _) = matches("deploy tide pool tonight", &["tidepool"]).unwrap();
        assert_eq!(s, 1.0);
        assert_eq!(w, "tide pool");
        let (s, _, _) = matches("push the Bloc dot geo build", &["blocgeo"]).unwrap();
        assert_eq!(s, 1.0);
        let (s, _, _) = matches("push the bloc.geo build", &["bloc geo"]).unwrap();
        assert_eq!(s, 1.0);
        let (s, w, _) = matches("fix the tidepoole export", &["tidepool"]).unwrap();
        assert!((0.8..1.0).contains(&s), "{s}");
        assert_eq!(w, "tidepoole");
        assert!(matches("fix the export button", &["tidepool"]).is_none());
    }

    #[test]
    fn common_word_names_count_only_when_they_read_as_names() {
        assert!(matches("the orchard is full of apples", &["orchard"]).is_none());
        assert!(matches("we should open the Orchard release", &["orchard"]).is_some());
        assert!(matches("update the orchard project today", &["orchard"]).is_some());
        // a capital at the start of a sentence says nothing
        assert!(matches("Orchard trees need water", &["orchard"]).is_none());
    }

    #[test]
    fn short_unrelated_words_do_not_fuzzy_match() {
        assert!(matches("make it fast", &["tidepool"]).is_none());
        assert!(matches("the pool is open", &["tidepool"]).is_none());
    }

    #[test]
    fn cues_are_graded() {
        assert_eq!(switch_cue("Separately, fix the thing"), 1.0);
        assert_eq!(switch_cue("Also make it faster"), 0.5);
        assert!(switch_cue("For Harbor, add a retry") > 0.0);
        assert_eq!(switch_cue("Make it faster"), 0.0);
        assert!(general_cue("From now on always run the tests across the fleet") >= 1.0);
        assert_eq!(general_cue("fix the button"), 0.0);
        assert!(noise_cue("tell him dinner is at eight") >= 1.0);
        assert!(decision_cue("Let's drop the legacy importer"));
        assert!(is_question("does it work?"));
    }
}
