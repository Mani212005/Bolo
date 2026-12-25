//! Topics of a project: the phrases its prompts keep coming back to.

use super::decisions::{Decision, Kind, Quote, Reason};
use super::engine::DAY;
use super::insights::{states_value, Segment};
use super::text::{is_stopword, singular, tokenize};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// Words of any dictation: they say what to do or how, never what it is about.
static GENERIC: LazyLock<BTreeSet<&str>> = LazyLock::new(|| {
    "able actually add after ahead already always another anything ask asked back bad \
     because before best better big both bring broken build call change check client come \
     complete completely correct create current customer day did didn't different doesn't \
     doing don't done drop each else even every everything find first fix fixed for full \
     give good happen help hour idea instead issue it's keep kind last leave left let's \
     little long look looking looks lot made maybe mean member minute month move never \
     next nothing number off old only open other page part people person place point \
     problem project properly put question read ready remove right root run running same \
     say screen second send set should show side simple small something sort start status \
     stop such sure take tell test that's their there's third time today tomorrow try two \
     understand until user users wait want week well whole without write wrong yesterday \
     yet"
    .split(' ')
    .collect()
});

/// A word this many other projects use says nothing about one of them.
const COMMON: usize = 4;

#[derive(Serialize)]
pub struct Topic {
    pub name: String,
    pub status: &'static str,
    pub segments: usize,
    pub first_ts: u64,
    pub last_ts: u64,
    pub evidence: Vec<Quote>,
    pub why: Option<Quote>,
    pub value: Option<Quote>,
    #[serde(skip)]
    pub members: Vec<usize>,
    #[serde(skip)]
    pub phrase: Phrase,
}

/// One or two neighbouring words, without plural endings.
pub type Phrase = Vec<String>;

/// The phrases of `text` that can name a topic, each as it was said.
pub fn phrases<'a>(text: &'a str, project_words: &BTreeSet<String>) -> BTreeMap<Phrase, &'a str> {
    let mut found = BTreeMap::new();
    let mut previous: Option<(String, usize, usize)> = None;
    for token in tokenize(text) {
        let word = singular(&token.lower);
        let (start, end) = (token.span.start as usize, token.span.end as usize);
        let generic = |w: &str| is_stopword(w) || GENERIC.contains(w);
        if word.chars().count() < 3
            || !word.contains(char::is_alphabetic)
            || generic(&token.lower)
            || generic(&word)
            || project_words.contains(&word)
        {
            previous = None;
            continue;
        }
        found.entry(vec![word.clone()]).or_insert(&text[start..end]);
        if let Some((before, from, to)) = previous.take() {
            if text[to..start].trim().is_empty() {
                found
                    .entry(vec![before, word.clone()])
                    .or_insert(&text[from..end]);
            }
        }
        previous = Some((word, start, end));
    }
    found
}

/// Groups segments by the phrase most of them share; each segment joins one group.
/// A single word names no topic when it only says which project this is (`description`)
/// or when several of the owner's other projects use it too (`elsewhere`).
pub fn topics(
    segments: &[Segment],
    decisions: &[Decision],
    project_words: &BTreeSet<String>,
    description: &str,
    elsewhere: &BTreeMap<String, usize>,
    finished: &dyn Fn(&Segment) -> Option<u64>,
    now: u64,
) -> Vec<Topic> {
    let last = segments.last().map_or(0, |s| s.quote.ts);
    let mut open: BTreeMap<Phrase, Vec<usize>> = BTreeMap::new();
    let said: Vec<_> = segments
        .iter()
        .map(|s| phrases(&s.quote.text, project_words))
        .collect();
    for (i, phrases) in said.iter().enumerate() {
        for phrase in phrases.keys() {
            open.entry(phrase.clone()).or_default().push(i);
        }
    }
    let domain = phrases(description, project_words);
    open.retain(|phrase, members| {
        members.len() >= 2
            && (phrase.len() == 2
                || !domain.contains_key(phrase)
                    && elsewhere.get(&phrase[0]).is_none_or(|n| *n < COMMON))
    });

    let mut topics = Vec::new();
    while let Some((phrase, members)) = open
        .iter()
        .max_by_key(|(phrase, m)| (m.len() * phrase.len(), std::cmp::Reverse(*phrase)))
        .map(|(p, m)| (p.clone(), m.clone()))
    {
        open.retain(|_, rest| {
            rest.retain(|i| !members.contains(i));
            rest.len() >= 2
        });
        let about = |text: &str| phrases(text, project_words).contains_key(&phrase);
        let first = &segments[members[0]].quote;
        let end = &segments[members[members.len() - 1]].quote;
        let related: Vec<_> = decisions
            .iter()
            .filter(|d| d.evidence.is_some() && about(&d.text))
            .collect();
        let delivered = members
            .iter()
            .filter_map(|&i| finished(&segments[i]))
            .any(|t| t >= end.ts);
        let status = if related.last().is_some_and(|d| d.kind == Kind::Remove) {
            "Dropped"
        } else if delivered {
            "Delivered"
        } else if members.len() >= 3
            && now.saturating_sub(end.ts) >= 21 * DAY
            && now.saturating_sub(last) <= 14 * DAY
        {
            "Quiet"
        } else {
            "Active"
        };
        let mut name = said[members[0]][&phrase].to_lowercase();
        if let Some(first) = name.get(..1) {
            name.replace_range(..1, &first.to_uppercase());
        }
        topics.push(Topic {
            name,
            status,
            segments: members.len(),
            first_ts: first.ts,
            last_ts: end.ts,
            evidence: vec![first.clone(), end.clone()],
            why: related
                .iter()
                .filter(|d| d.kind != Kind::Remove)
                .find_map(|d| match &d.reason {
                    Reason::Stated(q) => Some(q.clone()),
                    _ => None,
                }),
            value: members
                .iter()
                .map(|&i| &segments[i].quote)
                .find(|q| states_value(&q.text))
                .cloned(),
            members,
            phrase,
        });
    }
    topics.sort_by_key(|t| (std::cmp::Reverse(t.segments), std::cmp::Reverse(t.last_ts)));
    topics
}

/// How many of the given (project, text) pairs' projects use each word.
pub fn projects_using<'a>(
    texts: impl Iterator<Item = (&'a str, &'a str)>,
) -> BTreeMap<String, usize> {
    let mut words = BTreeMap::<&str, BTreeSet<String>>::new();
    for (project, text) in texts {
        let single = phrases(text, &BTreeSet::new()).into_keys();
        let used = words.entry(project).or_default();
        used.extend(single.filter(|p| p.len() == 1).flatten());
    }
    let mut counts = BTreeMap::new();
    for word in words.into_values().flatten() {
        *counts.entry(word).or_default() += 1;
    }
    counts
}
