use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeveloperAppProfile {
    General,
    Terminal,
    Editor,
    Ai,
}

impl DeveloperAppProfile {
    pub fn infer(bundle_identifier: Option<&str>, application_name: Option<&str>) -> Self {
        let identifier = bundle_identifier.map(|s| s.to_lowercase());
        let name = application_name.map(|s| s.to_lowercase());

        let terminal_names = ["terminal", "iterm2", "ghostty", "warp", "kitty", "wezterm"];
        let terminal_ids = [
            "com.apple.terminal",
            "com.googlecode.iterm2",
            "com.mitchellh.ghostty",
        ];

        let editor_names = [
            "xcode",
            "visual studio code",
            "cursor",
            "windsurf",
            "neovim",
        ];
        let editor_ids = ["com.apple.dt.xcode", "com.microsoft.vscode"];

        let ai_names = ["chatgpt", "claude", "codex"];

        if name
            .as_ref()
            .is_some_and(|n| terminal_names.iter().any(|t| n.contains(t)))
            || identifier
                .as_ref()
                .is_some_and(|id| terminal_ids.contains(&id.as_str()))
        {
            return DeveloperAppProfile::Terminal;
        }

        if name
            .as_ref()
            .is_some_and(|n| editor_names.iter().any(|e| n.contains(e)))
            || identifier
                .as_ref()
                .is_some_and(|id| editor_ids.contains(&id.as_str()))
        {
            return DeveloperAppProfile::Editor;
        }

        if name
            .as_ref()
            .is_some_and(|n| ai_names.iter().any(|a| n.contains(a)))
        {
            return DeveloperAppProfile::Ai;
        }

        DeveloperAppProfile::General
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveApp {
    pub name: Option<String>,
    pub bundle_id: Option<String>,
}

pub fn detect_frontmost_app() -> Option<ActiveApp> {
    #[cfg(target_os = "macos")]
    {
        let (bundle_id, name) = crate::inject::macos::detect_frontmost_app_info();
        (name.is_some() || bundle_id.is_some()).then_some(ActiveApp { name, bundle_id })
    }

    #[cfg(target_os = "linux")]
    {
        fn app_from_class(class: &str) -> Option<ActiveApp> {
            let class = class.trim();
            (!class.is_empty()).then(|| ActiveApp {
                name: Some(class.to_string()),
                bundle_id: Some(class.to_string()),
            })
        }

        // 1. Try hyprctl for Hyprland
        if let Ok(output) = std::process::Command::new("hyprctl")
            .args(["activewindow", "-j"])
            .output()
        {
            if output.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    if let Some(app) = val
                        .get("class")
                        .and_then(|v| v.as_str())
                        .and_then(app_from_class)
                    {
                        return Some(app);
                    }
                }
            }
        }

        // 2. Try swaymsg for Sway
        if let Ok(output) = std::process::Command::new("swaymsg")
            .args(["-t", "get_tree"])
            .output()
        {
            if output.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    fn find_focused(node: &serde_json::Value) -> Option<ActiveApp> {
                        if node.get("focused").and_then(|v| v.as_bool()) == Some(true) {
                            return node
                                .get("app_id")
                                .and_then(|v| v.as_str())
                                .or_else(|| node.pointer("/window_properties/class")?.as_str())
                                .and_then(app_from_class);
                        }
                        if let Some(nodes) = node.get("nodes").and_then(|v| v.as_array()) {
                            for child in nodes {
                                if let Some(found) = find_focused(child) {
                                    return Some(found);
                                }
                            }
                        }
                        None
                    }
                    if let Some(found) = find_focused(&val) {
                        return Some(found);
                    }
                }
            }
        }

        // 3. Fallback: xdotool for X11 / XWayland
        if let Ok(output) = std::process::Command::new("xdotool")
            .args(["getactivewindow", "getwindowclassname"])
            .output()
        {
            if output.status.success() {
                return app_from_class(&String::from_utf8_lossy(&output.stdout));
            }
        }

        None
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

pub static SPOKEN_ACRONYMS: &[(&str, &str)] = &[
    ("n p m", "npm"),
    ("n p x", "npx"),
    ("g i t h u b", "GitHub"),
    ("j s o n", "JSON"),
    ("a p i", "API"),
    ("c l i", "CLI"),
    ("s d k", "SDK"),
];

pub static DEV_TERMS: &[(&str, &str)] = &[
    ("javascript", "JavaScript"),
    ("typescript", "TypeScript"),
    ("swiftui", "SwiftUI"),
    ("nextjs", "Next.js"),
    ("next.js", "Next.js"),
    ("postgresql", "PostgreSQL"),
    ("postgres", "Postgres"),
    ("mongodb", "MongoDB"),
    ("supabase", "Supabase"),
    ("graphql", "GraphQL"),
    ("github", "GitHub"),
    ("gitlab", "GitLab"),
    ("bitbucket", "Bitbucket"),
    ("macos", "macOS"),
    ("ios", "iOS"),
    ("ipados", "iPadOS"),
    ("watchos", "watchOS"),
    ("xcode", "Xcode"),
    ("appkit", "AppKit"),
    ("coregraphics", "CoreGraphics"),
    ("avfoundation", "AVFoundation"),
    ("openai", "OpenAI"),
    ("chatgpt", "ChatGPT"),
    ("pytorch", "PyTorch"),
    ("tensorflow", "TensorFlow"),
    ("onnx", "ONNX"),
    ("parakeet", "Parakeet"),
    ("whisper", "Whisper"),
    ("fluid audio", "FluidAudio"),
    ("api", "API"),
    ("sdk", "SDK"),
    ("cli", "CLI"),
    ("ide", "IDE"),
    ("orm", "ORM"),
    ("cdn", "CDN"),
    ("dns", "DNS"),
    ("ssl", "SSL"),
    ("tls", "TLS"),
    ("ssh", "SSH"),
    ("html", "HTML"),
    ("css", "CSS"),
    ("xml", "XML"),
    ("sql", "SQL"),
    ("jwt", "JWT"),
    ("csv", "CSV"),
    ("pdf", "PDF"),
    ("svg", "SVG"),
    ("png", "PNG"),
    ("json", "JSON"),
    ("yaml", "YAML"),
    ("toml", "TOML"),
    ("uuid", "UUID"),
    ("http", "HTTP"),
    ("https", "HTTPS"),
    ("cors", "CORS"),
    ("crud", "CRUD"),
    ("rest", "REST"),
    ("grpc", "gRPC"),
    ("tcp", "TCP"),
    ("udp", "UDP"),
    ("vpn", "VPN"),
    ("cpu", "CPU"),
    ("gpu", "GPU"),
    ("npm", "npm"),
    ("npx", "npx"),
    ("aws", "AWS"),
    ("gcp", "GCP"),
    ("ec2", "EC2"),
    ("s3", "S3"),
    ("llm", "LLM"),
    ("gpt", "GPT"),
    ("rag", "RAG"),
    ("nlp", "NLP"),
    ("mps", "MPS"),
    ("ai", "AI"),
];

pub static AMBIGUOUS_TERMS: &[&str] = &["rest", "rag", "crud", "whisper", "parakeet", "ai"];

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn has_word_boundaries(text: &str, start: usize, end: usize) -> bool {
    if let Some(c) = text[..start].chars().next_back() {
        if is_word_char(c) {
            return false;
        }
    }
    if let Some(c) = text[end..].chars().next() {
        if is_word_char(c) {
            return false;
        }
    }
    true
}

/// Builds a single case-insensitive alternation regex from `(source, _)` pairs,
/// sorted longest-first so longer terms (e.g. `postgresql`, `https`) win over
/// shorter prefixes (`postgres`, `http`).
fn compile_term_regex(terms: &[(&str, &str)]) -> regex::Regex {
    let mut keys: Vec<&str> = terms.iter().map(|(s, _)| *s).collect();
    keys.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let body = keys
        .into_iter()
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    regex::Regex::new(&format!("(?i){body}")).expect("static vocab regex")
}

static SPOKEN_ACRONYMS_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| compile_term_regex(SPOKEN_ACRONYMS));
static SPOKEN_ACRONYMS_MAP: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| SPOKEN_ACRONYMS.iter().copied().collect());

static DEV_TERMS_RE: LazyLock<regex::Regex> = LazyLock::new(|| compile_term_regex(DEV_TERMS));
static DEV_TERMS_MAP: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| DEV_TERMS.iter().copied().collect());
static AMBIGUOUS_SET: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| AMBIGUOUS_TERMS.iter().copied().collect());

fn replace_whole_phrase_cow<'a>(source: &str, replacement: &str, text: &'a str) -> Cow<'a, str> {
    if source.is_empty() || text.is_empty() {
        return Cow::Borrowed(text);
    }

    if source.is_ascii() {
        let needle = source.as_bytes();
        let hay = text.as_bytes();
        if needle.len() > hay.len() {
            return Cow::Borrowed(text);
        }
        let first_lo = needle[0].to_ascii_lowercase();
        let first_hi = needle[0].to_ascii_uppercase();
        let mut result: Option<String> = None;
        let mut last_end = 0;
        let mut i = 0;
        let limit = hay.len() - needle.len();
        while i <= limit {
            let b = hay[i];
            if (b == first_lo || b == first_hi)
                && hay[i..i + needle.len()].eq_ignore_ascii_case(needle)
                && text.is_char_boundary(i)
                && text.is_char_boundary(i + needle.len())
            {
                let end = i + needle.len();
                if has_word_boundaries(text, i, end) {
                    let out = result.get_or_insert_with(|| String::with_capacity(text.len()));
                    out.push_str(&text[last_end..i]);
                    out.push_str(replacement);
                    last_end = end;
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
        return match result {
            Some(mut out) => {
                out.push_str(&text[last_end..]);
                Cow::Owned(out)
            }
            None => Cow::Borrowed(text),
        };
    }

    let pattern = format!("(?i){}", regex::escape(source));
    let Ok(re) = regex::Regex::new(&pattern) else {
        return Cow::Borrowed(text);
    };

    let mut result: Option<String> = None;
    let mut last_end = 0;
    for mat in re.find_iter(text) {
        let start = mat.start();
        let end = mat.end();
        if !has_word_boundaries(text, start, end) {
            continue;
        }
        let out = result.get_or_insert_with(|| String::with_capacity(text.len()));
        out.push_str(&text[last_end..start]);
        out.push_str(replacement);
        last_end = end;
    }

    match result {
        Some(mut out) => {
            out.push_str(&text[last_end..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(text),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn replace_whole_phrase(source: &str, replacement: &str, text: &str) -> String {
    replace_whole_phrase_cow(source, replacement, text).into_owned()
}

fn replace_with_compiled<'a>(
    re: &regex::Regex,
    text: &'a str,
    mut lookup: impl FnMut(&str) -> Option<&'a str>,
) -> Cow<'a, str> {
    let mut result: Option<String> = None;
    let mut last_end = 0;
    for mat in re.find_iter(text) {
        let start = mat.start();
        let end = mat.end();
        if !has_word_boundaries(text, start, end) {
            continue;
        }
        if let Some(replacement) = lookup(mat.as_str()) {
            let out = result.get_or_insert_with(|| String::with_capacity(text.len()));
            out.push_str(&text[last_end..start]);
            out.push_str(replacement);
            last_end = end;
        }
    }
    match result {
        Some(mut out) => {
            out.push_str(&text[last_end..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(text),
    }
}

pub fn clean_text(text: &str, app: Option<&ActiveApp>, user_terms: &[String]) -> String {
    if text.is_empty() {
        return text.to_string();
    }

    let bundle_id = app.and_then(|a| a.bundle_id.as_deref());
    let app_name = app.and_then(|a| a.name.as_deref());
    let profile = DeveloperAppProfile::infer(bundle_id, app_name);

    let is_dev_app = matches!(
        profile,
        DeveloperAppProfile::Terminal | DeveloperAppProfile::Editor | DeveloperAppProfile::Ai
    );

    let mut current = Cow::Borrowed(text);

    // 1. Spoken acronyms (applied ONLY in dev apps)
    if is_dev_app {
        let next = replace_with_compiled(&SPOKEN_ACRONYMS_RE, &current, |matched| {
            let lower = matched.to_ascii_lowercase();
            let (&source, &replacement) = SPOKEN_ACRONYMS_MAP.get_key_value(lower.as_str())?;
            let actual = user_terms
                .iter()
                .find(|t| t.eq_ignore_ascii_case(replacement) || t.eq_ignore_ascii_case(source))
                .map(|t| t.as_str())
                .unwrap_or(replacement);
            Some(actual)
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }

    // 2. Dev term casing (single precompiled multi-literal pass)
    {
        let next = replace_with_compiled(&DEV_TERMS_RE, &current, |matched| {
            let lower = matched.to_ascii_lowercase();
            let (&source, &replacement) = DEV_TERMS_MAP.get_key_value(lower.as_str())?;
            let is_ambiguous = AMBIGUOUS_SET.contains(source);
            let user_entry = user_terms.iter().find(|t| t.eq_ignore_ascii_case(source));
            // Skip ambiguous terms in general profile UNLESS user explicitly entered it in vocabulary.txt
            if !is_dev_app && is_ambiguous && user_entry.is_none() {
                return None;
            }
            Some(user_entry.map(|t| t.as_str()).unwrap_or(replacement))
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }

    // 3. User vocabulary terms that were not in DEV_TERMS or SPOKEN_ACRONYMS
    for user_term in user_terms {
        let in_dev_terms = DEV_TERMS
            .iter()
            .any(|(s, _)| s.eq_ignore_ascii_case(user_term));
        let in_acronyms = SPOKEN_ACRONYMS
            .iter()
            .any(|(s, r)| s.eq_ignore_ascii_case(user_term) || r.eq_ignore_ascii_case(user_term));
        if !in_dev_terms && !in_acronyms {
            let next = replace_whole_phrase_cow(user_term, user_term, &current);
            if let Cow::Owned(s) = next {
                current = Cow::Owned(s);
            }
        }
    }

    current.into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptPiece {
    Spoken(String),
    Inserted(String),
}

/// Takes back the full stop that speech recognition puts before a link the user
/// pasted in the middle of a sentence: each side of it is transcribed alone, so
/// "look at this page" and "and tell me" both come back as sentences. Only when
/// what follows the link opens with a joining word; no word is ever changed.
pub fn join_around_links(pieces: &mut [TranscriptPiece]) {
    const JOINING: [&str; 26] = [
        "and", "or", "but", "so", "to", "for", "with", "without", "which", "that", "because",
        "then", "if", "when", "while", "before", "after", "until", "as", "from", "of", "by", "in",
        "on", "at", "about",
    ];
    for i in 1..pieces.len().saturating_sub(1) {
        let (before, rest) = pieces.split_at_mut(i);
        let (
            Some(TranscriptPiece::Spoken(before)),
            [TranscriptPiece::Inserted(link), TranscriptPiece::Spoken(after), ..],
        ) = (before.last_mut(), rest)
        else {
            continue;
        };
        let link = link.trim();
        let is_link = (link.starts_with("https://") || link.starts_with("http://"))
            && !link.contains(char::is_whitespace);
        let first = after.split_whitespace().next().unwrap_or_default();
        let goes_on = JOINING.iter().any(|word| first.eq_ignore_ascii_case(word));
        let text = before.trim_end();
        let last = text.split_whitespace().last().unwrap_or_default();
        // "etc.", "a.m." and "..." keep theirs.
        let one_stop = last.ends_with('.')
            && last.matches('.').count() == 1
            && !["etc.", "vs.", "no.", "approx."].contains(&last.to_lowercase().as_str());
        if is_link && goes_on && one_stop {
            before.truncate(text.len() - 1);
        }
    }
}

/// Detects programming language of a code snippet from syntax and keywords.
pub fn detect_code_language(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();

    if lower.contains("<html")
        || lower.contains("<!doctype")
        || lower.contains("</div>")
        || lower.contains("</span>")
    {
        return Some("html");
    }

    if (lower.contains("px;")
        || lower.contains("rem;")
        || lower.contains("display:")
        || lower.contains("color:"))
        && lower.contains('{')
    {
        return Some("css");
    }

    if text.contains("fn ")
        || text.contains("pub fn ")
        || text.contains("impl ")
        || text.contains("let mut ")
        || text.contains("println!")
        || text.contains("Vec<")
        || text.contains("Result<")
        || text.contains("use std::")
    {
        return Some("rust");
    }

    if text.contains("def ")
        || text.contains("elif ")
        || text.contains("print(")
        || text.contains("__name__")
        || text.contains("self.")
        || text.contains("lambda ")
    {
        return Some("python");
    }

    if text.contains(": string")
        || text.contains(": number")
        || text.contains(": boolean")
        || text.contains(": void")
        || text.contains("interface ")
        || text.contains("type ")
        || text.contains("as const")
        || text.contains("export interface")
        || text.contains("export type")
    {
        return Some("typescript");
    }

    if text.contains("console.log")
        || text.contains("const ")
        || text.contains("let ")
        || text.contains("var ")
        || text.contains("function ")
        || text.contains("=>")
    {
        return Some("javascript");
    }

    let upper = text.to_uppercase();
    if upper.contains("SELECT ")
        || upper.contains("INSERT INTO ")
        || upper.contains("UPDATE ")
        || upper.contains("DELETE FROM ")
        || upper.contains("CREATE TABLE ")
    {
        return Some("sql");
    }

    if text.contains("#!/bin/")
        || text.contains("echo ")
        || text.contains("grep ")
        || text.contains("sudo ")
        || text.contains("export ")
        || text.contains("chmod ")
    {
        return Some("bash");
    }

    let trimmed = text.trim();
    if ((trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && (trimmed.contains("\":") || trimmed.contains("\": "))
    {
        return Some("json");
    }

    if text.contains("#include <")
        || text.contains("std::")
        || text.contains("cout <<")
        || text.contains("nullptr")
    {
        return Some("cpp");
    }
    if text.contains("printf(") || text.contains("int main(") {
        return Some("c");
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_in_the_middle_of_a_sentence_does_not_end_it() {
        const LINK: &str = "https://example.com/a";
        let joined = |before: &str, pasted: &str, after: &str| {
            let mut pieces = vec![
                TranscriptPiece::Spoken(before.into()),
                TranscriptPiece::Inserted(pasted.into()),
                TranscriptPiece::Spoken(after.into()),
            ];
            join_around_links(&mut pieces);
            assert_eq!(pieces[1], TranscriptPiece::Inserted(pasted.into()));
            assert_eq!(pieces[2], TranscriptPiece::Spoken(after.into()));
            let TranscriptPiece::Spoken(before) = pieces.swap_remove(0) else {
                panic!("the first piece is spoken")
            };
            before
        };
        assert_eq!(
            joined("Look at this page.", LINK, "And tell me."),
            "Look at this page"
        );
        // The sentence may have ended, or it is not a full stop, or not a link.
        for (before, pasted, after) in [
            ("I am done.", LINK, "Please check it."),
            ("Is it this page?", LINK, "And tell me."),
            ("Pens, paper, etc.", LINK, "And tell me."),
            ("Meet at 5 p.m.", LINK, "And tell me."),
            ("Wait...", LINK, "And tell me."),
            ("Look at this.", "some copied words", "And tell me."),
            (
                "Look at this.",
                "https://a.example and more",
                "And tell me.",
            ),
            ("", LINK, "And tell me."),
        ] {
            assert_eq!(joined(before, pasted, after), before);
        }
        let mut last = vec![
            TranscriptPiece::Spoken("Look at this page.".into()),
            TranscriptPiece::Inserted(LINK.into()),
        ];
        join_around_links(&mut last);
        assert_eq!(
            last[0],
            TranscriptPiece::Spoken("Look at this page.".into())
        );
        join_around_links(&mut []);
    }

    #[test]
    fn test_app_profile_infer() {
        assert_eq!(
            DeveloperAppProfile::infer(Some("com.googlecode.iterm2"), None),
            DeveloperAppProfile::Terminal
        );
        assert_eq!(
            DeveloperAppProfile::infer(None, Some("Ghostty")),
            DeveloperAppProfile::Terminal
        );
        assert_eq!(
            DeveloperAppProfile::infer(Some("com.apple.dt.xcode"), None),
            DeveloperAppProfile::Editor
        );
        assert_eq!(
            DeveloperAppProfile::infer(None, Some("Cursor")),
            DeveloperAppProfile::Editor
        );
        assert_eq!(
            DeveloperAppProfile::infer(None, Some("ChatGPT")),
            DeveloperAppProfile::Ai
        );
        assert_eq!(
            DeveloperAppProfile::infer(Some("com.apple.Safari"), Some("Safari")),
            DeveloperAppProfile::General
        );
    }

    #[test]
    fn test_replace_whole_phrase() {
        assert_eq!(
            replace_whole_phrase("n p m", "npm", "run n p m install"),
            "run npm install"
        );
        assert_eq!(
            replace_whole_phrase("n p m", "npm", "Run n p m."),
            "Run npm."
        );
        assert_eq!(
            replace_whole_phrase("swiftui", "SwiftUI", "building with swiftui today"),
            "building with SwiftUI today"
        );
        assert_eq!(
            replace_whole_phrase("swiftui", "SwiftUI", "building with swiftui."),
            "building with SwiftUI."
        );
        assert_eq!(
            replace_whole_phrase("swiftui", "SwiftUI", "is it swiftui? yes, swiftui!"),
            "is it SwiftUI? yes, SwiftUI!"
        );
        // Word boundary check: "myswiftui" shouldn't match "swiftui"
        assert_eq!(
            replace_whole_phrase("swiftui", "SwiftUI", "myswiftui app"),
            "myswiftui app"
        );
        assert_eq!(
            replace_whole_phrase("swiftui", "SwiftUI", "swiftui2 app"),
            "swiftui2 app"
        );
    }

    #[test]
    fn test_clean_text_dev_vs_general_context() {
        let dev_app = ActiveApp {
            name: Some("Ghostty".to_string()),
            bundle_id: Some("com.mitchellh.ghostty".to_string()),
        };
        let general_app = ActiveApp {
            name: Some("Mail".to_string()),
            bundle_id: Some("com.apple.mail".to_string()),
        };

        // Acronym expansion in terminal
        let cleaned_dev = clean_text("n p m install g i t h u b repo", Some(&dev_app), &[]);
        assert_eq!(cleaned_dev, "npm install GitHub repo");

        // Acronym expansion skipped in general app
        let cleaned_gen = clean_text("n p m install g i t h u b repo", Some(&general_app), &[]);
        assert_eq!(cleaned_gen, "n p m install g i t h u b repo");

        // Non-ambiguous term "github" casing applied in general app
        assert_eq!(
            clean_text("check github repo", Some(&general_app), &[]),
            "check GitHub repo"
        );

        // Ambiguous term "rest": in terminal -> REST, in general -> rest
        assert_eq!(
            clean_text("using rest api", Some(&dev_app), &[]),
            "using REST API"
        );
        assert_eq!(
            clean_text("taking a rest api", Some(&general_app), &[]),
            "taking a rest API"
        );

        // Punctuation boundary checks at end of sentence
        assert_eq!(
            clean_text("I love swiftui.", Some(&dev_app), &[]),
            "I love SwiftUI."
        );
        assert_eq!(
            clean_text("Check github, then use typescript!", Some(&dev_app), &[]),
            "Check GitHub, then use TypeScript!"
        );
        assert_eq!(
            clean_text("Is it json? Yes, parse json.", Some(&dev_app), &[]),
            "Is it JSON? Yes, parse JSON."
        );
    }

    #[test]
    fn test_user_vocabulary_precedence() {
        let dev_app = ActiveApp {
            name: Some("VS Code".to_string()),
            bundle_id: Some("com.microsoft.vscode".to_string()),
        };

        // Default dev term for npm is "npm"
        assert_eq!(clean_text("run npm", Some(&dev_app), &[]), "run npm");

        // User explicit entry "NPM" overrides default "npm"
        let user_terms = vec!["NPM".to_string(), "MyCustomLib".to_string()];
        assert_eq!(
            clean_text("run n p m with mycustomlib", Some(&dev_app), &user_terms),
            "run NPM with MyCustomLib"
        );
    }

    #[test]
    fn test_detect_code_language() {
        assert_eq!(
            detect_code_language("const x: number = 42;\nconsole.log(x);"),
            Some("typescript")
        );
        assert_eq!(
            detect_code_language("def greet(name):\n    print(f'hello {name}')"),
            Some("python")
        );
        assert_eq!(
            detect_code_language("fn main() {\n    println!(\"hello\");\n}"),
            Some("rust")
        );
        assert_eq!(
            detect_code_language("SELECT * FROM users WHERE id = 1;"),
            Some("sql")
        );
        assert_eq!(
            detect_code_language("#!/bin/bash\necho 'hello world'"),
            Some("bash")
        );
    }

    #[test]
    fn clean_text_matches_naive_regex_semantics_on_edge_cases() {
        let dev_app = ActiveApp {
            name: Some("Ghostty".to_string()),
            bundle_id: Some("com.mitchellh.ghostty".to_string()),
        };
        let general_app = ActiveApp {
            name: Some("Mail".to_string()),
            bundle_id: Some("com.apple.mail".to_string()),
        };
        let user_terms = [
            "NPM".to_string(),
            "MyLib".to_string(),
            "CaféJS".to_string(),
            "rest".to_string(),
        ];
        let cases = [
            "check postgresql vs postgres and https vs http",
            "use nextjs and next.js with myswiftui and my-api and foo_api",
            "run n p m install with mylib and caféjs over rest and ai",
            "fluid audio with whisper and parakeet on macos and ios",
            "plain prose with no tech terms at all",
            "",
        ];
        for app in [Some(&dev_app), Some(&general_app), None] {
            for terms in [&[][..], &user_terms[..]] {
                for text in cases {
                    // Reference sequential regex implementation
                    let is_dev = matches!(
                        DeveloperAppProfile::infer(
                            app.and_then(|a| a.bundle_id.as_deref()),
                            app.and_then(|a| a.name.as_deref()),
                        ),
                        DeveloperAppProfile::Terminal
                            | DeveloperAppProfile::Editor
                            | DeveloperAppProfile::Ai
                    );
                    let mut expected = text.to_string();
                    let naive = |src: &str, rep: &str, txt: &str| {
                        let re = regex::Regex::new(&format!("(?i){}", regex::escape(src))).unwrap();
                        let mut out = String::with_capacity(txt.len());
                        let mut last = 0;
                        for m in re.find_iter(txt) {
                            if has_word_boundaries(txt, m.start(), m.end()) {
                                out.push_str(&txt[last..m.start()]);
                                out.push_str(rep);
                                last = m.end();
                            }
                        }
                        out.push_str(&txt[last..]);
                        out
                    };
                    if is_dev {
                        for (s, r) in SPOKEN_ACRONYMS {
                            let rep = terms
                                .iter()
                                .find(|t| t.eq_ignore_ascii_case(r) || t.eq_ignore_ascii_case(s))
                                .map(|t| t.as_str())
                                .unwrap_or(r);
                            expected = naive(s, rep, &expected);
                        }
                    }
                    for (s, r) in DEV_TERMS {
                        let amb = AMBIGUOUS_TERMS.contains(s);
                        let ue = terms.iter().find(|t| t.eq_ignore_ascii_case(s));
                        if !is_dev && amb && ue.is_none() {
                            continue;
                        }
                        expected = naive(s, ue.map(|t| t.as_str()).unwrap_or(r), &expected);
                    }
                    for ut in terms {
                        let lower = ut.to_lowercase();
                        let in_dev = DEV_TERMS
                            .iter()
                            .any(|(s, _)| s.eq_ignore_ascii_case(&lower));
                        let in_acr = SPOKEN_ACRONYMS.iter().any(|(s, r)| {
                            s.eq_ignore_ascii_case(&lower) || r.eq_ignore_ascii_case(&lower)
                        });
                        if !in_dev && !in_acr {
                            expected = naive(&lower, ut, &expected);
                        }
                    }
                    assert_eq!(clean_text(text, app, terms), expected, "text={text:?}");
                }
            }
        }
    }
}
