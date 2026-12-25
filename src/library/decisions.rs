//! Cue-phrase decisions and their verbatim evidence.

use super::engine::Engine;
use super::label::PromptData;
use super::text::{content_terms, singular, tokenize};
use super::types::{PromptId, Span};
use regex::{Match, Regex};
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::LazyLock;

static CUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(let['’]s|instead of|don['’]t|never|always|switch to|remove|drop|keep|scratch|from now on|actually|revert|roll back|go back to|we will|we chose|we decided|no longer)\b").unwrap()
});
/// What stands before a word that gives an instruction. After anything else ("I don't
/// think", "it always fails", "the button to remove") the same word only tells.
static BEFORE_ORDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[,;:.!–-]\s*|\b(?:and|but|so|then|please|also|just|now|must|should|i['’]d|we['’]d|(?:you|we) can|(?:can|could|would) (?:you|we)|(?:want|need|like|love|decided|chose|going|have|you|better|best) to)\s+)$").unwrap()
});
static DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:should|must|want|need|use|make|let['’]s|please|put|store|switch|change|replace|show|send|have|add|move|set|could|can|give|keep|write|call|do|go|sort|start|try|open|save|take)\b").unwrap()
});
/// "Can you remove it?" asks for something to be done; other questions decide nothing.
static REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:can|could|would) (?:you|we) (?:please |also |just )*(?:remove|drop|keep|switch to|revert|roll back|go back to)\b").unwrap()
});
/// "Let's see" and "don't worry" decide nothing.
static IDLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:in mind|going|track|an eye|me|see|continue|talk|discuss|do (?:it|this|that)|wait|check|look|move on|say|hope|think|begin|proceed|figure|test|run|go(?: ahead| on)?\s*(?:[,.!]|$)|worry|know|forget|care|mind|understand|you|we|they|i)\b").unwrap()
});
/// Words that open a correction. They count only when an instruction follows, so
/// "keep it simple, no ads" is not one.
static CORRECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[,;:.!-]\s*)(?:(?:oh|wait|hold on|sorry|no|nope|i mean|actually|scratch that|never ?mind|forget (?:that|it))\b[\s,;:.!-]*)+").unwrap()
});
static RETRACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:never ?mind|(?:scratch|forget) (?:that|it)(?: one)?)\s*(?:[,;.!]|$)")
        .unwrap()
});
static ORDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:let['’]s|don['’]t|not|never|always|switch to|remove|drop|keep|leave|use|add|from now on|revert|roll back|go back to|we will|no longer)\b").unwrap()
});
/// Cues that only introduce the instruction.
static LEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:let['’]s|actually|we will|we chose|we decided)$").unwrap()
});
static BECAUSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:because|so that|so)\s+").unwrap());
/// "so" gives a reason only in "so members can find their boat".
static ABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:\w+\s+){1,3}(?:can|could|know|don['’]t|doesn['’]t|won['’]t|never)\b")
        .unwrap()
});
static INSTEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\binstead of\s+").unwrap());

#[derive(Serialize, Clone, Debug)]
pub struct Quote {
    pub prompt: PromptId,
    pub ts: u64,
    #[serde(flatten)]
    pub span: Span,
    pub text: String,
}

impl Quote {
    pub fn new(p: &PromptData, span: Span) -> Option<Self> {
        let raw = span.slice(&p.row.text);
        let text = raw.trim();
        let start = span.start as usize + raw.len() - raw.trim_start().len();
        let span = Span::within(&p.row.text, start, start + text.len())?;
        Some(Self {
            prompt: p.row.id,
            ts: p.row.ts,
            span,
            text: text.to_owned(),
        })
    }
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Add,
    Change,
    /// Told to stay, or a removal taken back.
    Keep,
    Remove,
    Constraint,
    Reverse,
    Answer,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Add => "Added",
            Kind::Change => "Changed",
            Kind::Keep => "Kept",
            Kind::Remove => "Removed",
            Kind::Constraint => "Constraint",
            Kind::Reverse => "Reversed",
            Kind::Answer => "Recorded answer",
        }
    }
}

#[derive(Serialize, Clone, Debug)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Reason {
    Stated(Quote),
    Owner(String),
    Unstated,
}

#[derive(Serialize, Clone, Debug)]
pub struct Decision {
    pub id: PromptId,
    pub ts: Option<u64>,
    pub text: String,
    pub kind: Kind,
    pub evidence: Option<Quote>,
    pub over: Option<Quote>,
    pub reason: Reason,
    /// The next sentence, when no reason was found: it often holds one.
    pub followed_by: Option<Quote>,
    pub note: Option<String>,
    pub supersedes: Option<PromptId>,
}

impl Decision {
    /// Brings back something an earlier decision removed.
    pub fn restores(&self) -> bool {
        matches!(self.kind, Kind::Add | Kind::Keep) && self.supersedes.is_some()
    }
}

fn clause(p: &PromptData, evidence: &Quote, start: usize, end: usize) -> Option<Quote> {
    let start = evidence.span.start as usize + start;
    let end = evidence.span.start as usize + end;
    let span = Span::within(&p.row.text, start, end)?;
    (evidence.span.overlap(&span) == span.len()).then_some(())?;
    Quote::new(p, span)
}

/// The instruction that counts in a unit, from its first word on. A speaker who
/// corrects themselves ("remove X, no, keep X") means the last one.
struct Command<'a> {
    first_cue: Match<'a>,
    word: String,
    end: usize,
}

fn rationale(text: &str, from: usize) -> Option<Match<'_>> {
    BECAUSE.find_iter(text).find(|m| {
        m.start() >= from
            && (!m.as_str().trim_end().eq_ignore_ascii_case("so")
                || ABLE.is_match(&text[m.end()..]))
    })
}

fn instructs(text: &str, cue: &Match) -> bool {
    let (before, after) = (&text[..cue.start()], &text[cue.end()..]);
    let next = || after.split_whitespace().next().unwrap_or("");
    let last = || before.split_whitespace().last().unwrap_or("");
    match lower(cue.as_str()).as_str() {
        "we chose" | "we decided" | "from now on" => true,
        "let's" => !IDLE.is_match(after),
        "instead of" => DIRECTIVE.is_match(before),
        "we will" => ORDER.is_match(after.trim_start()),
        "no longer" => ["should", "must", "will", "to"].contains(&lower(last()).as_str()),
        "actually" => BEFORE_ORDER.is_match(before) && DIRECTIVE.is_match(after),
        "don't" if ["i", "we"].contains(&lower(last()).as_str()) => {
            ["want", "need"].contains(&lower(next()).as_str())
        }
        "drop" if after.trim_start_matches([' ', '-']).starts_with("down") => false,
        "remove" | "drop" if lower(before).ends_with("drag and ") => false,
        _ => BEFORE_ORDER.is_match(before) && !IDLE.is_match(after),
    }
}

/// Whether a sentence takes back the one before it ("No, wait, ...").
pub fn opens_with_correction(text: &str) -> bool {
    CORRECTION.find(text).is_some_and(|m| {
        let punctuated = m
            .as_str()
            .trim_end()
            .ends_with([',', '.', ';', ':', '!', '-']);
        m.start() == 0
            && (punctuated || ORDER.is_match(&text[m.end()..]) || RETRACTION.is_match(text))
    })
}

fn lower(text: &str) -> String {
    text.to_ascii_lowercase().replace('’', "'")
}

fn command(text: &str) -> Option<Command<'_>> {
    let corrected = CORRECTION
        .find_iter(text)
        .filter_map(|m| ORDER.find(&text[m.end()..]).map(|o| (m.end(), o)))
        .last();
    if RETRACTION.is_match(&text[corrected.map_or(0, |(at, _)| at)..]) {
        return None;
    }
    let first_cue = CUE
        .find_iter(text)
        .find(|m| instructs(text, m))
        .or(corrected.map(|(_, order)| order))?;
    let (mut word, mut end) = match corrected {
        Some((at, order)) => (order.as_str(), at + order.end()),
        None => (first_cue.as_str(), first_cue.end()),
    };
    while LEAD.is_match(word) {
        let rest = text[end..].trim_start_matches([' ', ',', ':']);
        let Some(order) = ORDER.find(rest) else { break };
        word = order.as_str();
        end = text.len() - rest.len() + order.end();
    }
    Some(Command {
        first_cue,
        word: lower(word),
        end,
    })
}

fn kind_of(word: &str, object: &str, replaces: bool) -> Kind {
    match word {
        "revert" | "roll back" | "go back to" => Kind::Reverse,
        "remove" | "drop" | "scratch" | "no longer" => Kind::Remove,
        "keep" | "leave" => Kind::Keep,
        "don't" | "not" => {
            let mut words = object.split_whitespace().skip_while(|w| *w == "to");
            match words.next().unwrap_or("").to_ascii_lowercase().as_str() {
                "use" | "keep" | "need" => Kind::Remove,
                "remove" | "drop" | "delete" => Kind::Keep,
                _ => Kind::Constraint,
            }
        }
        "never" | "always" | "from now on" => Kind::Constraint,
        "switch to" | "actually" => Kind::Change,
        _ if replaces => Kind::Change,
        _ => Kind::Add,
    }
}

fn from_unit(p: &PromptData, span: Span) -> Option<Decision> {
    let evidence = Quote::new(p, span)?;
    let text = &evidence.text;
    if text.starts_with(['`', '>', '"', '“']) || (text.ends_with('?') && !REQUEST.is_match(text))
    {
        return None;
    }
    let Command {
        first_cue,
        word,
        end: object,
    } = command(text)?;
    let rationale = rationale(text, object);
    let reason = rationale
        .and_then(|r| clause(p, &evidence, r.end(), text.len()))
        .filter(|q| !content_terms(&q.text).is_empty())
        .map_or(Reason::Unstated, Reason::Stated);
    let end = rationale.map_or(text.len(), |m| m.start());
    let over = INSTEAD
        .find(&text[..end])
        .and_then(|m| clause(p, &evidence, m.end(), end));
    let kind = kind_of(&word, &text[object..], over.is_some());
    let id = PromptId::derive_with_row_id(
        "bolo-decision",
        Some(&p.row.id.hex()),
        evidence.span.start as u64 + first_cue.start() as u64,
        first_cue.as_str(),
    );
    Some(Decision {
        id,
        ts: Some(p.row.ts),
        text: evidence.text.clone(),
        kind,
        evidence: Some(evidence),
        reason,
        over,
        followed_by: None,
        note: None,
        supersedes: None,
    })
}

/// The decisions in consecutive units of one prompt. A unit that opens by correcting
/// the one before it ("No, keep it.", "Scratch that.") replaces that decision.
pub fn from_units(p: &PromptData, spans: &[Span]) -> Vec<Decision> {
    let mut decisions: Vec<Decision> = Vec::new();
    let mut before: Option<Span> = None;
    for span in spans {
        let text = span.slice(&p.row.text).trim();
        let corrects = opens_with_correction(text);
        let mut decision = from_unit(p, *span);
        let corrected = before
            .zip(decisions.last())
            .filter(|_| corrects)
            .filter(|(at, d)| d.evidence.as_ref().is_some_and(|q| q.span.end >= at.end))
            .is_some_and(|(_, previous)| match &decision {
                Some(d) => {
                    let (old, new) = (subject(&previous.text), subject(&d.text));
                    old.is_empty() || new.is_empty() || !old.is_disjoint(&new)
                }
                None => RETRACTION.is_match(text),
            });
        if corrected {
            decisions.pop();
        }
        match (&mut decision, before) {
            (Some(d), Some(at)) if corrects => {
                let whole = Span::new(at.start as usize, span.end as usize);
                if let Some(q) = Quote::new(p, whole) {
                    d.text.clone_from(&q.text);
                    d.evidence = Some(q);
                }
            }
            (None, Some(at)) if !corrected => {
                let previous = decisions.last_mut().filter(|d| {
                    matches!(d.reason, Reason::Unstated)
                        && d.evidence.as_ref().is_some_and(|q| q.span.end == at.end)
                });
                if let Some(d) = previous {
                    d.followed_by = Quote::new(p, *span);
                }
            }
            _ => {}
        }
        before = Some(*span);
        decisions.extend(decision);
    }
    decisions
}

impl Engine {
    pub fn decisions(&self, project: &str) -> Vec<Decision> {
        let mut decisions = self.raw_decisions(Some(project));
        decisions.retain_mut(|d| {
            if self.owner.dismissed_decisions.contains(&d.id) {
                return false;
            }
            d.note = self.owner.decision_notes.get(&d.id).cloned();
            if matches!(d.reason, Reason::Unstated) {
                if let Some(note) = &d.note {
                    d.reason = Reason::Owner(note.clone());
                }
            }
            true
        });
        decisions.sort_by_key(|d| d.ts);
        link_reversals(&mut decisions, &self.project_words(project));
        decisions
    }

    /// The project's own name in any spelling: it says nothing about a prompt in it.
    pub fn project_words(&self, project: &str) -> BTreeSet<String> {
        let registry = self.registry();
        registry
            .projects
            .iter()
            .filter(|p| p.id == project)
            .flat_map(|p| std::iter::once(&p.name).chain(&p.extra_aliases))
            .flat_map(|name| tokenize(name))
            .map(|t| singular(&t.lower))
            .collect()
    }

    pub fn has_decision(&self, id: PromptId) -> bool {
        self.raw_decisions(None).iter().any(|d| d.id == id)
    }

    fn raw_decisions(&self, project: Option<&str>) -> Vec<Decision> {
        let mut decisions = Vec::new();
        for (pi, seg) in self.all_segments() {
            if seg
                .label
                .project()
                .is_none_or(|p| project.is_some_and(|selected| selected != p))
            {
                continue;
            }
            let p = &self.corpus.prompts[pi];
            decisions.extend(from_units(p, &p.spans[seg.unit_range.0..=seg.unit_range.1]));
        }
        for (id, task) in &self.corpus.firstmate.tasks {
            if !task.answers.is_empty()
                && self
                    .corpus
                    .firstmate
                    .project(self.registry(), id)
                    .is_some_and(|i| {
                        project.is_none_or(|selected| self.registry().projects[i].id == selected)
                    })
            {
                decisions.extend(task.answers.iter().map(|answer| Decision {
                    id: answer.id,
                    ts: answer.ts,
                    text: answer.text.clone(),
                    kind: Kind::Answer,
                    evidence: None,
                    over: None,
                    reason: Reason::Unstated,
                    followed_by: None,
                    note: None,
                    supersedes: None,
                }));
            }
        }
        decisions
    }
}

/// What a decision is about: its content words without the instruction itself.
fn subject(text: &str) -> BTreeSet<String> {
    let statement = rationale(text, 0).map_or(text, |m| &text[..m.start()]);
    content_terms(statement)
        .into_iter()
        .filter(|word| {
            !matches!(
                word.as_str(),
                "actually"
                    | "always"
                    | "never"
                    | "remove"
                    | "revert"
                    | "drop"
                    | "keep"
                    | "leave"
                    | "switch"
                    | "instead"
                    | "back"
                    | "dont"
                    | "let"
                    | "use"
                    | "wait"
                    | "sorry"
            )
        })
        .collect()
}

fn link_reversals(decisions: &mut [Decision], project_words: &BTreeSet<String>) {
    let mut previous: Vec<(PromptId, Kind, BTreeSet<String>)> = Vec::new();
    for decision in decisions {
        if decision.kind == Kind::Answer {
            continue;
        }
        let subject: BTreeSet<_> = subject(&decision.text)
            .iter()
            .map(|word| singular(word))
            .filter(|word| !project_words.contains(word))
            .collect();
        let replaced = match decision.kind {
            Kind::Change | Kind::Reverse | Kind::Remove => {
                previous.iter().rev().find(|(_, _, old)| {
                    let shared = old.intersection(&subject).count();
                    shared >= 2 && shared * 2 >= old.len().min(subject.len())
                })
            }
            Kind::Add | Kind::Keep | Kind::Constraint => {
                previous.iter().rev().find(|(_, kind, old)| {
                    *kind == Kind::Remove && old.intersection(&subject).count() >= 2
                })
            }
            Kind::Answer => None,
        };
        decision.supersedes = replaced.map(|(id, _, _)| *id);
        previous.push((decision.id, decision.kind, subject));
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::PromptRow;
    use super::super::text::split_units;
    use super::*;

    fn prompt(text: &str) -> PromptData {
        PromptData {
            row: PromptRow {
                rowid: 1,
                id: PromptId::derive("test", 5, text),
                source: "test".into(),
                ts: 5,
                kind: "dictation".into(),
                text: text.into(),
                duration_s: None,
                image_count: 0,
                redacted: false,
            },
            spans: split_units(text, &|_| false),
            feats: Vec::new(),
            emb: Vec::new(),
        }
    }

    fn kinds(text: &str) -> Vec<Kind> {
        let p = prompt(text);
        from_units(&p, &p.spans)
            .into_iter()
            .map(|d| d.kind)
            .collect()
    }

    #[test]
    fn the_last_word_of_a_chained_instruction_counts() {
        for (text, kind) in [
            ("Actually, don't use Redis for the cache.", Kind::Remove),
            ("Let's drop the weekly digest email.", Kind::Remove),
            (
                "Remove the export button, no, keep the export button.",
                Kind::Keep,
            ),
            (
                "Remove the export button. No, keep the export button.",
                Kind::Keep,
            ),
            (
                "Remove the export button, wait, don't remove the export button.",
                Kind::Keep,
            ),
            (
                "Drop the sidebar, actually no, let's keep the sidebar.",
                Kind::Keep,
            ),
            ("Keep the sidebar, no, remove the sidebar.", Kind::Remove),
            ("Don't remove the export button.", Kind::Keep),
            (
                "Let's keep the sidebar, sorry, drop the sidebar for now.",
                Kind::Remove,
            ),
        ] {
            assert_eq!(kinds(text), [kind], "{text}");
        }
        assert_eq!(kinds("Remove the export button, no, scratch that."), []);
        assert_eq!(
            kinds("Remove the export button. Never mind, scratch that one."),
            []
        );
        assert_eq!(
            kinds("Remove the export button. Actually, always sort the ledger by date."),
            [Kind::Remove, Kind::Constraint],
            "two separate decisions both stand"
        );
    }

    #[test]
    fn only_instructions_are_decisions() {
        for text in [
            "I don't think the calendar is good.",
            "The page scrolls instead of selecting the hours.",
            "It no longer works on my phone.",
            "The drag and drop is broken on Android.",
            "He never got the reminder email.",
            "Never mind the login colours, that's fine.",
            "Let's see what happens tomorrow.",
            "When I go back to the page it is empty.",
            "The button to remove a boat is missing.",
            "We will need real queries later.",
            "Keep in mind that the club is small.",
            "Why did you remove the export button?",
        ] {
            assert_eq!(kinds(text), [], "{text}");
        }
        for (text, kind) in [
            ("Harbor Log: never show the boat's owner.", Kind::Constraint),
            ("The page should no longer show the owner.", Kind::Remove),
            ("I want you to remove the export button.", Kind::Remove),
            ("Make it blue instead of green.", Kind::Change),
            ("Can you please remove the export button?", Kind::Remove),
            ("Keep the prices as they are.", Kind::Keep),
            ("I don't want a login on the first page.", Kind::Constraint),
            (
                "We decided not to charge clubs this year.",
                Kind::Constraint,
            ),
        ] {
            assert_eq!(kinds(text), [kind], "{text}");
        }
    }

    #[test]
    fn a_correction_is_quoted_with_what_it_corrects_and_a_follow_up_sentence_is_kept() {
        let p = prompt("Make the export CSV. No, wait, use Excel for the export. The treasurer double clicks it.");
        let d = from_units(&p, &p.spans);
        assert_eq!(d.len(), 1);
        assert_eq!(
            d[0].text,
            "Make the export CSV. No, wait, use Excel for the export."
        );
        let next = d[0].followed_by.as_ref().unwrap();
        assert_eq!(next.text, "The treasurer double clicks it.");
    }

    #[test]
    fn a_reason_can_follow_so() {
        let p = prompt("Let's sort the boats by name, so members can find their boat.");
        let d = from_units(&p, &p.spans).remove(0);
        assert!(matches!(d.reason, Reason::Stated(q) if q.text == "members can find their boat."));
    }

    #[test]
    fn stated_reason_is_an_exact_utf8_span_of_the_original_prompt() {
        let text =
            "  Préface. Let's switch to PDFs instead of PNGs because café printers need them.  ";
        let p = prompt(text);
        let span = Span::new(0, text.len());
        let d = from_unit(&p, span).unwrap();
        let Reason::Stated(reason) = d.reason else {
            panic!("missing stated reason")
        };
        assert_eq!(reason.text, "café printers need them.");
        assert_eq!(reason.span.slice(text), reason.text);
        assert_eq!(d.over.unwrap().text, "PNGs");
        assert!(clause(&p, d.evidence.as_ref().unwrap(), 0, text.len() + 1).is_none());
        assert!(clause(&p, d.evidence.as_ref().unwrap(), 3, 4).is_none());
    }
}
