//! Writes the words of the user's vocabulary where speech recognition wrote
//! something that only sounds like them: "AIDUS" and "AI Dios" for "aideos".
//!
//! Two ways to catch one. A line of the vocabulary may name its sound-alikes,
//! `aideos = AIDO, AI DOS`; these are always replaced. Any other word is
//! replaced only if it is no word at all, neither English nor known to Bolo
//! nor a name in code, and is close to a vocabulary word in both sound and
//! spelling. So "ideas", "audio" and "to_uri" stay whatever the vocabulary has.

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
    /// `aideos` or `aideos = AIDUS, AIDO, AI DOS`. Only an = that stands alone
    /// begins the sound-alikes: `E=mc2` is a word. The settings page splits
    /// lines by the same rule.
    pub fn parse(line: &str) -> Self {
        let blank = |c: Option<char>| c.is_none_or(char::is_whitespace);
        let (word, sounds) = line
            .match_indices('=')
            .map(|(at, _)| (&line[..at], &line[at + 1..]))
            .find(|(word, sounds)| blank(word.chars().next_back()) && blank(sounds.chars().next()))
            .unwrap_or((line, ""));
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

/// Which engine heard the words. Whisper writes a name it does not know nearly
/// as the user does, because it was told the vocabulary. Parakeet writes it as
/// it sounds, "Kwendril" for "Quendril", so more is allowed there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ear {
    Any,
    Parakeet,
}

/// How some words are spelled and sound.
struct Spelling {
    /// "AI-DOs" is "ai dos": what makes two spellings the same words.
    plain: String,
    /// The letters and digits, in lower case. Empty if there are others than
    /// English ones, which this cannot sound out.
    letters: Vec<u8>,
    sounds: Vec<u8>,
}

impl Spelling {
    fn new(words: &str, ear: Ear) -> Self {
        let lower = words.to_lowercase();
        let english: &[u8] = if lower.is_ascii() {
            lower.as_bytes()
        } else {
            &[]
        };
        Self {
            letters: english
                .iter()
                .copied()
                .filter(u8::is_ascii_alphanumeric)
                .collect(),
            sounds: sounds(english, ear),
            plain: lower.replace(['-', '.'], " ").replace('\u{2019}', "'"),
        }
    }
}

/// A term ready to be looked for.
struct Listed<'a> {
    term: &'a Term,
    spelling: Spelling,
    /// Everything that always stands for it, as [`Spelling::plain`].
    named: Vec<String>,
    /// Of how many parts it is: "New Delhi", "Next.js" and "Bloc-inv" have two.
    parts: usize,
    /// Whether an "'s" is part of what was heard, not an ending.
    ends_in_s: bool,
    ear: Ear,
}

impl<'a> Listed<'a> {
    fn new(term: &'a Term, ear: Ear) -> Self {
        let spelling = Spelling::new(&term.word, ear);
        let sounds = term.sounds.iter().map(|s| Spelling::new(s, ear).plain);
        Self {
            term,
            named: sounds.chain([spelling.plain.clone()]).collect(),
            parts: spelling.plain.split_whitespace().count(),
            ends_in_s: spelling.plain.ends_with('s'),
            spelling,
            ear,
        }
    }

    /// Whether `heard` is this term without its breaks: "Threejs", "GPT5".
    fn runs_together(&self, heard: &Spelling) -> bool {
        self.parts > 1 && !heard.letters.is_empty() && heard.letters == self.spelling.letters
    }

    /// Whether `heard`, of `count` words, is close to this term.
    fn sounds_like(&self, heard: &Spelling, count: usize) -> bool {
        let (sounds, meant) = (&self.spelling.sounds, &self.spelling.letters);
        let heard_letters = &heard.letters;
        if self.ear == Ear::Parakeet {
            return self.is_written_by_ear(heard, count);
        }
        if !same_sounds(&heard.sounds, sounds)
            || meant.len() < MIN_LETTERS
            || heard_letters.len() < MIN_LETTERS
        {
            return false;
        }
        let far = distance(heard_letters, meant);
        // A name that fell apart is spelled right but for a letter.
        let allowed = if count > self.parts {
            1
        } else {
            (meant.len() / 3).min(3)
        };
        let (first, first_meant) = (heard_letters[0], meant[0]);
        far <= allowed
            && (first == first_meant
                || far <= 1 && vowel(first) && vowel(first_meant)
                || [b"ckq", b"sxz"]
                    .iter()
                    .any(|alike| alike.contains(&first) && alike.contains(&first_meant)))
    }

    /// [`Self::sounds_like`] for Parakeet: compares after writing each sound one
    /// way, so "Kwendril" is "Quendril".
    fn is_written_by_ear(&self, heard: &Spelling, count: usize) -> bool {
        let length = self.spelling.letters.len();
        if length < MIN_LETTERS || heard.letters.len() < MIN_LETTERS {
            return false;
        }
        let (a, b) = (
            one_spelling(&heard.letters),
            one_spelling(&self.spelling.letters),
        );
        let far = half_letters(&a, &b);
        if same_sounds(&heard.sounds, &self.spelling.sounds)
            || without_silent_r(&heard.sounds) == without_silent_r(&self.spelling.sounds)
        {
            let allowed = match length {
                _ if count > self.parts => 2,
                ..=7 => 3,
                _ => 4,
            };
            return far <= allowed && (a[0] == b[0] || plain_vowel(a[0]) && plain_vowel(b[0]));
        }
        // One consonant of a longer name may be missing: "Zutand" for "Zustand".
        count <= self.parts
            && length >= 7
            && far <= 2
            && a.first() == b.first()
            && a.last() == b.last()
    }
}

/// One to three words as they were heard, and what they are without an "'s".
struct Phrase<'t> {
    whole: Spelling,
    stem: Option<(Spelling, &'t str)>,
}

impl<'t> Phrase<'t> {
    fn new(text: &'t str, ear: Ear) -> Self {
        let stem = ["'s", "\u{2019}s"].iter().find_map(|ending| {
            let stem = text.strip_suffix(ending)?;
            Some((Spelling::new(stem, ear), &text[stem.len()..]))
        });
        Self {
            whole: Spelling::new(text, ear),
            stem,
        }
    }

    /// What to compare with `term`, and the ending to keep: `Bolo's` is `Bolo`
    /// and an ending, and so is `Kubernetes's`, but "AIDO's" is how a term that
    /// ends in an s was heard.
    fn against(&self, term: &Listed) -> (&Spelling, &'t str) {
        match &self.stem {
            Some((stem, ending)) if !term.ends_in_s || stem.plain.ends_with('s') => (stem, ending),
            _ => (&self.whole, ""),
        }
    }

    /// The term that this always stands for.
    fn named<'a>(&self, terms: &[Listed<'a>]) -> Option<(&'a Term, &'t str)> {
        terms.iter().find_map(|listed| {
            let (stem, ending) = self.against(listed);
            if listed.named.contains(&self.whole.plain) {
                Some((listed.term, ""))
            } else {
                let named = listed.named.contains(&stem.plain);
                named.then_some((listed.term, ending))
            }
        })
    }
}

/// `text` with every sound-alike of a term replaced by the term.
pub fn correct(text: &str, terms: &[Term]) -> String {
    replace(text, terms, Ear::Any)
}

/// [`correct`] for text that Parakeet wrote, with more tolerance.
pub fn correct_parakeet(text: &str, terms: &[Term]) -> String {
    // Nobody says it as it is spelled.
    const NGINX: [&str; 4] = ["Ginks", "Unjinx", "Anjinx", "engine x"];
    let mut terms = terms.to_vec();
    for term in &mut terms {
        if term.word.eq_ignore_ascii_case("nginx") {
            term.sounds.extend(NGINX.map(String::from));
        }
    }
    replace(text, &terms, Ear::Parakeet)
}

fn replace(text: &str, terms: &[Term], ear: Ear) -> String {
    let terms: Vec<_> = terms.iter().map(|term| Listed::new(term, ear)).collect();
    let words = words(text);
    let mut out = String::with_capacity(text.len());
    let (mut done, mut i) = (0, 0);
    while i < words.len() {
        let found = find(text, &words[i..], &terms, ear)
            .filter(|&(_, count, _)| !in_address(text, words[i].start, words[i + count - 1].end));
        let Some((term, count, ending)) = found else {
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

/// Whether `text[start..end]` is a piece of a file path or a web address,
/// which must stay as it is: "target/release/bolo", "app.aideos.com".
fn in_address(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].rsplit(char::is_whitespace).next();
    let after = text[end..].split(char::is_whitespace).next();
    let (before, after) = (before.unwrap_or(""), after.unwrap_or(""));
    let joins = |dot: Option<char>, next: Option<char>| {
        dot == Some('.') && next.is_some_and(char::is_alphanumeric)
    };
    let mut ahead = after.chars();
    before.contains(['/', '\\', '@', '_'])
        || after.contains(['/', '\\', '@', '_'])
        || before.ends_with('.')
        || joins(ahead.next(), ahead.next())
}

/// The term that the first of `words` stand for, how many of them, and an
/// ending to keep.
fn find<'a, 't>(
    text: &'t str,
    words: &[Range<usize>],
    terms: &[Listed<'a>],
    ear: Ear,
) -> Option<(&'a Term, usize, &'t str)> {
    let phrases: Vec<Phrase> = (1..=words.len().min(MAX_WORDS))
        .take_while(|&n| {
            n == 1 || matches!(&text[words[n - 2].end..words[n - 1].start], " " | "-" | ".")
        })
        .map(|n| Phrase::new(&text[words[0].start..words[n - 1].end], ear))
        .collect();
    for (n, phrase) in phrases.iter().enumerate().rev() {
        if let Some((term, ending)) = phrase.named(terms) {
            return Some((term, n + 1, ending));
        }
    }
    for (n, phrase) in phrases.iter().enumerate() {
        let parts = || words[..n + 1].iter().map(|w| &text[w.clone()]);
        if parts().any(in_code) {
            break;
        }
        // "DOs" in "AI DOs" is a piece of a name, not the word "dos".
        let real = |word: &str| ordinary(word) && !(n > 0 && mixed_case(word));
        for listed in terms {
            let (stem, ending) = phrase.against(listed);
            // "Threejs" is Three.js, but "anyone" is not "Any one".
            let close = n == 0 && listed.runs_together(stem) && !ordinary(&stem.plain)
                || listed.sounds_like(stem, n + 1)
                    && !parts().all(real)
                    // "a aideos" is not one word, whatever it sounds like.
                    && (n == 0 || !parts().any(|part| Phrase::new(part, ear).named(terms).is_some()));
            if close {
                return Some((listed.term, n + 1, ending));
            }
        }
    }
    None
}

fn vowel(letter: u8) -> bool {
    matches!(
        letter,
        b'a' | b'e' | b'i' | b'o' | b'u' | b'y' | b'h' | b'w'
    )
}

/// The sounds of a word, roughly: consonants that are easily mistaken for each
/// other are one, and so are all the vowels between two consonants. An e at
/// the end is silent.
fn sounds(text: &[u8], ear: Ear) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    for (i, &letter) in text.iter().enumerate() {
        let next = text.get(i + 1);
        let before = i.checked_sub(1).map(|i| text[i]);
        if ear == Ear::Parakeet {
            match (before, letter) {
                // "Bright" sounds as "Brite".
                (Some(b'i' | b'u'), b'g') if next == Some(&b'h') => continue,
                (Some(_), b'x') => {
                    for sound in [b'k', b's'] {
                        if out.last() != Some(&sound) {
                            out.push(sound);
                        }
                    }
                    continue;
                }
                _ => {}
            }
        }
        let sound = match letter {
            _ if !letter.is_ascii_alphanumeric() => continue,
            b'e' if next.is_none() && before.is_some_and(|b| !vowel(b)) => continue,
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
        if out.last() != Some(&sound) || sound.is_ascii_digit() {
            out.push(sound);
        }
    }
    out
}

/// Whether a word with the sounds `heard` may be the one with the sounds
/// `meant`. Four consonants are enough to know a word without its vowels, and
/// without an r that has no vowel behind it, which many people do not say.
fn same_sounds(heard: &[u8], meant: &[u8]) -> bool {
    let consonants = |sounds: &[u8]| -> Vec<u8> {
        let next = sounds.iter().skip(1).map(Some).chain([None]);
        sounds
            .iter()
            .zip(next)
            .filter(|&(&s, next)| s != b'a' && (s != b'r' || next == Some(&b'a')))
            .map(|(&s, _)| s)
            .collect()
    };
    heard == meant || {
        let meant = consonants(meant);
        meant.len() >= 4 && consonants(heard) == meant
    }
}

/// Sounds without an r that has no vowel behind it, which many people do not say.
fn without_silent_r(sounds: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sounds.len());
    for (i, &sound) in sounds.iter().enumerate() {
        let silent = sound == b'r' && sounds.get(i + 1) != Some(&b'a');
        if !silent && !(sound == b'a' && out.last() == Some(&b'a')) {
            out.push(sound);
        }
    }
    out
}

fn plain_vowel(letter: u8) -> bool {
    matches!(letter, b'a' | b'e' | b'i' | b'o' | b'u' | b'y')
}

/// The letters with each sound written one way: "brightmoss" is "britmos",
/// "quendril" is "kwendril".
fn one_spelling(letters: &[u8]) -> Vec<u8> {
    let word = String::from_utf8_lossy(letters).replace("igh", "i");
    let (first, rest) = word.split_at(1);
    let word = format!("{first}{}", rest.replace('x', "ks"))
        .replace("ph", "f")
        .replace("ck", "k")
        .replace("qu", "kw");
    let word = word.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(word.len());
    for (i, &letter) in word.iter().enumerate() {
        let letter = match letter {
            b'c' if matches!(word.get(i + 1), Some(b'e' | b'i' | b'y')) => b's',
            b'c' | b'q' => b'k',
            b'x' | b'z' => b's',
            other => other,
        };
        if out.last() != Some(&letter) || letter.is_ascii_digit() {
            out.push(letter);
        }
    }
    out
}

/// [`distance`] in half letters: a wrong, extra or missing vowel is only half,
/// and so is an r without a vowel behind it.
fn half_letters(a: &[u8], b: &[u8]) -> usize {
    let weight = |word: &[u8], i: usize| {
        let silent_r = word[i] == b'r' && !word.get(i + 1).copied().is_some_and(plain_vowel);
        if plain_vowel(word[i]) || silent_r {
            1
        } else {
            2
        }
    };
    let mut row = vec![0];
    for j in 0..b.len() {
        row.push(row[j] + weight(b, j));
    }
    for (i, &x) in a.iter().enumerate() {
        let mut corner = row[0];
        row[0] += weight(a, i);
        for (j, &y) in b.iter().enumerate() {
            let above = row[j + 1];
            let change = match (x, y) {
                _ if x == y => 0,
                _ if plain_vowel(x) && plain_vowel(y) => 1,
                _ => 2,
            };
            row[j + 1] = (corner + change)
                .min(above + weight(a, i))
                .min(row[j] + weight(b, j));
            corner = above;
        }
    }
    row[b.len()]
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

/// Whether `word` is written as only names in code are: "to_uri", "toUri".
fn in_code(word: &str) -> bool {
    word.contains('_') || word.starts_with(char::is_lowercase) && mixed_case(word)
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
        let terms = ["Coimbatore", "Kubernetes", "Xiomara", "Chatwoot"].map(Term::parse);
        assert_eq!(
            correct("Superbase, Coimbator, Kubernets, Siomara, Chadwood", &terms),
            "Superbase, Coimbatore, Kubernetes, Xiomara, Chatwoot"
        );
        assert_eq!(
            correct("use Superbase", &[Term::parse("Supabase")]),
            "use Supabase"
        );
    }

    #[test]
    fn parakeet_writes_names_as_they_sound() {
        let terms = [
            "Quendril",
            "Brightmoss",
            "Zustand",
            "Nubrixa",
            "Korvela",
            "Nginx",
        ]
        .map(Term::parse);
        for (heard, written) in [
            ("open Kwendrill", "open Quendril"),
            ("Britemoss paid", "Brightmoss paid"),
            ("keep it in Zutand", "keep it in Zustand"),
            ("we compared Newbricksa", "we compared Nubrixa"),
            ("the Corvella team", "the Korvela team"),
            ("restart Engine X now", "restart Nginx now"),
            // Real words stay here too.
            ("the custard and the engine", "the custard and the engine"),
        ] {
            assert_eq!(correct_parakeet(heard, &terms), written);
        }
        // Whisper's text is corrected as before.
        for heard in ["keep it in Zutand", "restart Engine X now"] {
            assert_eq!(correct(heard, &terms), heard);
        }
    }

    #[test]
    fn each_sound_is_written_one_way() {
        for (word, one) in [
            ("brightmoss", "britmos"),
            ("quendril", "kwendril"),
            ("xiaoming", "siaoming"),
            ("nubrixa", "nubriksa"),
            ("celery", "selery"),
        ] {
            assert_eq!(one_spelling(word.as_bytes()), one.as_bytes());
        }
        assert_eq!(half_letters(b"kat", b"kit"), 1);
        assert_eq!(half_letters(b"kat", b"kart"), 1);
        assert_eq!(half_letters(b"kat", b"kas"), 2);
    }

    #[test]
    fn a_term_may_have_breaks_digits_and_capitals() {
        let terms = [
            "Bloc-inv",
            "Next.js",
            "Three.js",
            "GPT-5",
            "New Delhi",
            "Wi-Fi",
            "PostgreSQL",
            "Rolls-Royce",
            "Web3",
        ]
        .map(Term::parse);
        for (heard, written) in [
            ("the block inv page", "the Bloc-inv page"),
            (
                "Bloc inv, BlocInv and block-inv",
                "Bloc-inv, Bloc-inv and Bloc-inv",
            ),
            ("next js, ThreeJS, Next.JS", "Next.js, Three.js, Next.js"),
            ("GPT 5, GPT5 and gpt-5", "GPT-5, GPT-5 and GPT-5"),
            ("new delhi and New Dehli", "New Delhi and New Delhi"),
            ("wi fi and Rolls Royse", "Wi-Fi and Rolls-Royce"),
            (
                "a Postgre SQL and a PostgresQL",
                "a PostgreSQL and a PostgreSQL",
            ),
        ] {
            assert_eq!(correct(heard, &terms), written);
        }
        for text in [
            "GPT 4, GPT-51 and GPT",
            "a new deli, new dolly and the new daily",
            "it was blocking, in a block, in block five",
            "next, just the three jays",
            "on the web 3 people wrote",
        ] {
            assert_eq!(correct(text, &terms), text);
        }
    }

    #[test]
    fn real_words_stay_when_a_term_has_them_in_two() {
        let terms = [
            "Any one",
            "Note Book",
            "Out-look",
            "Every day",
            "E-mail",
            "Wi-Fi",
            "Back end",
            "Code base",
            "Git Hub",
        ];
        let terms = terms.map(Term::parse);
        for text in [
            "is anyone in my notebook",
            "the outlook for everyday email",
            "the backend and its codebase are on GitHub",
            "Notebooks and emails over wifi, not anyone's",
        ] {
            assert_eq!(correct(text, &terms), text);
        }
    }

    #[test]
    fn names_in_code_stay() {
        let terms = ["Tauri", "Bloc-inv"].map(Term::parse);
        for text in ["call to_uri and _tauri_", "call toUri", "set bloc_inv"] {
            assert_eq!(correct(text, &terms), text);
        }
        // Unless the line names them.
        let named = [Term::parse("Tauri = to_uri")];
        assert_eq!(correct("open to_uri", &named), "open Tauri");
    }

    #[test]
    fn a_term_may_contain_an_equals_sign() {
        for word in ["E=mc2", "a==b", "x=1, y=2"] {
            assert_eq!(Term::parse(word).word, word);
            assert!(Term::parse(word).sounds.is_empty());
        }
        assert_eq!(correct("so E=mc2", &[Term::parse("E=mc2")]), "so E=mc2");
        let named = Term::parse("E=mc2 = E equals MC squared");
        assert_eq!(
            (&*named.word, &*named.sounds[0]),
            ("E=mc2", "E equals MC squared")
        );
        // A line that is not finished yet.
        assert_eq!(Term::parse("Groq =").word, "Groq");
        assert_eq!(Term::parse("= Grok").word, "");
    }

    #[test]
    fn a_possessive_after_an_s_stays() {
        let terms = ["Kubernetes", "aideos = AIDO"].map(Term::parse);
        assert_eq!(
            correct(
                "Kubernetes's docs, kubernets's docs and AIDOS's page",
                &terms
            ),
            "Kubernetes's docs, Kubernetes's docs and aideos's page"
        );
        // Here the 's is how the end of the word was heard.
        assert_eq!(correct("the AIDO's page", &terms), "the aideos page");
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
        for text in [
            "run target/release/aidos/x",
            "open aidos.mp4",
            "src/aidos",
            "me@aidos",
        ] {
            assert_eq!(aideos(text), text);
        }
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
        let terms: Vec<_> = terms.iter().map(Listed::new).collect();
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
