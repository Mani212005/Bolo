<p align="center">
  <img src="assets/Bolo.png" alt="Bolo Logo" width="120" />
</p>

<p align="center">
  <a href="https://demo-ten-ochre-18.vercel.app/"><img src="https://img.shields.io/badge/Bolo-Website-0284c7?style=for-the-badge&logo=vercel" alt="Visit the Bolo website" /></a>
  <a href="https://demo-ten-ochre-18.vercel.app/playground"><img src="https://img.shields.io/badge/Demo-Speech%20Playground-0284c7?style=for-the-badge" alt="Try the speech playground" /></a>
  <a href="https://github.com/Mani212005/Bolo"><img src="https://img.shields.io/badge/License-MIT-blue?style=for-the-badge" alt="MIT License" /></a>
</p>

# Bolo: Open-Source Voice Dictation for macOS & Linux

Fast, private voice dictation and speech-to-text for macOS and Linux. An open-source alternative to Wispr Flow and Superwhisper with on-device local Whisper and ultra-fast Groq Whisper STT.

Press a global hotkey, speak naturally, and high-accuracy transcribed text appears directly at your cursor in any application.

https://github.com/user-attachments/assets/23e37f79-94b2-426d-8702-82cffda74c05

---

## Bolo vs. Wispr Flow vs. Superwhisper

| Feature | Bolo | Wispr Flow | Superwhisper |
|---|---|---|---|
| **License & Price** | **100% Free & Open Source (MIT)** | Paid subscription ($12+/mo) | Paid subscription ($8+/mo) |
| **Privacy & Local STT** | **Yes** (whisper.cpp & faster-whisper) | No (Cloud only) | Yes (Local models) |
| **Ultra-Fast Cloud STT** | **Yes** (Groq Whisper in ~250ms) | Yes (Proprietary cloud) | Yes (Cloud credits) |
| **Linux Support** | **Yes** (Wayland & X11) | No (macOS & Windows only) | No (macOS only) |
| **macOS Support** | **Yes** (Native Cocoa & Apple Silicon) | Yes | Yes |
| **Mid-Speech Clipboard Splice** | **Yes** (`Option+V` without stopping) | No | No |
| **Audio Playback & History** | **Yes** (Built-in playback engine) | Limited | Limited |
| **AI Prompt Enhancement** | **Yes** (Groq LLaMA-3.3-70B) | Yes | Yes (Paid tier) |
| **Custom Vocabulary Biasing** | **Yes** (Plain text & UI chips) | Yes | Yes |
| **Interactive Web Demo** | **Yes** (Vercel-ready browser demo) | No | No |

---

## Features

- **Global Push-to-Talk Hotkey**: Press `Ctrl + Space` anywhere to start and stop speech-to-text dictation at your cursor.
- **Mid-Dictation Clipboard Splicing**: Press `Option + V` mid-speech to insert links, code, or copied text without pausing audio.
- **On-Device Privacy & Local Models**: Run speech recognition completely offline with whisper.cpp and faster-whisper.
- **Ultra-Fast Cloud Transcription**: Transcribe long voice notes in ~250ms using Groq Whisper-Large-v3.
- **Recording Pill (macOS)**: A small always-on-top pill at the bottom of the screen shows a live mic waveform while Bolo records, a moving wave while it transcribes, and a check when the text lands. Click it to start, stop or resume; drag it anywhere; right-click it to switch style, show or hide the idle handle, or open the dashboard. Pick **Small**, **Large** (bigger waveform, timer, Pause/Resume and Stop buttons) or **Hidden** in the dashboard's *Recording indicator* card, with `bolo pill-style`, or from the pill's menu; it applies at once. It never takes focus from the app you dictate into, stays out of screenshots and screen sharing, and honours Reduce Motion and VoiceOver.
- **Live Words (macOS)**: Your words show in grey while you speak, right at your text cursor, until the final text is pasted in their place. They are only drawn over the app, which never gets them, so they cannot be sent or saved by mistake. Text you paste with Cmd+V meanwhile goes in at that point of the dictation. Where Bolo cannot tell where the cursor is, or the words would cover your text (text after the cursor, a selection, a password, a terminal), they show in the pill instead. They are a preview from Apple's on-device speech recognition: never pasted, never saved, and the audio stays on your Mac. They follow the language of your Mac; English (India) also writes Hindi and Hinglish in Roman letters. Turn them off in the dashboard, from the pill's menu, or with `bolo pill-words off`.
- **Sound Cues**: Two short, soft cues so you never have to wonder: a rising pair of notes when dictation starts, and a camera-shutter tick the instant a pointed screenshot has been taken (a failed capture stays silent, so a cue always means it worked). They play through a pre-opened output stream, a few milliseconds after the trigger, and go through your Mac's output, so system mute and volume apply. Turn them off in the dashboard's *Audio Chimes & Feedback* settings or with `[daemon] sounds`; it applies at once. The cues are original, synthesised by `scripts/sounds/generate.py` (see [`assets/sounds/README.md`](assets/sounds/README.md)).
- **Native Popup & History Dashboard**: Search past voice dictations, filter image-bearing transcriptions, and listen back with the built-in audio playback engine.
- **Screen Context Lightbox & Bulk Image Copy**: Browse captured screenshots with an always-visible per-card images section, expand images in a full-screen modal, and copy single screenshots or all transcription images directly to your clipboard.
- **One-Click AI Prompt Enhancement**: Refine raw speech and rambles into structured prompts using LLaMA-3.3-70B with settings-configurable models and API keys.
- **Real-Time Jev Semantic Formatting & Smart Code**: Automatically classifies code vs prose and tags programming languages (```` ```rust ````, ```` ```python ````) and layers lists/paragraphs using the sub-400ms Jev decision engine with heuristic fallback.
- **Custom Vocabulary Biasing**: Add technical terms, proper nouns, and acronyms for accurate phonetic transcription.
- **Audio File Drag and Drop**: Drop any audio file directly into the dashboard for immediate speech-to-text transcription.
- **Point-to-Capture Screen Context**: While dictating, point at what you mean and Bolo attaches a screenshot of just that part, the way you would crop one for an agent. On macOS hold `Control` and move the pointer in a circle over it (hover only, do not click); the screen is frozen the instant you press `Control`, so a hover, tooltip or open menu stays on screen and in the screenshot, as with Cmd+Shift+4. Bolo crops the UI element under the pointer, or a 640x400 area around it, from the display it is on. On Linux tap `Control` on its own (or run `bolo capture`) and select the area in the screenshot dialog. See [Screenshots](#screenshots).
- **Browser Web Demo & Launch Page**: Visit the [Bolo website](https://demo-ten-ochre-18.vercel.app/) or try dictation in the [speech playground](https://demo-ten-ochre-18.vercel.app/playground).

---

## Global Shortcuts

| Shortcut (macOS) | Shortcut (Linux) | Action |
|---|---|---|
| `Ctrl + Space` | `Ctrl + Space` | **Start / Stop Dictation**: Pastes text at cursor and copies to clipboard |
| `Option + V` (`⌥V`) | `Alt + V` | **Quick-Splice Clipboard**: Injects clipboard text mid-speech without stopping audio |
| `Option + P` (`⌥P`) | `Alt + P` | **Pause / Resume**: Temporarily freezes ongoing voice recording |
| `Option + I` (`⌥I`) | `Alt + I` | **Re-Type Last**: Types the most recent transcription at cursor position |
| `Option + C` (`⌥C`) | `Alt + C` | **Copy Selection & Splice**: Copies selected text from frontmost app and splices |
| `Control` + circle the pointer | Tap `Control` alone | **Capture Screen Context** (while dictating): screenshots what you point at |

---

## Quickstart & Installation

One command installs dependencies, compiles native binaries, and sets up the background daemon:

```bash
git clone https://github.com/Mani212005/Bolo.git
cd Bolo
./install.sh
```

### 1. Launch

```bash
bolo
```

*Running `bolo` makes sure the background daemon is running (which shows the recording pill on macOS); it opens no window. Run `bolo settings` for the dashboard and `bolo exit` to shut down.*

On macOS the daemon also starts `bolo-pill` (built and installed next to `bolo` by `install.sh`): the small recording pill described above. It is optional; without the helper (`bolo` tells you how to install it), with `bolo pill-style hidden`, and on Linux, Bolo keeps its sound cues and its "Listening / Paused / Transcribing" notification banners. While the pill is showing, those three banners are skipped as redundant; result and error banners always stay. If you hide the pill from its own menu, bring it back with `bolo pill-style small` or the dashboard.

### 2. macOS Permissions (One-Time Setup)

Grant the following permissions in **System Settings > Privacy & Security**:
- **Microphone**: For voice dictation audio capture.
- **Accessibility**: To paste transcribed text directly at your cursor (`Cmd+V`).
- **Speech Recognition**: For the live words only. macOS asks once, when Bolo starts. Its standard text says audio may be sent to Apple; Bolo only ever asks for on-device recognition. If you say no, everything but the live words works.
- **Screen & System Audio Recording**: To take the screenshots you circle while dictating. Without it, the dashboard says so.
- **Input Monitoring**: To hold `Control` and circle something for a screenshot when Accessibility is off.

Without Accessibility, Bolo does not claim to have pasted: it leaves the text on the clipboard, the pill says so (click it to open the right settings page), and the dashboard lists what does not work. The hotkeys keep working, because macOS delivers them to Bolo without any permission and keeps them out of your document. If another app already owns one of them, the dashboard names the hotkey that also types a character.

Bolo pastes only into the window you were speaking into. If you switch to another app, another window of the same app, or a panel such as Spotlight before the text is ready, nothing is pasted there. The pill says "Copied. Press Cmd+V where you want it." and the whole text is on the clipboard. The same happens when macOS cannot say which window has the keyboard.

### 3. Linux Integration

On Linux, `install.sh` configures your systemd user service, GNOME hotkeys, and XDG Desktop Portals for Wayland and X11. Access the web dashboard at `http://127.0.0.1:4525` or via `bolo settings`.

The dashboard accepts browser requests only from its own localhost page, and its screenshot endpoint serves files only from Bolo's sessions directory.

---

## CLI Commands

```bash
bolo                     # Start the daemon (and the recording pill on macOS); no window
bolo settings            # Open the settings & history dashboard (also: ui, history)
bolo pill-style large    # Recording pill style: small, large or hidden (live)
bolo pill-idle off       # Hide or show the tiny idle handle (live)
bolo pill-words off      # Hide or show your words while you speak (live)
bolo exit                # Cleanly terminate daemon, pill and dashboard window
bolo daemon              # Run background engine in foreground for logs
bolo toggle              # Toggle voice dictation start / stop
bolo quick-splice        # Splice clipboard into ongoing recording
bolo pause               # Pause or resume ongoing voice recording
bolo insert-last         # Re-type the most recent transcript at cursor
bolo enhance             # Enhance the last transcript with AI
bolo transcribe <file>   # Transcribe a local audio WAV file
bolo events              # Print the live event stream (phase, mic level, outcome) as JSON lines
bolo eval-format         # Score code detection on labeled cases (--jev compares Jev, --lists scores spoken lists)
bolo split-preview       # Read text on stdin, print terminal paste pieces as JSON
bolo library help        # Prompt library commands, including import sync, scheduling and PRD export
```

---

## Configuration

Bolo configuration files live in `~/.config/bolo/`:

- **`~/.config/bolo/config.toml`**: Speech engine, models, hotkeys, and VAD parameters.
  ```toml
  [stt]
  provider = "faster-whisper" # "faster-whisper", "whisper", "parakeet" (Macs with Apple silicon), or "groq"

  [stt.whisper]
  model = "small.en"          # "tiny.en", "base.en", "small.en", "large-v3-turbo"
  unload_after_idle_minutes = 10 # free the local model's memory after this long unused; 0 keeps it loaded

  [groq]
  model = "whisper-large-v3"
  language = "en"
  temperature = 0.0

  [vad]
  auto_endpoint = false       # false = manual push-to-talk toggle
  max_utterance_ms = 1800000  # 30-minute maximum recording cap

  [vision]
  enabled = true              # point-to-capture screen context while dictating
  min_angle_degrees = 315.0   # minimum circle arc angle threshold (macOS)
  resolution = "standard"     # "standard" (1568 px) or "high" (2576 px, about 3x the image tokens)
  context = "auto"            # full-screen context image: "auto", "always" or "never"

  [daemon]
  sounds = true               # dictation start and screenshot cues

  [pill]
  style = "small"             # macOS recording pill: "small", "large" or "hidden"
  show_when_idle = true       # tiny handle on screen while idle; click it to dictate
  live_words = true           # show your words while you speak (a preview, never pasted)

  [formatting]
  smart_code = true           # fallback heuristic wrapping code in markdown backticks

  [formatting.jev]
  enabled = true              # real-time semantic predictive formatting via Jev
  # provider = "typesafe"    # "typesafe" (default) or "openrouter"; inferred from the key when unset
  # model = "jev-latest"     # empty = provider default
  timeout_ms = 2500           # async decision timeout (cleanly falls back if exceeded)
  # api_key = "..."          # optional: config, else TYPESAFE_API_KEY / OPENROUTER_API_KEY from env or ~/.env
  ```

  **Parakeet** transcribes while you speak, so your words are there right after you stop, however long you spoke. To use it: choose it in the dashboard (or set `provider = "parakeet"`), run `./install.sh` again, and start Bolo again. It needs a Mac with Apple silicon, macOS 14, and about 1 GB of disk; the 483 MB model is downloaded once. Whisper runs beside it and does the work until Parakeet is ready, and whenever it fails. On clear speech it makes slightly more mistakes than Whisper `small.en`, on quiet speech fewer. It knows 25 European languages; for others keep Whisper.

- **`~/.config/bolo/vocabulary.txt`**: Custom word prompts (names, brand terms, acronyms), one per line. If a word still comes out wrong, name what Bolo writes instead: `Groq = Grok, Grock`.
- **`~/.config/bolo/enhance_prompt.txt`**: Prompt template for AI enhancement.
- **`~/.env`**: Optional `GROQ_API_KEY=gsk_...` and `TYPESAFE_API_KEY=...` (or `OPENROUTER_API_KEY=sk-or-...`) for cloud transcription, LLaMA enhancement, and Jev formatting decisions.

---

## Prompt library

Every dictation you make, sorted by project, kept on this Mac. It is **off by default** and
nothing leaves the machine: there is no hosted model, no account and no network call (an
optional local `ollama` on 127.0.0.1 is the only thing it will ever talk to).

What it gives you, in the dashboard's **Library** tab:

- **Direction** shows sessions, weekly attention and speech by project, and prompting
  trends such as median prompt length and follow-up corrections. Attention is an estimate
  from gaps between prompts in a session, capped at 30 minutes per gap.
- **Projects** shows 12 weeks of activity per project. Open a project for the chapter
  timeline, topics, original and current intent, and drift by chapter. The curve measures
  text distance from the first two chapters and flags increases of 0.20 or more.
- **Decisions** lists cue-phrase matches with links to the original prompts. A stated
  reason is a verbatim quote. Use **Note** to add your own reason or annotation, or
  **Dismiss** to hide a match. Both actions can be undone.
- **Insights** surface evidence for repeated requests, quiet topics, missing reasons,
  attention shifts, and other prompting patterns.
- **PRD** previews a cited Markdown skeleton for a project. Use **Copy Markdown** or
  **Download .md** to export it, or run `bolo library prd <project>` to print it.
  The library never writes the PRD into a project repository.
- **Inbox**: where the library is unsure. *Check* shows one sentence at a time; answer from
  the keyboard (`Enter` accept, `1`-`8` pick a project, `G` General, `N` Noise, `L` other,
  `S` skip, `P` whole prompt, `Z` undo). *New projects* groups unsorted prompts that talk
  about the same thing so you can name them. *Gold* has you label whole prompts, which is
  what the library is measured against.
- **Search** (`Cmd-K`): words and meaning, with filters `project:name`, `before:2026-03-01`,
  `after:2026-01-01`, `is:decision`, `is:question`. Dictating into the search box is never
  ingested as a prompt.
- A prompt that talks about several projects is split into segments, each labelled on its
  own. Click a coloured part of a prompt to relabel it, or select words to label just those.

How it decides: project names (spoken and misheard variants), words typical of each
project, similarity to prompts you labelled, and "same project as the one before"
stickiness. When you configure a Firstmate home, strongly matching task briefs can add
weak label evidence. Your own labels take precedence. Your answers are kept in an append-only log (`bolo library export-actions`);
marking text **Noise** drops that text for good, **Forget** erases a whole prompt.

Turn it on:

```bash
bolo library enable                     # sets enabled = true under [library]
$EDITOR ~/.config/bolo/config.toml      # optional: registry = "/path/to/projects.md"
bolo library sync --dry-run             # writes nothing; shows how it would sort your last 30 days
bolo settings                           # open the Library tab; it starts the library process itself
```

```toml
[library]
enabled = true
firstmate_home = "/path/to/firstmate"   # optional: read Firstmate's local records
firstmate_exclude = []                  # task prefixes to ignore, for a name several projects share
registry = "/path/to/projects.md"       # optional override for the Firstmate project list
projects_root = "/path/to/projects"     # optional: one folder per project, README read for vocabulary
routers = ["firstmate"]                 # registry names that are dispatchers, never a project
embedder = "hash"                       # or "ollama" (see below)
```

With `firstmate_home` set, Bolo reads `data/projects.md`, task `brief.md` files,
`data/done-archive.md`, `data/backlog.md`, and `data/captain.md` locally. It uses these
for weak labels, outcome signals, priority comparisons, and recorded Captain's Call
answers. Firstmate files stay read-only, and raw briefs, rules, and recorded answers
stay out of PRD exports. Set `registry` on its own to use only a project list. With
neither setting, only projects you create in the tab exist. To try it first with invented
data: `bolo library demo /tmp/bolo-demo` writes a made-up history and prints a `[library]` block
(it refuses to overwrite an existing `history.jsonl` or `projects.md`). Add the block to a
scratch copy of Bolo's config, replacing any existing `[library]` block, and run
`bolo library sync --dry-run --config <file>`.

The library runs as its own process (`bolo library serve`, started by the tab and gone after
10 idle minutes), so a library fault cannot reach dictation. It talks to the dashboard over a
private Unix socket and keeps its data in `~/.local/share/bolo/library` (mode 0700). It reads
Bolo's `history.jsonl` and never changes it.

New history rows can record the frontmost app name and bundle identifier or Linux app class.
Dictation rows can also include `piece_breaks`, the UTF-8 byte offsets in the saved text where
later speech pieces start. Window titles are excluded. The library's current classifiers
ignore these fields. The story, insight rules, and PRD skeleton use local deterministic text
analysis.

The background daemon logs dictation length and timing to `~/.config/bolo/bolo-daemon.log`
and rotates at 1 MiB, keeping one previous file as `bolo-daemon.log.1`.

### Import history from another machine

Copy that machine's `history.jsonl` into the library's `imports` directory whenever you want
to refresh it. Use one filename ending in `.jsonl` per machine. `bolo library status` prints
the imports path, including when you set a custom `[library].dir`.

```bash
imports_dir="$HOME/.local/share/bolo/library/imports"
(umask 077 && mkdir -p "$imports_dir")
(umask 077 && scp linux-fleet:~/.local/share/bolo/history.jsonl "$imports_dir/linux-fleet.part") &&
  mv "$imports_dir/linux-fleet.part" "$imports_dir/linux-fleet.jsonl"
bolo library sync
```

The temporary filename keeps sync from reading the file mid-transfer. Keep the same final
filename on each copy to preserve prompt IDs and review decisions. The prompt view shows
the machine label from that filename. A repeated copy deduplicates by prompt ID. Each
source has its own deletion tracking. A single missing prompt is purged after two syncs
see the same size and modification time. If a snapshot goes missing, becomes empty, or
loses all known prompts or more than the greater of 20 prompts and 20%, sync keeps them
and reports a reset for that source.

### Schedule sync on macOS

```bash
bolo library schedule enable            # install the per-user LaunchAgent
bolo library schedule disable           # unload and remove it
```

The schedule is opt-in and separate from `bolo library enable`. While you are logged in,
launchd starts a low-priority sync every 30 minutes. It skips the tick on battery power,
while Bolo is recording, paused, or transcribing, or while the library is disabled.
It rechecks power and dictation between source scans and model batches. A skipped tick
leaves the work for the next sync. Run `bolo library sync` for a manual refresh.

Meaning-based search and similarity use a built-in hashing embedder by default (no download).
For better ones install a small local model yourself (`ollama pull nomic-embed-text`, about
0.3 GB) and set `embedder = "ollama"`. The library refuses model work below 2 GiB of free disk,
waits while you are dictating, and only ever connects to 127.0.0.1.

`bolo library eval` scores the labeller against the prompts you labelled in Gold mode
(targets: 85% of text labelled right, 90% precision on what it accepts without asking, 75% of
segments accepted without asking, 0.70 boundary F1 on multi-project prompts). `bolo library
eval --synthetic` runs the same check on a generated corpus: it proves the plumbing and guards
against regressions, it says nothing about your own accuracy.

---

## Screenshots

A full-screen capture is several times larger than a vision model's image budget, so the model shrinks it and small text blurs. Bolo sends what a person would crop instead:

- **The part you point at.** macOS: the accessibility element under the pointer (a dialog, a panel, a list) with 16 pt of padding, or a 640x400 pt area around the pointer when the element is tiny or fills most of the screen. On a table row, the crop is the table's full width (first column included) from its header down to the pointed row and one row after it, so the row keeps the cells that say what it is. When that band would shrink the row below 1 output pixel per point, the header is kept on top of the few rows around the pointed one and a dashed band stands for the rows left out; when the table is scrolled past its header, only those rows are kept, even if a sticky header stays pinned on screen. It is cropped from the display under the pointer at that display's native pixels. Linux: the area you select.
- **What was on screen at the press.** macOS grabs the display under the pointer the instant `Control` goes down while you dictate, and every capture of that hold is cut from that frame. Until you let go of `Control`, apps do not see the pointer move (it still moves, and Bolo still follows the circle), so the hover, tooltip or menu highlight you were showing stays on screen while you circle it. Moves reach the apps again after 10 s of holding, when the dictation stops mid-hold, or if the system pauses Bolo's keyboard watcher or Bolo quits. If the screen could not be grabbed, nothing is held back and the capture is live. Holding moves back from the apps needs the Accessibility permission; without it Bolo only listens. A circle on another display than the one under the pointer at the press is captured as it is then.
- **No ring over the content.** A 3 px `#00BFFF` frame is added around the crop as new pixels, so it never hides text. A table crop also has a thin box on the pointed row's top and bottom boundary lines and in the margins beside it, never across its text, and the row is banded on the context image.
- **Sized for the model.** The crop stays at native resolution up to Claude's standard budget (1568 px long edge, 1568 image tokens; at 2x the default area fits with no resampling) and is downscaled with Lanczos3 only beyond it. `resolution = "high"` raises the budget to 2576 px / 4784 tokens. Saved as lossless RGB PNG without metadata.
- **Context when it helps.** A 768 px full-screen image with the region outlined (`context-N-screen.png`) follows the crop when the crop covers under 35% of the display or the dictation talks about the screen, page, app, window or layout (`context = "auto"`).
- **Where they go.** Each dictation's images and `context.md` are kept in `~/.local/share/bolo/sessions/<session>/` for 7 days. macOS pastes them into GUI apps, or as quoted paths into terminals. On Linux, when you capture a screenshot, its quoted paths are added to the end of your dictated text in whatever app has focus. Claude Code and other CLI agents attach them as images; in other apps, the paths appear as text.

On Linux, GNOME on Wayland does not let apps read the pointer position, so Bolo cannot know what you point at: tapping `Control` opens the system screenshot dialog to select the area (choose *Selection*). Bolo first takes a silent full-display capture to locate the selected area and, when the context policy allows, provide its context image; the first time, GNOME may ask whether Bolo may take screenshots. Tapping `Control` is read from the keyboard device, which needs your user in the `input` group; without it, bind `bolo capture` to a key in *Settings > Keyboard > Custom Shortcuts*. Keyboards connected after Bolo starts need a Bolo restart for Control-tap detection; the configured `bolo capture` shortcut works regardless.

## Dictating into terminal agents

Terminal agents such as Claude Code and Antigravity (`agy`) collapse a large paste into a placeholder like `[Pasted text #1 +4 lines]`, so you cannot see or fix what you dictated. On macOS, when the frontmost app is a terminal (Terminal, iTerm2, WezTerm, Ghostty, kitty, Alacritty, Warp, Hyper, Tabby, Termius), Bolo pastes the dictation as several small pastes instead of one. Each piece stays under the agents' collapse limits, so every word shows. Paragraph breaks are kept, the clipboard is saved once before the first piece and restored once after the last, and other apps still get a single paste.

- **Interrupted pastes:** if you switch windows mid-paste, Bolo stops, tells you how many parts landed and leaves the whole dictation on the clipboard. If you copy something new mid-paste, Bolo stops and keeps your copy. `bolo insert-last` (Alt+I) inserts the whole dictation again.
- **Screenshots:** each screenshot path is its own paste. Claude Code turns a paste that is only an image path into an attached image (`[Image #1]`); `agy` keeps the quoted path as text.
- **Long dictations:** one that needs more than `max_pieces` (40) pieces is pasted once, and the agent shows a placeholder.
- **Built-in terminals in an IDE:** VS Code, Cursor, Zed and JetBrains look like the IDE to Bolo, not a terminal, so they keep a single paste. To split there, add the IDE to `extra_apps`.

```toml
[inject.terminal]
split_paste = true          # false = always one paste
max_paste_chars = 800       # per piece, UTF-16 units (Claude Code collapses above 800, agy above 1000)
max_paste_newlines = 2      # line breaks per piece (Claude Code collapses above 2)
settle_ms = 50              # pause between pieces; raise to 100 if a piece is ever lost or doubled
max_pieces = 40             # above this, paste once
extra_apps = ["com.microsoft.VSCode"]  # also split in these apps (name or bundle id substring)
exclude_apps = []           # never split in these apps; wins over everything
```

`bolo split-preview` reads text on stdin and prints the pieces as a JSON array. `scripts/paste-e2e/paste_e2e.py` checks the pieces against the installed Claude Code and `agy` in a private tmux server (it never submits a prompt).

---

## Architecture

```
+-------------------------------------------------------------+
|                    macOS / Linux Desktop                    |
|   (Any App: VS Code, Slack, Browser, Terminal, Notes)       |
+------------------------------+------------------------------+
                               |
            +------------------+------------------+
            |                                     |
            v                                     v
   [ Native Hotkey Engine ]              [ Native Popup UI ]
    * macOS: CGEventTap / Carbon          * Swift Cocoa + WebKit (Mac)
    * Linux: Desktop Portal Keybind       * Web Dashboard (Linux)
            |                                     |
            +------------------+------------------+
                               v
                    [ Bolo Core Daemon ]
                 * Audio Stream (16kHz cpal)
                 * Silero VAD (Speech Detection)
                 * Mid-Speech Splicing Engine
                 * WAV Capture Storage
                 * Event stream -> bolo-pill (macOS recording pill)
                               |
            +------------------+------------------+
            |                                     |
            v                                     v
   [ Local Private STT ]                 [ Cloud Fast STT ]
    * faster-whisper (CTranslate2)        * Groq Whisper-Large-v3
    * whisper.cpp (Metal/CPU)             * ~250ms ultra-low latency
    * Parakeet (Apple Neural Engine)
            |                                     |
            +------------------+------------------+
                               v
                   [ Injector & Clipboard ]
                 * Native macOS Quartz Keystrokes
                 * Linux Wayland Portal / X11
```

---

## License

[MIT License](LICENSE). Free and open source.

The optional Parakeet engine uses Parakeet TDT 0.6b v3 by NVIDIA, [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), converted to Core ML by FluidInference, and FluidAudio, Apache 2.0. See [assets/parakeet/LICENSE](assets/parakeet/LICENSE).
