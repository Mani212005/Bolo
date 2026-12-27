use serde::Deserialize;
use std::path::Path;

/// Single source of truth for the pipeline sample rate (grill item #3).
/// The resampler target, the VAD input rate, and the WAV header all read this.
pub const PIPELINE_SAMPLE_RATE: u32 = 16_000;

/// Silero VAD chunk size at 16kHz. The crate docs mandate exactly 512
/// samples per chunk for a 16kHz stream (grill item #2).
pub const VAD_CHUNK_SIZE: usize = 512;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub groq: GroqConfig,
    pub vad: VadConfig,
    #[serde(default)]
    pub stt: SttConfig,
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub inject: InjectConfig,
    #[serde(default)]
    pub enhance: EnhanceConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub vocab: VocabConfig,
    #[serde(default)]
    pub vision: VisionConfig,
    #[serde(default)]
    pub formatting: FormattingConfig,
    #[serde(default)]
    pub pill: PillConfig,
    #[serde(default)]
    pub library: LibraryConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FormattingConfig {
    /// Detect pasted code and put it in code blocks.
    pub smart_code: bool,
    /// Break long dictated prose into paragraphs.
    pub paragraphs: bool,
    /// Format lists when asked by name ("todo list", "bullet points") or,
    /// with Jev's confirmation, when enumerated ("first... second...").
    pub list_cues: bool,
    /// Apps (name or bundle id substrings) that get bare code, no fences.
    pub raw_code_apps: Vec<String>,
    /// Apps that get ``` fences even if Bolo would treat them as editors.
    pub fenced_code_apps: Vec<String>,
    #[serde(default)]
    pub jev: JevConfig,
}

impl Default for FormattingConfig {
    fn default() -> Self {
        Self {
            smart_code: true,
            paragraphs: true,
            list_cues: true,
            raw_code_apps: Vec::new(),
            fenced_code_apps: Vec::new(),
            jev: JevConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct JevConfig {
    pub enabled: bool,
    /// `typesafe` or `openrouter`; when unset, inferred from whichever key is found.
    pub provider: Option<crate::jev::JevProvider>,
    /// Model id; empty means the provider's default.
    pub model: String,
    pub timeout_ms: u64,
    pub api_key: Option<String>,
}

impl Default for JevConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: None,
            model: String::new(),
            timeout_ms: crate::jev::DEFAULT_TIMEOUT_MS,
            api_key: None,
        }
    }
}

/// A fully resolved Jev target: where to send, with which key and model.
#[derive(Debug, Clone, PartialEq)]
pub struct JevTarget {
    pub provider: crate::jev::JevProvider,
    pub api_key: String,
    pub model: String,
}

impl JevConfig {
    /// Resolves provider, API key, and model. The key comes from, in order:
    /// 1. Config `api_key` (provider inferred from its shape when unset)
    /// 2. The provider's env var (`TYPESAFE_API_KEY` / `OPENROUTER_API_KEY`)
    /// 3. For OpenRouter, the saved key in ~/.config/bolo/openrouter_api_key.txt
    /// 4. The provider's variable in ~/.env
    ///
    /// With no provider configured, TypeSafe sources are tried before OpenRouter.
    pub fn resolve(&self) -> Option<JevTarget> {
        use crate::jev::JevProvider;
        let config_key = self
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty());
        let (provider, api_key) = match (self.provider, config_key) {
            (Some(p), Some(k)) => (p, k.to_string()),
            (None, Some(k)) => (JevProvider::for_key(k), k.to_string()),
            (Some(p), None) => (p, provider_key(p)?),
            (None, None) => [JevProvider::TypeSafe, JevProvider::OpenRouter]
                .into_iter()
                .find_map(|p| provider_key(p).map(|k| (p, k)))?,
        };
        Some(JevTarget {
            provider,
            api_key,
            model: self.model_for(provider),
        })
    }

    /// The configured model, unless it is empty or an OpenRouter-style
    /// `typesafe/...` id that the TypeSafe API rejects as unknown.
    fn model_for(&self, provider: crate::jev::JevProvider) -> String {
        let model = self.model.trim();
        let incompatible =
            provider == crate::jev::JevProvider::TypeSafe && model.starts_with("typesafe/");
        if model.is_empty() || incompatible {
            provider.default_model().to_string()
        } else {
            model.to_string()
        }
    }
}

/// Looks up a provider's key outside the config file.
fn provider_key(provider: crate::jev::JevProvider) -> Option<String> {
    let var = provider.api_key_env();
    if let Ok(key) = std::env::var(var) {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if provider == crate::jev::JevProvider::OpenRouter {
        if let Some(key) = crate::userdata::read_saved_openrouter_api_key() {
            return Some(key);
        }
    }
    let home = std::env::var_os("HOME")?;
    let content = std::fs::read_to_string(std::path::PathBuf::from(home).join(".env")).ok()?;
    let prefix = format!("{var}=");
    content.lines().find_map(|line| {
        let clean = line
            .trim()
            .strip_prefix(&prefix)?
            .trim_matches('"')
            .trim_matches('\'')
            .trim();
        (!clean.is_empty()).then(|| clean.to_string())
    })
}

/// The on-screen recording pill (macOS), drawn by the `bolo-pill` helper.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct PillConfig {
    pub style: PillStyle,
    /// Keep a tiny handle on screen while idle; click it to start dictating.
    pub show_when_idle: bool,
    /// Show the words in the pill while they are spoken (a preview only).
    pub live_words: bool,
}

impl Default for PillConfig {
    fn default() -> Self {
        Self {
            // Linux has no pill renderer yet, so it keeps today's chime and banners.
            style: if cfg!(target_os = "macos") {
                PillStyle::Small
            } else {
                PillStyle::Hidden
            },
            show_when_idle: true,
            live_words: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PillStyle {
    Small,
    Large,
    Hidden,
}

impl PillStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            PillStyle::Small => "small",
            PillStyle::Large => "large",
            PillStyle::Hidden => "hidden",
        }
    }

    /// The names `as_str` produces, as typed by `bolo pill-style` or sent by the dashboard.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "small" => Some(PillStyle::Small),
            "large" => Some(PillStyle::Large),
            "hidden" => Some(PillStyle::Hidden),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct VocabConfig {
    pub enabled: bool,
}

impl Default for VocabConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct VisionConfig {
    /// Enable pointer-guided screen context capture.
    pub enabled: bool,
    /// Minimum circle angle in degrees (default: 315).
    pub min_angle_degrees: f64,
    /// Pixel budget of the cropped screenshot (default: standard).
    pub resolution: ScreenshotResolution,
    /// When to send the small full-screen context image (default: auto).
    pub context: crate::vision::shot::ContextPolicy,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_angle_degrees: 315.0,
            resolution: ScreenshotResolution::Standard,
            context: crate::vision::shot::ContextPolicy::Auto,
        }
    }
}

/// How many pixels a screenshot may keep before Bolo downscales it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotResolution {
    /// 1568 px long edge, 1568 visual tokens (Claude's standard tier).
    #[default]
    Standard,
    /// 2576 px long edge, 4784 visual tokens (Claude's high-resolution tier).
    High,
}

impl ScreenshotResolution {
    pub fn budget(self) -> crate::vision::shot::Budget {
        match self {
            Self::Standard => crate::vision::shot::Budget::STANDARD,
            Self::High => crate::vision::shot::Budget::HIGH,
        }
    }
}

/// The prompt library (`bolo library`): off by default, local only. Paths are the
/// owner's own and live only in their config, never in the code.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    /// Shows the Library tab and lets the dashboard start the library process.
    pub enabled: bool,
    /// Optional project list override. Otherwise uses projects.md from firstmate_home.
    pub registry: String,
    /// Optional Firstmate home. Reads selected local records when set.
    pub firstmate_home: String,
    /// Firstmate task prefixes to ignore, for a name that several projects share.
    pub firstmate_exclude: Vec<String>,
    /// Directory holding one folder per project, read only for README vocabulary. Empty: none.
    pub projects_root: String,
    /// Registry names that are routers (addressing them is no evidence), compared
    /// ignoring case.
    pub routers: Vec<String>,
    /// Bolo history file to read. Empty: the daemon's own `history.jsonl`.
    pub history: String,
    /// Where the library keeps its store and socket. Empty: `<data dir>/library`.
    pub dir: String,
    /// `hash` (built in, no model) or `ollama` (nomic-embed-text on this machine;
    /// falls back to `hash` until every sentence is embedded).
    pub embedder: String,
    /// Only this machine is accepted (127.0.0.1, ::1 or localhost); anything else is refused.
    pub ollama_url: String,
    /// The library process exits after this many idle minutes.
    pub idle_minutes: u64,
    /// A chapter closes at a session break once it holds this many prompts...
    pub chapter_min: usize,
    /// ...or at once at this many.
    pub chapter_cap: usize,
    /// A gap longer than this many minutes is a session break.
    pub session_gap_minutes: u64,
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            registry: String::new(),
            firstmate_home: String::new(),
            firstmate_exclude: Vec::new(),
            projects_root: String::new(),
            routers: vec!["firstmate".to_string()],
            history: String::new(),
            dir: String::new(),
            embedder: "hash".to_string(),
            ollama_url: "http://127.0.0.1:11434".to_string(),
            idle_minutes: 10,
            chapter_min: 7,
            chapter_cap: 10,
            session_gap_minutes: 60,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Port for the settings app, served on 127.0.0.1 only.
    pub port: u16,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self { port: 4525 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    pub provider: SttBackend,
    pub whisper: WhisperConfig,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            provider: SttBackend::Groq,
            whisper: WhisperConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SttBackend {
    Groq,
    Whisper,
    #[serde(rename = "faster-whisper")]
    FasterWhisper,
    /// Macs with Apple silicon only; Whisper does the work elsewhere.
    Parakeet,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WhisperConfig {
    /// ggml model name as published in ggerganov/whisper.cpp on Hugging Face
    /// (e.g. "large-v3-turbo", "small.en", "base.en").
    pub model: String,
    /// The local model stays in memory between dictations and is let go
    /// after this many minutes without one, so an unused Bolo holds little
    /// memory. The next dictation loads it again while you speak. 0 keeps
    /// it loaded.
    pub unload_after_idle_minutes: u64,
}

impl WhisperConfig {
    /// How long the local model may go unused before it is let go; `None`
    /// keeps it loaded.
    pub fn unload_after(&self) -> Option<std::time::Duration> {
        (self.unload_after_idle_minutes > 0)
            .then(|| std::time::Duration::from_secs(self.unload_after_idle_minutes * 60))
    }
}

impl Default for WhisperConfig {
    fn default() -> Self {
        Self {
            model: "large-v3-turbo".to_string(),
            unload_after_idle_minutes: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EnhanceConfig {
    pub model: String,
}

impl Default for EnhanceConfig {
    fn default() -> Self {
        Self {
            model: "llama-3.3-70b-versatile".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub notifications: bool,
    /// Play the dictation start and screenshot cues.
    pub sounds: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            notifications: true,
            sounds: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_restore_delay_ms() -> u64 {
    300
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct InjectConfig {
    pub method: InjectMethod,
    pub type_delay_ms: u64,
    #[serde(default = "default_true")]
    pub restore_clipboard: bool,
    /// macOS only: Linux keeps the words on the clipboard for a fixed time
    /// (`inject::give_back::GIVE_BACK_AFTER`).
    #[serde(default = "default_restore_delay_ms")]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub restore_delay_ms: u64,
    pub terminal: TerminalPasteConfig,
}

impl Default for InjectConfig {
    fn default() -> Self {
        Self {
            method: InjectMethod::Paste,
            type_delay_ms: 2,
            restore_clipboard: true,
            restore_delay_ms: 300,
            terminal: TerminalPasteConfig::default(),
        }
    }
}

/// How dictation is pasted into terminals. Terminal agents collapse a large
/// paste into a placeholder, so Bolo sends several small pastes instead.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct TerminalPasteConfig {
    /// Paste into terminals as several small pastes so agents show the text.
    pub split_paste: bool,
    /// Per piece, in UTF-16 units (Claude Code collapses above 800, agy above 1000).
    pub max_paste_chars: usize,
    /// Line breaks per piece (Claude Code collapses above 2; keep >= 2 for blank lines).
    pub max_paste_newlines: usize,
    /// Pause between pieces so the terminal reads one before the next is copied.
    pub settle_ms: u64,
    /// Above this many text pieces, paste once as before.
    pub max_pieces: usize,
    /// Also treat these apps (name or bundle id substrings) as terminals.
    pub extra_apps: Vec<String>,
    /// Never treat these apps as terminals; wins over everything.
    pub exclude_apps: Vec<String>,
}

impl Default for TerminalPasteConfig {
    fn default() -> Self {
        Self {
            split_paste: true,
            max_paste_chars: 800,
            max_paste_newlines: 2,
            settle_ms: 50,
            max_pieces: 40,
            extra_apps: Vec::new(),
            exclude_apps: Vec::new(),
        }
    }
}

impl TerminalPasteConfig {
    /// The per-piece budget, clamped so every piece can hold at least one unit.
    pub fn budget(&self) -> crate::inject::split::PasteBudget {
        crate::inject::split::PasteBudget {
            max_units: self.max_paste_chars.max(1),
            max_breaks: self.max_paste_newlines.max(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InjectMethod {
    /// Clipboard + portal-synthesized Ctrl+V: whole text appears at once.
    Paste,
    /// Portal keystroke typing, char by char.
    Portal,
    /// Clipboard only; the user pastes manually.
    Clipboard,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroqConfig {
    pub model: String,
    pub language: String,
    pub temperature: f32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VadConfig {
    pub speech_threshold: f32,
    pub endpoint_silence_ms: u64,
    pub min_speech_ms: u64,
    pub preroll_ms: u64,
    pub max_utterance_ms: u64,
    /// When false, trailing silence never ends a recording — only
    /// Ctrl+Space, Alt+P, or the max_utterance_ms cap do.
    #[serde(default = "default_false")]
    pub auto_endpoint: bool,
}

fn default_false() -> bool {
    false
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        Ok(toml::from_str(&text)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inject_from(toml_text: &str) -> InjectConfig {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            inject: InjectConfig,
        }
        toml::from_str::<Wrapper>(toml_text).unwrap().inject
    }

    fn pill_from(toml_text: &str) -> PillConfig {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            pill: PillConfig,
        }
        toml::from_str::<Wrapper>(toml_text).unwrap().pill
    }

    #[test]
    fn pill_defaults_to_a_small_pill_with_an_idle_handle_on_macos() {
        let cfg = pill_from("");
        assert_eq!(
            cfg.style,
            if cfg!(target_os = "macos") {
                PillStyle::Small
            } else {
                PillStyle::Hidden
            }
        );
        assert!(cfg.show_when_idle);
        let shipped = Config::load(Path::new("config.toml")).unwrap().pill;
        assert_eq!(shipped.style, PillStyle::Small);
        assert!(shipped.show_when_idle);
    }

    #[test]
    fn the_local_model_is_let_go_after_ten_idle_minutes_unless_kept() {
        use std::time::Duration;
        let shipped = Config::load(Path::new("config.toml")).unwrap().stt.whisper;
        assert_eq!(shipped.unload_after(), Some(Duration::from_secs(600)));
        assert_eq!(
            WhisperConfig::default().unload_after(),
            Some(Duration::from_secs(600))
        );
        let kept: WhisperConfig =
            toml::from_str("model = \"base.en\"\nunload_after_idle_minutes = 0").unwrap();
        assert_eq!(kept.unload_after(), None);
        let quick: WhisperConfig = toml::from_str("unload_after_idle_minutes = 2").unwrap();
        assert_eq!(quick.unload_after(), Some(Duration::from_secs(120)));
    }

    #[test]
    fn sounds_default_on_and_parse() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            daemon: DaemonConfig,
        }
        let none = toml::from_str::<Wrapper>("").unwrap().daemon;
        assert!(none.sounds);
        let set = toml::from_str::<Wrapper>("[daemon]\nsounds = false\n")
            .unwrap()
            .daemon;
        assert!(!set.sounds);
        let shipped = Config::load(Path::new("config.toml")).unwrap().daemon;
        assert!(shipped.sounds);
    }

    #[test]
    fn pill_settings_parse() {
        let cfg = pill_from("[pill]\nstyle = \"hidden\"\nshow_when_idle = false\n");
        assert_eq!(cfg.style, PillStyle::Hidden);
        assert!(!cfg.show_when_idle);
        assert_eq!(cfg.style.as_str(), "hidden");
        assert_eq!(
            pill_from("[pill]\nstyle = \"small\"\n").style.as_str(),
            "small"
        );
        assert_eq!(
            pill_from("[pill]\nstyle = \"large\"\n").style,
            PillStyle::Large
        );
    }

    #[test]
    fn pill_style_names_round_trip() {
        for style in [PillStyle::Small, PillStyle::Large, PillStyle::Hidden] {
            assert_eq!(PillStyle::parse(style.as_str()), Some(style));
        }
        assert_eq!(PillStyle::parse(" Large "), Some(PillStyle::Large));
        assert_eq!(PillStyle::parse("huge"), None);
        assert_eq!(PillStyle::parse(""), None);
    }

    #[test]
    fn terminal_paste_defaults_when_section_is_absent() {
        let cfg = inject_from("[inject]\nmethod = \"paste\"\n");
        assert_eq!(cfg.terminal, TerminalPasteConfig::default());
        assert!(cfg.terminal.split_paste);
        assert_eq!(cfg.terminal.max_paste_chars, 800);
        assert_eq!(cfg.terminal.max_paste_newlines, 2);
        assert_eq!(cfg.terminal.settle_ms, 50);
        assert_eq!(cfg.terminal.max_pieces, 40);
        assert!(cfg.terminal.extra_apps.is_empty());
        assert!(cfg.terminal.exclude_apps.is_empty());
        assert_eq!(inject_from("").terminal, TerminalPasteConfig::default());
        assert_eq!(
            InjectConfig::default().terminal,
            TerminalPasteConfig::default()
        );
    }

    #[test]
    fn terminal_paste_custom_values_parse() {
        let cfg = inject_from(
            r#"
            [inject.terminal]
            split_paste = false
            max_paste_chars = 150
            max_paste_newlines = 1
            settle_ms = 100
            max_pieces = 10
            extra_apps = ["com.microsoft.VSCode"]
            exclude_apps = ["Warp"]
            "#,
        );
        assert!(!cfg.terminal.split_paste);
        assert_eq!(cfg.terminal.max_paste_chars, 150);
        assert_eq!(cfg.terminal.max_paste_newlines, 1);
        assert_eq!(cfg.terminal.settle_ms, 100);
        assert_eq!(cfg.terminal.max_pieces, 10);
        assert_eq!(cfg.terminal.extra_apps, vec!["com.microsoft.VSCode"]);
        assert_eq!(cfg.terminal.exclude_apps, vec!["Warp"]);
        // The rest of [inject] keeps its defaults.
        assert!(cfg.restore_clipboard);
        assert_eq!(cfg.restore_delay_ms, 300);
    }

    #[test]
    fn vision_screenshot_defaults_and_overrides() {
        use crate::vision::shot::{Budget, ContextPolicy};
        let parse = |s: &str| toml::from_str::<VisionConfig>(s).unwrap();
        let cfg = parse("");
        assert!(cfg.enabled);
        assert_eq!(cfg.resolution, ScreenshotResolution::Standard);
        assert_eq!(cfg.resolution.budget(), Budget::STANDARD);
        assert_eq!(cfg.context, ContextPolicy::Auto);
        let cfg = parse("resolution = \"high\"\ncontext = \"never\"\n");
        assert_eq!(cfg.resolution.budget(), Budget::HIGH);
        assert_eq!(cfg.context, ContextPolicy::Never);
        assert!(toml::from_str::<VisionConfig>("resolution = \"huge\"").is_err());
        // The shipped config.toml spells the defaults out.
        let shipped: Config = toml::from_str(include_str!("../config.toml")).unwrap();
        assert_eq!(shipped.vision.resolution, ScreenshotResolution::Standard);
        assert_eq!(shipped.vision.context, ContextPolicy::Auto);
    }

    #[test]
    fn terminal_paste_partial_section_keeps_other_defaults() {
        let cfg = inject_from("[inject.terminal]\nsettle_ms = 75\n");
        assert_eq!(cfg.terminal.settle_ms, 75);
        assert_eq!(cfg.terminal.max_paste_chars, 800);
        assert!(cfg.terminal.split_paste);
    }

    #[test]
    fn terminal_paste_budget_is_clamped_to_at_least_one() {
        let cfg = inject_from("[inject.terminal]\nmax_paste_chars = 0\nmax_paste_newlines = 0\n");
        let budget = cfg.terminal.budget();
        assert_eq!(budget.max_units, 1);
        assert_eq!(budget.max_breaks, 1);

        let default = TerminalPasteConfig::default().budget();
        assert_eq!(default.max_units, 800);
        assert_eq!(default.max_breaks, 2);
    }
}
