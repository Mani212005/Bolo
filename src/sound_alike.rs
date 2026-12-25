//! Writes the words of the user's vocabulary where speech recognition wrote
//! something that only sounds like them: "AIDUS" and "AI Dios" for "aideos".
//!
//! Two ways to catch one. A line of the vocabulary may name its sound-alikes,
//! `aideos = AIDO, AI DOS`; these are always replaced. Any other word is
//! replaced only if it is no word at all, neither English nor known to Bolo,
//! and is close to a vocabulary word in both sound and spelling. So "ideas",
//! "audio" and "adios" stay whatever the vocabulary has.

use crate::vocab::DEV_TERMS;
use std::ops::Range;

/// Fewer letters than this are too few to tell a sound-alike from chance.
const MIN_LETTERS: usize = 5;
/// Speech recognition splits a name it does not know into this many words.
const MAX_WORDS: usize = 3;

/// One line of vocabulary.txt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub word: String,
    /// What speech recognition writes instead, as the user listed it.
    pub sounds: Vec<String>,
}

impl Term {
    /// `aideos` or `aideos = AIDUS, AIDO, AI DOS`.
    pub fn parse(line: &str) -> Self {
        let (word, sounds) = line.split_once('=').unwrap_or((line, ""));
        Self {
            word: word.trim().to_string(),
            sounds: sounds
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }

    /// As written in the text: a word without capitals gets one at the start
    /// of a sentence, unless it is a command such as `npm`.
    fn written(&self, starts_sentence: bool) -> String {
        let plain = self.word.chars().all(|c| c.is_lowercase());
        if !starts_sentence || !plain || is_dev_term(&self.word) {
            return self.word.clone();
        }
        let mut chars = self.word.chars();
        chars
            .next()
            .into_iter()
            .flat_map(char::to_uppercase)
            .chain(chars)
            .collect()
    }
}

/// A term with everything that stands for it, itself included, as [`plain`].
struct Listed<'a> {
    term: &'a Term,
    named: Vec<String>,
}

fn list(terms: &[Term]) -> Vec<Listed<'_>> {
    terms
        .iter()
        .map(|term| Listed {
            term,
            named: term
                .sounds
                .iter()
                .chain([&term.word])
                .map(|s| plain(s))
                .collect(),
        })
        .collect()
}

/// `text` with every sound-alike of a term replaced by the term.
pub fn correct(text: &str, terms: &[Term]) -> String {
    let terms = list(terms);
    let words = words(text);
    let mut out = String::with_capacity(text.len());
    let (mut done, mut i) = (0, 0);
    while i < words.len() {
        let Some((term, count, ending)) = find(text, &words[i..], &terms) else {
            i += 1;
            continue;
        };
        let start = words[i].start;
        out.push_str(&text[done..start]);
        out.push_str(&term.written(starts_sentence(&text[..start])));
        out.push_str(ending);
        done = words[i + count - 1].end;
        i += count;
    }
    out.push_str(&text[done..]);
    out
}

/// The term that the first of `words` stand for, how many of them, and an
/// ending to keep.
fn find<'a>(
    text: &'a str,
    words: &[Range<usize>],
    terms: &[Listed<'a>],
) -> Option<(&'a Term, usize, &'a str)> {
    let phrases: Vec<&str> = (1..=words.len().min(MAX_WORDS))
        .take_while(|&n| {
            n == 1 || matches!(&text[words[n - 2].end..words[n - 1].start], " " | "-" | ".")
        })
        .map(|n| &text[words[0].start..words[n - 1].end])
        .collect();
    let named = |phrase: &'a str| {
        let whole = plain(phrase);
        terms.iter().find_map(|Listed { term, named }| {
            if named.contains(&whole) {
                return Some((*term, ""));
            }
            let (stem, ending) = split_ending(phrase, term);
            (!ending.is_empty() && named.contains(&plain(stem))).then_some((*term, ending))
        })
    };
    for (n, phrase) in phrases.iter().enumerate().rev() {
        if let Some((term, ending)) = named(phrase) {
            return Some((term, n + 1, ending));
        }
    }
    for (n, phrase) in phrases.iter().enumerate() {
        let parts: Vec<&str> = words[..n + 1].iter().map(|w| &text[w.clone()]).collect();
        // "DOs" in "AI DOs" is a piece of a name, not the word "dos".
        let real = |word: &&str| ordinary(word) && !(n > 0 && mixed_case(word));
        for Listed { term, .. } in terms {
            let (stem, ending) = split_ending(phrase, term);
            if sounds_like(stem, term, n + 1)
                && !parts.iter().all(real)
                // "a aideos" is not one word, whatever it sounds like.
                && (n == 0 || !parts.iter().any(|&part| named(part).is_some()))
            {
                return Some((term, n + 1, ending));
            }
        }
    }
    None
}

/// `Bolo's` is `Bolo` and an ending to keep. But for a term that ends in an s,
/// "AIDO's" is how the whole word was heard.
fn split_ending<'a>(phrase: &'a str, term: &Term) -> (&'a str, &'a str) {
    let own_s = term.word.ends_with(['s', 'S']);
    let at = ["'s", "\u{2019}s"]
        .iter()
        .find_map(|ending| phrase.strip_suffix(ending))
        .map_or(phrase.len(), str::len);
    let kept = if own_s { phrase.len() } else { at };
    (if own_s { phrase } else { &phrase[..at] }, &phrase[kept..])
}

/// What makes two spellings the same words: "AI-DOs" is "AI DOS".
fn plain(words: &str) -> String {
    words
        .to_lowercase()
        .replace(['-', '.'], " ")
        .replace('\u{2019}', "'")
}

/// Whether `phrase`, heard as `count` words, is close to `term`.
fn sounds_like(phrase: &str, term: &Term, count: usize) -> bool {
    if phrase.len().abs_diff(term.word.len()) > 5
        || !phrase.is_ascii()
        || !term.word.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return false;
    }
    let letters = |s: &str| -> Vec<u8> {
        s.bytes()
            .filter(u8::is_ascii_alphabetic)
            .map(|b| b.to_ascii_lowercase())
            .collect()
    };
    let (heard, meant) = (letters(phrase), letters(&term.word));
    if meant.len() < MIN_LETTERS || heard.len() < MIN_LETTERS {
        return false;
    }
    let far = distance(&heard, &meant);
    let allowed = if count > 1 { 1 } else { meant.len() / 3 };
    far <= allowed.min(3)
        && (heard[0] == meant[0] || far <= 1 && vowel(heard[0]) && vowel(meant[0]))
        && sounds(&heard) == sounds(&meant)
}

fn vowel(letter: u8) -> bool {
    matches!(
        letter,
        b'a' | b'e' | b'i' | b'o' | b'u' | b'y' | b'h' | b'w'
    )
}

/// The sounds of a word, roughly: consonants that are easily mistaken for each
/// other are one, and so are all the vowels between two consonants.
fn sounds(letters: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(letters.len());
    for (i, &letter) in letters.iter().enumerate() {
        let next = letters.get(i + 1);
        let sound = match letter {
            _ if vowel(letter) => b'a',
            b'p' if next == Some(&b'h') => b'f',
            b'c' if matches!(next, Some(b'e' | b'i' | b'y')) => b's',
            b'p' => b'b',
            b't' => b'd',
            b'v' => b'f',
            b'c' | b'g' | b'q' => b'k',
            b'x' | b'z' => b's',
            b'm' => b'n',
            other => other,
        };
        if out.last() != Some(&sound) {
            out.push(sound);
        }
    }
    out
}

/// How many letters to add, drop or change to turn `a` into `b`.
fn distance(a: &[u8], b: &[u8]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut corner = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (corner + usize::from(x != y))
                .min(above + 1)
                .min(row[j] + 1);
            corner = above;
        }
    }
    row[b.len()]
}

/// Whether `word` is known: English, or a term Bolo has of its own. Words of
/// one or two letters always are.
fn ordinary(word: &str) -> bool {
    let word = word.to_lowercase().replace('\u{2019}', "'");
    let word = word.strip_suffix("'s").unwrap_or(&word);
    word.len() < 3 || is_dev_term(word) || english(word)
}

/// Capitals after the first letter, but not only capitals: "DOs", "AIDeos".
fn mixed_case(word: &str) -> bool {
    word.chars().skip(1).any(char::is_uppercase) && word.chars().any(char::is_lowercase)
}

fn is_dev_term(word: &str) -> bool {
    DEV_TERMS.iter().any(|(s, _)| s.eq_ignore_ascii_case(word))
}

/// Looks `word` up in the list that `scripts/words/build.py` made: a capital
/// letter begins each word and says how much of the word before to keep. Read
/// through each time, about a millisecond, and only for a word that already
/// sounds like a term.
fn english(word: &str) -> bool {
    let list = include_str!("../assets/words/english.txt").as_bytes();
    let mut current: Vec<u8> = Vec::with_capacity(48);
    for &byte in list {
        if byte.is_ascii_uppercase() {
            if current == word.as_bytes() {
                return true;
            }
            current.truncate(usize::from(byte - b'A'));
        } else {
            current.push(byte);
        }
    }
    current == word.as_bytes()
}

/// Where the words of `text` are: letters and digits, and an apostrophe
/// between them.
fn words(text: &str) -> Vec<Range<usize>> {
    let mut words: Vec<Range<usize>> = Vec::new();
    let mut chars = text.char_indices().peekable();
    let mut inside = false;
    while let Some((at, c)) = chars.next() {
        let joins = matches!(c, '\'' | '\u{2019}')
            && inside
            && chars.peek().is_some_and(|(_, next)| next.is_alphanumeric());
        if c.is_alphanumeric() || c == '_' || joins {
            let end = at + c.len_utf8();
            match words.last_mut() {
                Some(word) if inside => word.end = end,
                _ => words.push(at..end),
            }
            inside = true;
        } else {
            inside = false;
        }
    }
    words
}

/// Whether the next word after `before` is the first of a sentence.
fn starts_sentence(before: &str) -> bool {
    let before = before.trim_end_matches(['"', '\'', '(', '[', '\u{201c}', '\u{2018}']);
    let line = before.trim_end_matches([' ', '\t', '-', '*', '\u{2022}']);
    if line.is_empty() || line.ends_with(['\n', '!', '?']) {
        return true;
    }
    // Not after "e.g." or "...", nor inside "aideos.com/aideos".
    let mut ends = line.chars().rev();
    line.len() < before.len()
        && ends.next() == Some('.')
        && ends.next() != Some('.')
        && ends.next() != Some('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aideos(text: &str) -> String {
        correct(text, &[Term::parse("aideos")])
    }

    #[test]
    fn a_line_may_name_sound_alikes() {
        let term = Term::parse(" aideos = AIDUS, AIDO , AI DOS,");
        assert_eq!(term.word, "aideos");
        assert_eq!(term.sounds, ["AIDUS", "AIDO", "AI DOS"]);
        assert_eq!(Term::parse("Next.js").word, "Next.js");
        assert!(Term::parse("Next.js").sounds.is_empty());
    }

    #[test]
    fn named_sound_alikes_are_always_replaced() {
        let terms = [
            Term::parse("aideos = AIDO, AI DOS, a ideas"),
            Term::parse("Groq = Grok"),
        ];
        for (heard, written) in [
            ("open AIDO and AI DOS", "open aideos and aideos"),
            ("open ai-dos, then Aido.", "open aideos, then aideos."),
            ("the AIDO's page", "the aideos page"),
            ("ask grok, and Grok's docs", "ask Groq, and Groq's docs"),
            ("we have a ideas page", "we have aideos page"),
            // Two words are not the one that was named.
            ("what can AI do now", "what can AI do now"),
        ] {
            assert_eq!(correct(heard, &terms), written);
        }
    }

    #[test]
    fn unknown_words_close_to_a_term_become_the_term() {
        for heard in [
            "AIDOs", "AIDO's", "AIDUS", "Aidus", "AI DOs", "AI-DOs", "AI Dios", "AI deos",
            "AIDeos", "AIDOS", "aidos",
        ] {
            assert_eq!(
                aideos(&format!("open {heard} now")),
                "open aideos now",
                "{heard}"
            );
        }
        assert_eq!(aideos("AIDUS' page"), "Aideos' page");
        let terms = [
            Term::parse("Priya"),
            Term::parse("Vercel"),
            Term::parse("Supabase"),
        ];
        assert_eq!(
            correct("Preya uses Versel and Suppabase", &terms),
            "Priya uses Vercel and Supabase"
        );
        assert_eq!(correct("Preya's page", &terms), "Priya's page");
    }

    #[test]
    fn real_words_stay() {
        for text in [
            "ideas, audio, aids, videos and adios",
            "Ideas. Audio! Aids? Videos, Adios. Audios and aides",
            "IDEAS, AUDIO, AIDS, VIDEOS, ADIOS",
            "a video is a video, and AI ideas are ideas",
            "what AI does, and what AI do we use in the IDEs and the AI IDEs",
            "an API, an iOS app, ADO, AIO and the OS",
            // Too short to guess: ADO is Azure DevOps, AIO is all-in-one.
            "ADOs, ADO's, ados, AIDO, AIO's, AIBOs, ARDO's and AI POS",
        ] {
            assert_eq!(aideos(text), text);
        }
        // Naming some sound-alikes brings no others with them.
        let named = [Term::parse(
            "aideos = AIDUS, AIDO, AI DOS, ADOs, ADO's, AIO's, AIBOs, ARDO's, a ideas",
        )];
        assert_eq!(
            correct("the ADOs and ados", &named),
            "the aideos and aideos"
        );
        for text in [
            "ideas",
            "AI ideas",
            "an ideas page",
            "media ideas",
            "audio",
            "aids",
            "adios",
            "a video",
            "a videos page",
            "what can AI do",
            "AI POS",
            "ADO, AIO and AIBO",
        ] {
            assert_eq!(correct(text, &named), text);
        }
        let terms = ["Notion", "Claude", "Codex", "Linear", "Cursor", "Meetup"].map(Term::parse);
        let text = "The nation in the cloud has a codec, a liner and a curse. Nations meet up";
        assert_eq!(correct(text, &terms), text);
        // Too short to guess: Grok is a real product.
        assert_eq!(correct("Grok", &[Term::parse("Groq")]), "Grok");
    }

    #[test]
    fn a_term_without_capitals_gets_one_at_the_start_of_a_sentence() {
        assert_eq!(
            aideos("aideos is ready. AIDUS works! \"aideos\" and aideos\naideos, e.g. aideos... aideos"),
            "Aideos is ready. Aideos works! \"Aideos\" and aideos\nAideos, e.g. aideos... aideos"
        );
        assert_eq!(
            aideos("see aideos.com and app.aideos.com"),
            "see aideos.com and app.aideos.com"
        );
        assert_eq!(
            correct("iPhone and npm", &["iPhone", "npm"].map(Term::parse)),
            "iPhone and npm"
        );
        assert_eq!(correct("npm install", &[Term::parse("npm")]), "npm install");
        assert_eq!(correct("bolo", &[Term::parse("Bolo")]), "Bolo");
    }

    #[test]
    fn the_word_list_is_read_right() {
        for word in [
            "ideas", "audio", "aids", "videos", "adios", "aardvark", "zoom",
        ] {
            assert!(english(word), "{word}");
        }
        for word in ["aideos", "aidos", "ados", "xqz"] {
            assert!(!english(word), "{word}");
        }
    }

    /// What the vocabulary changes in real transcripts. Prints only what was
    /// replaced and how often, never a sentence.
    ///
    ///   BOLO_TRANSCRIPTS=history.jsonl BOLO_VOCABULARY=vocabulary.txt \
    ///     cargo test vocabulary_changes -- --ignored --nocapture
    #[test]
    #[ignore = "needs BOLO_TRANSCRIPTS and BOLO_VOCABULARY"]
    fn vocabulary_changes() {
        let read = |name: &str| std::fs::read_to_string(std::env::var(name).expect(name)).unwrap();
        let terms: Vec<Term> = read("BOLO_VOCABULARY")
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(Term::parse)
            .collect();
        let terms = list(&terms);
        let mut changes = std::collections::BTreeMap::<(String, String), usize>::new();
        let (mut transcripts, mut count) = (0, 0);
        for line in read("BOLO_TRANSCRIPTS").lines() {
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let Some(text) = entry["text"].as_str() else {
                continue;
            };
            transcripts += 1;
            let words = words(text);
            let mut i = 0;
            while i < words.len() {
                let Some((term, n, ending)) = find(text, &words[i..], &terms) else {
                    i += 1;
                    continue;
                };
                let heard = &text[words[i].start..words[i + n - 1].end];
                let written = term.written(starts_sentence(&text[..words[i].start])) + ending;
                if heard != written {
                    *changes.entry((heard.to_string(), written)).or_default() += 1;
                    count += 1;
                }
                i += n;
            }
        }
        for ((heard, written), times) in &changes {
            println!("CHANGE {times:4}  {heard} -> {written}");
        }
        println!("{count} changes in {transcripts} transcripts");
    }
}
