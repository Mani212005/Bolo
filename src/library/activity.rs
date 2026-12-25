//! Sessions, weekly time proxies and prompting trends.

use super::decisions::{from_units, Quote, Reason};
use super::engine::{civil_from_days, local_day, Engine, DAY};
use super::types::Label;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

pub const ATTENTION_CAP: u64 = 30 * 60;

#[derive(Serialize, Default, Clone, Copy, Debug)]
pub struct Time {
    pub speech_seconds: f64,
    pub attention_minutes: f64,
}

#[derive(Serialize, Default, Debug)]
pub struct Session {
    pub start_ts: u64,
    pub end_ts: u64,
    pub prompts: usize,
    pub activity: BTreeMap<String, Time>,
    pub first_prompt: Option<Quote>,
}

#[derive(Serialize, Default, Debug)]
pub struct Week {
    pub start: String,
    pub activity: BTreeMap<String, Time>,
    pub prompts: usize,
    pub median_words: f64,
    pub multi_project: usize,
    pub named_project: usize,
    pub decisions: usize,
    pub stated_reasons: usize,
    pub corrections: usize,
}

#[derive(Serialize)]
pub struct Insight {
    pub title: &'static str,
    pub detail: String,
    pub suggestion: &'static str,
    pub evidence: Vec<Quote>,
}

#[derive(Serialize)]
pub struct Priority {
    pub project: String,
    pub source: &'static str,
}

#[derive(Serialize)]
pub struct Direction {
    pub weeks: Vec<Week>,
    pub sessions: Vec<Session>,
    pub insights: Vec<Insight>,
    pub priorities: Vec<Priority>,
}

pub fn is_correction(s: &str) -> bool {
    let lower = s.trim_start().to_lowercase();
    [
        "no, i meant",
        "no i meant",
        "that's not what i asked",
        "that’s not what i asked",
        "revert ",
        "why did you ",
        "i asked for ",
        "try again ",
    ]
    .iter()
    .any(|cue| lower.starts_with(cue))
}

fn week_of(ts: u64) -> i64 {
    let day = local_day(ts) as i64;
    day - (day + 3).rem_euclid(7)
}

fn add_time(bucket: &mut BTreeMap<String, Time>, key: String, share: f64, speech: f64, gap: u64) {
    let time = bucket.entry(key).or_default();
    time.speech_seconds += speech * share;
    time.attention_minutes += gap as f64 * share / 60.0;
}

fn mean_shares(weeks: &[Week], field: impl Fn(&Time) -> f64) -> BTreeMap<String, f64> {
    let mut shares = BTreeMap::new();
    for week in weeks {
        for (project, time) in &week.activity {
            *shares.entry(project.clone()).or_default() += field(time);
        }
    }
    let total = shares.values().sum::<f64>();
    if total <= 0.0 {
        return BTreeMap::new();
    }
    for value in shares.values_mut() {
        *value /= total;
    }
    shares
}

impl Engine {
    pub fn direction(&self, now: u64, session_gap: u64) -> Direction {
        let mut weeks = BTreeMap::<i64, (Week, Vec<u32>)>::new();
        let mut sessions: Vec<Session> = Vec::new();
        let mut last_project = BTreeMap::<&str, (u64, Quote)>::new();
        let mut ambiguous = Vec::new();
        let mut unnamed = Vec::new();
        let mut corrections = Vec::new();
        let current_week = week_of(now);
        let previous_weeks = current_week - 11 * 7;
        for (pi, p) in self.corpus.prompts.iter().enumerate() {
            let ts = p.row.ts;
            let segments = &self.labelled.segs[pi];
            let project_labels: BTreeSet<_> =
                segments.iter().filter_map(|s| s.label.project()).collect();
            let words = p.feats.iter().map(|f| f.words).sum();
            if sessions
                .last()
                .is_none_or(|s| ts.saturating_sub(s.end_ts) > session_gap)
            {
                let first = p.spans.first().and_then(|span| Quote::new(p, *span));
                if let Some(q) = first
                    .as_ref()
                    .filter(|_| week_of(ts) >= current_week && p.feats[0].alias.is_empty())
                {
                    let text = q.text.trim_end_matches(['.', '?', '!']).to_lowercase();
                    if [
                        "do that",
                        "do it",
                        "the other one",
                        "fix that",
                        "same thing",
                        "do the other one",
                    ]
                    .contains(&text.as_str())
                    {
                        ambiguous.push(q.clone());
                    }
                }
                sessions.push(Session {
                    start_ts: ts,
                    end_ts: ts,
                    first_prompt: first,
                    ..Session::default()
                });
            }
            let session = sessions.last_mut().expect("session for this prompt");
            session.end_ts = ts;
            session.prompts += 1;

            let (week, lengths) = weeks.entry(week_of(ts)).or_default();
            week.prompts += 1;
            lengths.push(words);
            week.multi_project += usize::from(project_labels.len() > 1);
            let mut named = false;
            let mut corrected = false;
            let mut prior_project = None;

            let gap = self.corpus.prompts.get(pi + 1).map_or(0, |next| {
                let gap = next.row.ts.saturating_sub(ts);
                if gap <= session_gap {
                    gap.min(ATTENTION_CAP)
                } else {
                    0
                }
            });
            let counted: usize = segments
                .iter()
                .map(|s| s.span.slice(&p.row.text).chars().count())
                .sum();
            let speech = p
                .row
                .duration_s
                .filter(|d| d.is_finite() && *d >= 0.0)
                .unwrap_or(0.0);
            for seg in segments {
                if counted > 0 {
                    let share = seg.span.slice(&p.row.text).chars().count() as f64 / counted as f64;
                    let label = seg.label.to_wire();
                    add_time(&mut session.activity, label.clone(), share, speech, gap);
                    add_time(&mut week.activity, label, share, speech, gap);
                }
                let Some(project) = seg.label.project() else {
                    continue;
                };
                let project_index = self.registry().index_of(project);
                let named_here = (seg.unit_range.0..=seg.unit_range.1).any(|ui| {
                    p.feats[ui]
                        .alias
                        .iter()
                        .any(|(ri, _, _)| Some(*ri) == project_index)
                });
                named |= named_here;
                if week_of(ts) >= current_week
                    && prior_project.is_some_and(|prev| prev != project)
                    && !named_here
                {
                    if let Some(q) = Quote::new(p, seg.span) {
                        unnamed.push(q);
                    }
                }
                prior_project = Some(project);
                let units = &p.spans[seg.unit_range.0..=seg.unit_range.1];
                for decision in from_units(p, units)
                    .iter()
                    .filter(|d| !self.owner.dismissed_decisions.contains(&d.id))
                {
                    week.decisions += 1;
                    week.stated_reasons +=
                        usize::from(matches!(decision.reason, Reason::Stated(_)));
                }
                if let Some(q) = Quote::new(p, seg.span) {
                    if let Some((before, original)) = last_project
                        .get(project)
                        .filter(|(before, _)| ts.saturating_sub(*before) <= 3 * 3600)
                    {
                        if ts > *before && is_correction(&q.text) {
                            corrected = true;
                            if week_of(ts) >= current_week {
                                corrections.push([original.clone(), q.clone()]);
                            }
                        }
                    }
                    last_project.insert(project, (ts, q));
                }
            }
            week.named_project += usize::from(named);
            week.corrections += usize::from(corrected);
        }

        let weeks: Vec<_> = (previous_weeks..=current_week)
            .step_by(7)
            .map(|day| {
                let (mut week, mut lengths) = weeks.remove(&day).unwrap_or_default();
                let (y, m, d) = civil_from_days(day);
                week.start = format!("{y:04}-{m:02}-{d:02}");
                lengths.sort_unstable();
                let mid = lengths.len() / 2;
                if let Some(&right) = lengths.get(mid) {
                    let left = lengths[(lengths.len() - 1) / 2];
                    week.median_words = (f64::from(left) + f64::from(right)) / 2.0;
                }
                week
            })
            .collect();

        let mut insights = Vec::new();
        if ambiguous.len() >= 2 {
            insights.push(Insight {
                title: "Ambiguous session openers",
                detail: format!(
                    "{} sessions opened with a pointer this week.",
                    ambiguous.len()
                ),
                suggestion: "Name the project and the change in your first prompt.",
                evidence: ambiguous.into_iter().take(2).collect(),
            });
        }
        if unnamed.len() >= 2 {
            insights.push(Insight {
                title: "Unnamed project switches",
                detail: format!(
                    "{} switches did not name the next project this week.",
                    unnamed.len()
                ),
                suggestion: "Say the project name when switching topics.",
                evidence: unnamed.into_iter().take(2).collect(),
            });
        }
        if !corrections.is_empty() {
            insights.push(Insight {
                title: "Follow-up corrections",
                detail: format!(
                    "{} same-project follow-up corrections this week.",
                    corrections.len()
                ),
                suggestion:
                    "Compare the request with the correction for details to state up front.",
                evidence: Vec::from(corrections.remove(0)),
            });
        }
        let priorities = self.firstmate_priorities();
        let current = mean_shares(&weeks[11..], |t| t.attention_minutes);
        let earlier = mean_shares(&weeks[7..11], |t| t.attention_minutes);
        if !current.is_empty() && !earlier.is_empty() {
            let mut changes: Vec<_> = self
                .registry()
                .projects
                .iter()
                .filter_map(|p| {
                    let label = Label::Project(p.id.clone()).to_wire();
                    let delta =
                        current.get(&label).unwrap_or(&0.0) - earlier.get(&label).unwrap_or(&0.0);
                    (delta.abs() >= 0.15).then_some((delta, p))
                })
                .collect();
            changes.sort_by(|a, b| b.0.abs().total_cmp(&a.0.abs()));
            if let Some((delta, project)) = changes.first() {
                insights.push(Insight {
                    title: "Attention shifted",
                    detail: format!(
                        "{} moved {:+.0} percentage points this week versus the prior four weeks.",
                        project.name,
                        delta * 100.0
                    ),
                    suggestion: "Check whether that shift matches your priorities.",
                    evidence: last_project
                        .get(project.id.as_str())
                        .map(|(_, q)| vec![q.clone()])
                        .unwrap_or_default(),
                });
            }
        }
        // Keep the recent sessions light even when history spans several years.
        sessions.retain(|s| s.end_ts >= now.saturating_sub(84 * DAY));
        sessions.reverse();
        Direction {
            weeks,
            sessions,
            insights,
            priorities,
        }
    }

    fn firstmate_priorities(&self) -> Vec<Priority> {
        let mut priorities = BTreeMap::new();
        for (id, task) in &self.corpus.firstmate.tasks {
            if task.priority {
                if let Some(pi) = self.corpus.firstmate.project(self.registry(), id) {
                    priorities.insert(self.registry().projects[pi].id.clone(), "Firstmate backlog");
                }
            }
        }
        let forms = self.registry().alias_forms();
        let aliases = super::label::alias_forms_only(&forms);
        for rule in &self.corpus.firstmate.rules {
            let lower = rule.to_lowercase();
            if !lower.contains("priorit") {
                continue;
            }
            for (_, _, ai) in super::text::alias_matches(&super::text::tokenize(rule), &aliases) {
                let project = &self.registry().projects[forms[ai].0].id;
                priorities.entry(project.clone()).or_insert("captain.md");
            }
        }
        priorities
            .into_iter()
            .map(|(project, source)| Priority { project, source })
            .collect()
    }
}
