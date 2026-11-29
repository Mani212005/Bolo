//! Synthetic prompts with known labels, for `bolo library eval --synthetic` and the
//! tests. Every project, sentence and name here is invented; nothing comes from the
//! owner's history.
//!
//! The generator is deliberately not easy. Names are misheard or lowercased, a
//! quarter of the multi-project segments never name their project, some prompts are
//! pure pointers ("do the same for the other one"), only half of each project's
//! vocabulary appears in its registry description, and projects share words
//! ("dashboard", "export", "users"). The same seed always gives the same corpus.

use super::store::PromptRow;
use super::types::{Label, PromptId, Span};
use std::collections::HashMap;

struct Proj {
    name: &'static str,
    mode: &'static str,
    description: &'static str,
    /// How speech-to-text mishears the name.
    heard: &'static [&'static str],
    /// The first six are in `description`; the rest only appear in prompts.
    terms: [&'static str; 14],
}

const PROJECTS: &[Proj] = &[
    Proj {
        name: "Tidepool",
        mode: "active",
        description: "analytics dashboard for tide tables and harbor depth charts buoy",
        heard: &["Tide Pool", "Tidepoole", "Tied Pool"],
        terms: [
            "tide",
            "tables",
            "harbor",
            "depth",
            "charts",
            "buoy",
            "sounding",
            "forecast",
            "moorings",
            "swell",
            "lunar",
            "bathymetry",
            "gauge",
            "shoreline",
        ],
    },
    Proj {
        name: "Orchard",
        mode: "active",
        description: "grocery delivery app with produce baskets and checkout courier",
        heard: &["Orchid", "Orchards"],
        terms: [
            "grocery",
            "delivery",
            "produce",
            "baskets",
            "checkout",
            "courier",
            "substitutions",
            "pantry",
            "coupons",
            "driver",
            "freshness",
            "cart",
            "invoice",
            "warehouse",
        ],
    },
    Proj {
        name: "Lumen",
        mode: "active",
        description: "photo editing studio with filters exports and presets",
        heard: &["Lumin", "Loomen"],
        terms: [
            "photo",
            "editing",
            "filters",
            "exports",
            "presets",
            "studio",
            "exposure",
            "histogram",
            "layers",
            "crop",
            "retouch",
            "raw",
            "brushes",
            "gradient",
        ],
    },
    Proj {
        name: "Beacon Relay",
        mode: "active",
        description: "push notification relay for mobile devices tokens and payloads",
        heard: &["Beakon Relay", "Beacon Relays", "beacon relay"],
        terms: [
            "push",
            "relay",
            "mobile",
            "devices",
            "tokens",
            "payloads",
            "apns",
            "throttling",
            "receipts",
            "topics",
            "fanout",
            "retries",
            "queue",
            "handset",
        ],
    },
    Proj {
        name: "Quarry",
        mode: "active",
        description: "static site generator for documentation with markdown templates and sidebar",
        heard: &["Quarrie", "Quary"],
        terms: [
            "static",
            "generator",
            "documentation",
            "markdown",
            "templates",
            "sidebar",
            "frontmatter",
            "themes",
            "plugins",
            "routing",
            "anchors",
            "versioning",
            "indexing",
            "build",
        ],
    },
    Proj {
        name: "Compass Ledger",
        mode: "active",
        description: "personal budgeting ledger with category spending and transactions accounts",
        heard: &["Compass Ledge", "Compas Ledger"],
        terms: [
            "budgeting",
            "ledger",
            "category",
            "spending",
            "transactions",
            "accounts",
            "reconcile",
            "statements",
            "savings",
            "envelope",
            "recurring",
            "merchant",
            "balance",
            "forecasting",
        ],
    },
    Proj {
        name: "Meridian",
        mode: "active",
        description: "calendar scheduling assistant with timezone meetings and availability",
        heard: &["Meridien", "Meridian's"],
        terms: [
            "calendar",
            "scheduling",
            "timezone",
            "meetings",
            "availability",
            "assistant",
            "invites",
            "recurrence",
            "reminders",
            "attendees",
            "slots",
            "conflicts",
            "rooms",
            "agenda",
        ],
    },
    Proj {
        name: "Kiln",
        mode: "active",
        description: "pottery studio booking with classes payments and firing",
        heard: &["Kill", "Kilns"],
        terms: [
            "pottery",
            "booking",
            "classes",
            "payments",
            "firing",
            "studio",
            "glaze",
            "wheel",
            "instructors",
            "enrollment",
            "waitlist",
            "workshop",
            "clay",
            "kilns",
        ],
    },
    Proj {
        name: "Fathom",
        mode: "active",
        description: "podcast transcription and search tool with episodes speakers captions",
        heard: &["Fathum", "Fathoms"],
        terms: [
            "podcast",
            "transcription",
            "episodes",
            "speakers",
            "captions",
            "search",
            "diarization",
            "waveform",
            "chapters",
            "subtitles",
            "listeners",
            "audio",
            "snippets",
            "rss",
        ],
    },
    Proj {
        name: "Northwind Trader",
        mode: "active",
        description: "inventory and order management for small shops suppliers shipping",
        heard: &["North Wind Trader", "Northwind Traders", "Northwind"],
        terms: [
            "inventory",
            "orders",
            "management",
            "shops",
            "suppliers",
            "shipping",
            "barcodes",
            "restock",
            "invoices",
            "returns",
            "catalog",
            "pricing",
            "stockout",
            "pallet",
        ],
    },
    Proj {
        name: "Sundial",
        mode: "active",
        description: "habit tracker with streaks reminders goals and journal",
        heard: &["Sun Dial", "Sundale"],
        terms: [
            "habit",
            "tracker",
            "streaks",
            "reminders",
            "goals",
            "journal",
            "routines",
            "badges",
            "mood",
            "weekly",
            "morning",
            "cadence",
            "challenge",
            "streak",
        ],
    },
    Proj {
        name: "Halyard",
        mode: "active",
        description: "sailing logbook with route planning weather and anchorage",
        heard: &["Hallyard", "Halliard"],
        terms: [
            "sailing",
            "logbook",
            "route",
            "planning",
            "weather",
            "anchorage",
            "waypoints",
            "crew",
            "heading",
            "knots",
            "marina",
            "gps",
            "passage",
            "tides",
        ],
    },
];

const SHARED: &[&str] = &[
    "dashboard",
    "export",
    "users",
    "login",
    "notifications",
    "settings",
    "search",
    "reports",
    "schedule",
    "payments",
];

/// `{a}`, `{b}`, `{c}` are the project's own terms, `{s}` a word many projects share.
const PROJECT_FRAMES: &[&str] = &[
    "Add a {a} {b} option so people can {c} it directly from the {s} page.",
    "The {a} {b} is broken when the {c} changes, please fix it before the demo.",
    "Refactor the {a} code to handle {b} and {c} separately from the {s} logic.",
    "We need better {a} for the {b} screen, and the {s} should reflect it too.",
    "Write tests for the {a} {b} flow and the {c} edge case we talked about.",
    "Why does the {a} {b} take so long when there are many {c} in the list?",
    "Let's drop the {a} {b} instead of fixing the {c} one, it is not worth it.",
    "The {s} view should show the {a} {b} and let me filter by {c}.",
];

const GENERIC: &[&str] = &[
    "Make it faster and add some tests for that part as well.",
    "Can you also clean that up a bit before the next release goes out?",
    "Let's keep the old behaviour but fix the edge case we just saw.",
    "Double check the error handling there because it looks fragile to me.",
    "That looks wrong, please look at it again and tell me what you find.",
    "Go ahead and write the migration for it and run it locally first.",
];

const POINTER: &[&str] = &[
    "Do the same thing for the other one as well when you get a chance.",
    "That did not work, try again but keep the change much smaller this time.",
    "Yes go ahead with that and then let me know when it is done please.",
    "Can you explain why you chose that approach instead of the simpler one?",
];

/// The first four mention a cue the labeller knows; the rest it must learn from examples.
const GENERAL: &[&str] = &[
    "From now on always run the full test suite before you push anything to any project.",
    "Never ever commit secrets, that goes for every project and every agent you run.",
    "Going forward all agents should write a short summary when a task is finished.",
    "As a rule every task needs a rollback plan written down before it starts.",
    "Agents should leave the working branch clean and mention any follow up in the summary.",
    "Please keep your status updates short and put the blocker in the first line.",
    "When a result looks surprising say so plainly instead of smoothing it over.",
    "Prefer the boring solution that a new teammate could read without asking questions.",
];

const NOISE: &[&str] = &[
    "Tell him dinner is at eight tonight and I will bring dessert from the bakery.",
    "Remind me to call my mom about the birthday plans this weekend.",
    "Text her that the flight lands at noon and the hotel is booked.",
    "Happy birthday, hope the day is great and we should catch up soon.",
    "Pick up the parcel from the post office before it closes this afternoon.",
    "I think the plumber said Thursday morning but check with the neighbour first.",
    "Maybe we should repaint the hallway a lighter colour before the guests arrive.",
    "Book the table for six near the window if they still have one free.",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 10_000) as f64 / 10_000.0 < p
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

pub struct Synthetic {
    pub projects_md: String,
    pub routers: Vec<String>,
    pub rows: Vec<PromptRow>,
    /// The true label of every stretch of every prompt.
    pub truth: HashMap<PromptId, Vec<(Span, Label)>>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub multi: usize,
}

fn slug(p: &Proj) -> String {
    super::types::slugify(p.name)
}

fn mention(r: &mut Rng, p: &Proj) -> String {
    if r.chance(0.55) {
        p.name.to_string()
    } else if r.chance(0.55) {
        r.pick(p.heard).to_string()
    } else if r.chance(0.5) {
        p.name.to_lowercase()
    } else {
        p.name
            .split_whitespace()
            .next()
            .unwrap_or(p.name)
            .to_string()
    }
}

fn project_sentence(r: &mut Rng, p: &Proj, name_it: bool) -> String {
    let frame = *r.pick(PROJECT_FRAMES);
    let mut terms: Vec<&str> = Vec::new();
    while terms.len() < 3 {
        let t = p.terms[r.below(14)];
        if !terms.contains(&t) {
            terms.push(t);
        }
    }
    let shared = *r.pick(SHARED);
    let mut s = frame
        .replace("{a}", terms[0])
        .replace("{b}", terms[1])
        .replace("{c}", terms[2])
        .replace("{s}", shared);
    if name_it {
        let name = mention(r, p);
        s = match r.below(3) {
            0 => format!("In {name}, {}{}", s[..1].to_lowercase(), &s[1..]),
            1 => format!(
                "For {name} specifically: {}{}",
                s[..1].to_lowercase(),
                &s[1..]
            ),
            _ => format!("{s} This is for {name}."),
        };
    }
    s
}

/// `n` prompts over several weeks, with ground truth.
pub fn generate(seed: u64, n: usize) -> Synthetic {
    let mut r = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
    let mut projects_md = String::from("# Projects\n");
    for p in PROJECTS {
        projects_md.push_str(&format!(
            "- {} [{}] - {} (added 2026-07-01)\n",
            p.name, p.mode, p.description
        ));
    }
    projects_md
        .push_str("- Dispatcher [infra] - routes dictated tasks to agents (added 2026-07-01)\n");
    let mut rows = Vec::new();
    let mut truth = HashMap::new();
    let mut multi = 0;
    let mut ts: u64 = 1_785_000_000;
    let mut session_focus = r.below(PROJECTS.len());
    let mut last_label: Option<(Label, u64)> = None;
    for i in 0..n {
        // time: mostly within a session, sometimes a break of hours
        if i == 0 || r.chance(0.12) {
            ts += 3600 * (1 + r.below(10) as u64) + r.below(600) as u64;
            session_focus = r.below(PROJECTS.len());
        } else {
            ts += 120 + r.below(780) as u64;
        }
        let mut sentences: Vec<(String, Label)> = Vec::new();
        let kind = r.below(100);
        let focus_project = |r: &mut Rng, session_focus: usize| {
            if r.chance(0.7) {
                session_focus
            } else {
                r.below(PROJECTS.len())
            }
        };
        if kind < 45 {
            let pi = focus_project(&mut r, session_focus);
            let p = &PROJECTS[pi];
            let label = Label::Project(slug(p));
            let named_first = r.chance(0.55);
            for k in 0..(2 + r.below(4)) {
                if k > 0 && r.chance(0.2) {
                    sentences.push((r.pick(GENERIC).to_string(), label.clone()));
                } else {
                    let name_it = k == 0 && named_first;
                    sentences.push((project_sentence(&mut r, p, name_it), label.clone()));
                }
            }
        } else if kind < 70 {
            multi += 1;
            let a = focus_project(&mut r, session_focus);
            let mut b = r.below(PROJECTS.len());
            while b == a {
                b = r.below(PROJECTS.len());
            }
            let mut order = vec![a, b];
            if r.chance(0.3) {
                let mut c = r.below(PROJECTS.len());
                while c == a || c == b {
                    c = r.below(PROJECTS.len());
                }
                order.push(c);
            }
            for (k, pi) in order.into_iter().enumerate() {
                let p = &PROJECTS[pi];
                let label = Label::Project(slug(p));
                let named = r.chance(0.72);
                for j in 0..(1 + r.below(3)) {
                    let mut s = project_sentence(&mut r, p, j == 0 && named);
                    if j == 0 && k > 0 && r.chance(0.5) {
                        s = format!(
                            "{} {s}",
                            r.pick(&["Separately,", "Also,", "Now,", "Next up:"])
                        );
                    }
                    sentences.push((s, label.clone()));
                }
            }
        } else if kind < 82 {
            // pointer: continues whatever the previous prompt ended on, if recent
            let (label, count) = match &last_label {
                Some((l @ Label::Project(_), t)) if ts - *t < 1200 => (l.clone(), 1 + r.below(2)),
                _ => {
                    let pi = session_focus;
                    sentences.push((
                        project_sentence(&mut r, &PROJECTS[pi], true),
                        Label::Project(slug(&PROJECTS[pi])),
                    ));
                    (Label::Project(slug(&PROJECTS[pi])), 1)
                }
            };
            for _ in 0..count {
                sentences.push((r.pick(POINTER).to_string(), label.clone()));
            }
        } else if kind < 90 {
            for _ in 0..(1 + r.below(2)) {
                sentences.push((r.pick(GENERAL).to_string(), Label::General));
            }
        } else if kind < 95 {
            for _ in 0..(1 + r.below(2)) {
                sentences.push((r.pick(NOISE).to_string(), Label::Noise));
            }
        } else {
            let pi = focus_project(&mut r, session_focus);
            let p = &PROJECTS[pi];
            for _ in 0..(2 + r.below(2)) {
                sentences.push((project_sentence(&mut r, p, false), Label::Project(slug(p))));
            }
        }
        // build the text and the ground-truth spans
        let mut text = String::new();
        let mut spans: Vec<(Span, Label)> = Vec::new();
        for (s, label) in &sentences {
            if !text.is_empty() {
                text.push(' ');
            }
            let start = text.len();
            text.push_str(s);
            let end = text.len();
            match spans.last_mut() {
                Some((sp, l)) if l == label => *sp = Span::new(sp.start as usize, end),
                _ => spans.push((Span::new(start, end), label.clone())),
            }
        }
        if let Some((_, l)) = spans.last() {
            last_label = Some((l.clone(), ts));
        }
        let id = PromptId::derive("synthetic", ts, &text);
        truth.insert(id, spans);
        rows.push(PromptRow {
            rowid: i as i64 + 1,
            id,
            source: "synthetic".to_string(),
            ts,
            kind: "dictation".to_string(),
            text,
            duration_s: Some(20.0),
            image_count: 0,
            redacted: false,
        });
    }
    Synthetic {
        projects_md,
        routers: vec!["dispatcher".to_string()],
        rows,
        truth,
        multi,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_seed_gives_the_same_corpus_and_truth_covers_every_prompt() {
        let a = generate(7, 120);
        let b = generate(7, 120);
        assert_eq!(
            a.rows.iter().map(|r| &r.text).collect::<Vec<_>>(),
            b.rows.iter().map(|r| &r.text).collect::<Vec<_>>()
        );
        assert_ne!(generate(8, 120).rows[0].text, a.rows[0].text);
        for row in &a.rows {
            let spans = &a.truth[&row.id];
            assert_eq!(spans.first().unwrap().0.start, 0);
            assert_eq!(spans.last().unwrap().0.end as usize, row.text.len());
            for w in spans.windows(2) {
                assert!(
                    w[0].1 != w[1].1,
                    "adjacent truth spans merge when the label repeats"
                );
            }
        }
        assert!(a.multi > 10);
        assert!(a.projects_md.contains("Dispatcher"));
    }

    #[test]
    fn nothing_in_the_fixture_looks_like_private_data() {
        let s = generate(1, 400);
        let all: String = s
            .rows
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        for needle in ["@", "http", "password", "/Users/"] {
            assert!(!all.contains(needle), "{needle}");
        }
    }
}
