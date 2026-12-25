//! Chapters: a project's prompts in order, cut into runs of about 8 with a short
//! summary each (slice 1: extractive, i.e. the owner's own most central sentences,
//! so nothing can be made up).
//!
//! A chapter closes at the first work-session break (a gap over 60 minutes) once it
//! holds at least 7 of the project's prompts, or straight away at 10. A closed
//! chapter's end is stored (a seal) and never moves, so a later correction
//! re-summarizes only the chapter it falls in and summaries already read do not
//! reshuffle.

use super::decisions::opens_with_correction;
use super::embed::dot;
use super::engine::Engine;
use super::store::{Seal, Store};
use super::types::{Label, PromptId};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChapterRule {
    pub min: usize,
    pub cap: usize,
    pub gap_secs: u64,
}

impl Default for ChapterRule {
    fn default() -> Self {
        ChapterRule {
            min: 7,
            cap: 10,
            gap_secs: 3600,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub seq: u32,
    /// The last prompt time the chapter covers; `None` while it is still open.
    pub end_ts: Option<u64>,
    pub sealed: bool,
    /// Closed by the rule just now and not yet stored.
    pub newly_closed: bool,
}

/// Where each chapter of a thread ends. `thread` is the project's prompt times,
/// ascending; `seals` are the stored closed chapters, in order.
pub fn bound_chapters(thread: &[u64], seals: &[Seal], rule: ChapterRule, now: u64) -> Vec<Bound> {
    let mut out: Vec<Bound> = seals
        .iter()
        .map(|s| Bound {
            seq: s.seq,
            end_ts: Some(s.end_ts),
            sealed: true,
            newly_closed: false,
        })
        .collect();
    let last_sealed_end = seals.last().map_or(0, |s| s.end_ts);
    let rest: Vec<u64> = thread
        .iter()
        .copied()
        .filter(|t| seals.is_empty() || *t > last_sealed_end)
        .collect();
    let mut seq = seals.last().map_or(0, |s| s.seq);
    let mut count = 0usize;
    for (i, &ts) in rest.iter().enumerate() {
        count += 1;
        let next = rest.get(i + 1).copied();
        let broke = next.is_some_and(|n| n.saturating_sub(ts) > rule.gap_secs)
            || (next.is_none() && now.saturating_sub(ts) > rule.gap_secs);
        if count >= rule.cap || (count >= rule.min && broke) {
            seq += 1;
            out.push(Bound {
                seq,
                end_ts: Some(ts),
                sealed: false,
                newly_closed: true,
            });
            count = 0;
        }
    }
    if count > 0 {
        seq += 1;
        out.push(Bound {
            seq,
            end_ts: None,
            sealed: false,
            newly_closed: false,
        });
    }
    out
}

/// Which chapter (by position in `bounds`) a prompt time belongs to.
pub fn chapter_of(bounds: &[Bound], ts: u64) -> usize {
    bounds
        .iter()
        .position(|b| b.end_ts.is_none_or(|e| ts <= e))
        .unwrap_or(bounds.len().saturating_sub(1))
}

#[derive(Serialize, Clone, Debug)]
pub struct Pick {
    pub prompt: PromptId,
    pub start: u32,
    pub end: u32,
    pub text: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct ChapterEntry {
    pub prompt: PromptId,
    pub ts: u64,
    pub duration_s: Option<f64>,
    pub segments: Vec<EntrySegment>,
    /// The other labels in the same prompt.
    pub also: Vec<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct EntrySegment {
    pub start: u32,
    pub end: u32,
    pub text: String,
    pub confidence: f32,
    pub owner: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct ChapterView {
    pub seq: u32,
    pub start_ts: u64,
    pub end_ts: u64,
    pub closed: bool,
    pub sealed: bool,
    pub prompts: usize,
    pub words: u32,
    pub summary: Vec<Pick>,
    pub entries: Vec<ChapterEntry>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProjectStory {
    pub project: String,
    pub name: String,
    pub description: String,
    pub prompts: usize,
    pub chapters: Vec<ChapterView>,
}

impl Engine {
    /// `(timestamp, prompt index)` of the prompts holding at least one segment of `label`.
    fn thread(&self, label: &Label) -> Vec<(u64, usize)> {
        self.labelled
            .segs
            .iter()
            .enumerate()
            .filter(|(_, segs)| segs.iter().any(|s| &s.label == label))
            .map(|(pi, _)| (self.corpus.prompts[pi].row.ts, pi))
            .collect()
    }

    pub fn project_story(
        &self,
        project: &str,
        seals: &[Seal],
        rule: ChapterRule,
        now: u64,
    ) -> Option<ProjectStory> {
        let p = self.registry().find(project)?;
        let label = Label::Project(p.id.clone());
        let thread = self.thread(&label);
        let own_seals: Vec<Seal> = seals
            .iter()
            .filter(|s| s.project == p.id)
            .cloned()
            .collect();
        let times: Vec<u64> = thread.iter().map(|(t, _)| *t).collect();
        let bounds = bound_chapters(&times, &own_seals, rule, now);
        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); bounds.len()];
        for (ts, pi) in &thread {
            if bounds.is_empty() {
                break;
            }
            buckets[chapter_of(&bounds, *ts)].push(*pi);
        }
        let mut chapters = Vec::new();
        for (b, members) in bounds.iter().zip(buckets) {
            if members.is_empty() {
                continue;
            }
            let entries: Vec<ChapterEntry> = members
                .iter()
                .map(|pi| self.chapter_entry(*pi, &label))
                .collect();
            let words = members
                .iter()
                .flat_map(|pi| self.labelled.segs[*pi].iter().filter(|s| s.label == label))
                .map(|s| s.words)
                .sum();
            chapters.push(ChapterView {
                seq: b.seq,
                start_ts: entries.first().map_or(0, |e| e.ts),
                end_ts: entries.last().map_or(0, |e| e.ts),
                closed: b.end_ts.is_some(),
                sealed: b.sealed,
                prompts: members.len(),
                words,
                summary: self.extractive_summary(&members, &label),
                entries,
            });
        }
        Some(ProjectStory {
            project: p.id.clone(),
            name: p.name.clone(),
            description: p.description.clone(),
            prompts: thread.len(),
            chapters,
        })
    }

    fn chapter_entry(&self, pi: usize, label: &Label) -> ChapterEntry {
        let p = &self.corpus.prompts[pi];
        let segments = self.labelled.segs[pi]
            .iter()
            .filter(|s| &s.label == label)
            .map(|s| EntrySegment {
                start: s.span.start,
                end: s.span.end,
                text: s.span.slice(&p.row.text).trim().to_string(),
                confidence: s.confidence,
                owner: s.owner_action.is_some(),
            })
            .collect();
        let mut also: Vec<String> = Vec::new();
        for s in &self.labelled.segs[pi] {
            if &s.label != label {
                let name = self.label_name(&s.label);
                if !also.contains(&name) {
                    also.push(name);
                }
            }
        }
        ChapterEntry {
            prompt: p.row.id,
            ts: p.row.ts,
            duration_s: p.row.duration_s,
            segments,
            also,
        }
    }

    /// The 2-3 most central sentences of the chapter, redundancy removed, in time order.
    fn extractive_summary(&self, members: &[usize], label: &Label) -> Vec<Pick> {
        struct Cand {
            pi: usize,
            ui: usize,
            score: f32,
        }
        let mut cands: Vec<(usize, usize)> = Vec::new();
        for &pi in members {
            for seg in self.labelled.segs[pi].iter().filter(|s| &s.label == label) {
                for ui in seg.unit_range.0..=seg.unit_range.1 {
                    let p = &self.corpus.prompts[pi];
                    let taken_back = p
                        .spans
                        .get(ui + 1)
                        .is_some_and(|next| opens_with_correction(next.slice(&p.row.text)));
                    if p.feats[ui].words >= 4 && !taken_back && p.emb[ui].iter().any(|x| *x != 0.0)
                    {
                        cands.push((pi, ui));
                    }
                }
            }
        }
        if cands.is_empty() {
            return Vec::new();
        }
        let dim = self.corpus.prompts[cands[0].0].emb[cands[0].1].len();
        let mut centroid = vec![0f32; dim];
        for &(pi, ui) in &cands {
            for (c, x) in centroid.iter_mut().zip(&self.corpus.prompts[pi].emb[ui]) {
                *c += x;
            }
        }
        super::embed::normalize(&mut centroid);
        let mut scored: Vec<Cand> = cands
            .iter()
            .map(|&(pi, ui)| {
                let p = &self.corpus.prompts[pi];
                let len_bonus = (p.feats[ui].words.min(30) as f32) / 120.0;
                Cand {
                    pi,
                    ui,
                    score: dot(&centroid, &p.emb[ui]) + len_bonus,
                }
            })
            .collect();
        scored.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then(
                    self.corpus.prompts[a.pi]
                        .row
                        .ts
                        .cmp(&self.corpus.prompts[b.pi].row.ts),
                )
                .then(a.ui.cmp(&b.ui))
        });
        let mut picked: Vec<&Cand> = Vec::new();
        for c in &scored {
            let e = &self.corpus.prompts[c.pi].emb[c.ui];
            if picked
                .iter()
                .all(|k| dot(e, &self.corpus.prompts[k.pi].emb[k.ui]) < 0.8)
            {
                picked.push(c);
            }
            if picked.len() == 3 {
                break;
            }
        }
        picked.sort_by_key(|c| (self.corpus.prompts[c.pi].row.ts, c.ui));
        picked
            .into_iter()
            .map(|c| {
                let p = &self.corpus.prompts[c.pi];
                let sp = p.spans[c.ui];
                Pick {
                    prompt: p.row.id,
                    start: sp.start,
                    end: sp.end,
                    text: sp.slice(&p.row.text).trim().to_string(),
                }
            })
            .collect()
    }

    /// Stores the end of every chapter the rule has just closed. Insert-or-ignore, so
    /// a chapter that is already sealed never moves.
    pub fn seal_closed_chapters(
        &self,
        store: &Store,
        rule: ChapterRule,
        now: u64,
    ) -> anyhow::Result<usize> {
        let seals = store.seals()?;
        let mut sealed = 0;
        for p in &self.registry().projects {
            let label = Label::Project(p.id.clone());
            let thread = self.thread(&label);
            let times: Vec<u64> = thread.iter().map(|(t, _)| *t).collect();
            let own: Vec<Seal> = seals
                .iter()
                .filter(|s| s.project == p.id)
                .cloned()
                .collect();
            let bounds = bound_chapters(&times, &own, rule, now);
            let mut prev_end = own.last().map_or(0, |s| s.end_ts);
            for b in bounds.iter().filter(|b| b.newly_closed) {
                let end = b.end_ts.unwrap_or(0);
                let start = times
                    .iter()
                    .copied()
                    .find(|t| *t > prev_end || prev_end == 0)
                    .unwrap_or(end);
                if store.insert_seal(&Seal {
                    project: p.id.clone(),
                    seq: b.seq,
                    start_ts: start,
                    end_ts: end,
                    sealed_at: now,
                })? {
                    sealed += 1;
                }
                prev_end = end;
            }
        }
        Ok(sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60;

    fn rule() -> ChapterRule {
        ChapterRule::default()
    }

    fn seal(seq: u32, end: u64) -> Seal {
        Seal {
            project: "p".into(),
            seq,
            start_ts: 0,
            end_ts: end,
            sealed_at: 0,
        }
    }

    /// `n` prompts, `step` seconds apart, starting at `start`.
    fn run(start: u64, n: usize, step: u64) -> Vec<u64> {
        (0..n as u64).map(|i| start + i * step).collect()
    }

    #[test]
    fn a_chapter_closes_at_the_first_session_break_once_it_holds_seven() {
        // 8 prompts 5 minutes apart, then a 2-hour gap, then 3 more
        let mut t = run(0, 8, 5 * MIN);
        t.extend(run(8 * 5 * MIN + 120 * MIN, 3, 5 * MIN));
        let b = bound_chapters(&t, &[], rule(), 1_000_000);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].end_ts, Some(t[7]));
        assert!(b[0].newly_closed);
        assert_eq!(
            b[1].end_ts, None,
            "only 3 prompts so far: it stays open however long ago they were"
        );
        // with 7 in the second session it closes once that session has ended
        let mut t2 = t[..8].to_vec();
        t2.extend(run(8 * 5 * MIN + 120 * MIN, 7, 5 * MIN));
        let b = bound_chapters(&t2, &[], rule(), 1_000_000);
        assert_eq!(b.len(), 2);
        assert_eq!(b[1].end_ts, Some(*t2.last().unwrap()));
    }

    #[test]
    fn fewer_than_seven_prompts_do_not_close_at_a_break() {
        let mut t = run(0, 5, 5 * MIN);
        t.extend(run(5 * 5 * MIN + 180 * MIN, 5, 5 * MIN));
        let b = bound_chapters(&t, &[], rule(), 1_000_000);
        assert_eq!(b.len(), 1, "a break with only 5 prompts keeps accumulating");
        assert_eq!(b[0].end_ts, Some(t[9]), "10 prompts hit the cap");
    }

    #[test]
    fn ten_prompts_close_a_chapter_at_once_even_without_a_break() {
        let t = run(0, 23, 2 * MIN);
        let b = bound_chapters(&t, &[], rule(), 23 * 2 * MIN);
        let ends: Vec<Option<u64>> = b.iter().map(|x| x.end_ts).collect();
        assert_eq!(ends, vec![Some(t[9]), Some(t[19]), None], "{b:?}");
        assert!(
            !b[2].newly_closed && !b[2].sealed,
            "the last one is still open"
        );
    }

    #[test]
    fn the_last_chapter_stays_open_until_a_session_break_has_passed() {
        let t = run(0, 8, 5 * MIN);
        let last = *t.last().unwrap();
        let fresh = bound_chapters(&t, &[], rule(), last + 10 * MIN);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].end_ts, None, "dictating right now: still open");
        let later = bound_chapters(&t, &[], rule(), last + 90 * MIN);
        assert_eq!(later[0].end_ts, Some(last));
    }

    #[test]
    fn sealed_bounds_never_move_when_prompts_are_added_or_removed() {
        let t = run(0, 12, 5 * MIN);
        let sealed = [seal(1, t[9])];
        // a prompt is relabelled into the thread inside the sealed range
        let mut more = t.clone();
        more.insert(3, t[3] + 1);
        let b = bound_chapters(&more, &sealed, rule(), 1_000_000);
        assert_eq!(
            b[0],
            Bound {
                seq: 1,
                end_ts: Some(t[9]),
                sealed: true,
                newly_closed: false
            }
        );
        assert_eq!(
            chapter_of(&b, t[3] + 1),
            0,
            "it joins the chapter whose range holds it"
        );
        // prompts are removed from it: the seal is untouched and later chapters continue the numbering
        let fewer: Vec<u64> = t
            .iter()
            .copied()
            .filter(|x| *x != t[2] && *x != t[5])
            .collect();
        let b = bound_chapters(&fewer, &sealed, rule(), 1_000_000);
        assert_eq!(b[0].end_ts, Some(t[9]));
        assert_eq!(b[1].seq, 2);
        assert_eq!(b.len(), 2);
    }

    #[test]
    fn every_prompt_lands_in_exactly_one_chapter() {
        let mut t = run(0, 30, 7 * MIN);
        t.extend(run(30 * 7 * MIN + 400 * MIN, 17, 3 * MIN));
        let b = bound_chapters(&t, &[], rule(), 10_000_000);
        let mut counts = vec![0usize; b.len()];
        for &ts in &t {
            counts[chapter_of(&b, ts)] += 1;
        }
        assert_eq!(counts.iter().sum::<usize>(), t.len());
        assert!(counts.iter().all(|c| *c >= 1), "{counts:?}");
        assert!(counts.iter().all(|c| *c <= 10), "{counts:?}");
    }

    #[test]
    fn chapters_average_about_eight_prompts_on_realistic_gaps() {
        // 400 prompts: bursts of 3-9 with 5-20 minute gaps, separated by 1-5 hour breaks
        let mut t = Vec::new();
        let mut now = 0u64;
        let mut x = 12345u64;
        let mut rnd = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };
        while t.len() < 400 {
            for _ in 0..(3 + rnd(7)) {
                now += (5 + rnd(15)) * MIN;
                t.push(now);
            }
            now += (60 + 60 * rnd(5) + rnd(30)) * MIN + 1;
        }
        let b = bound_chapters(&t, &[], rule(), now + 100 * MIN);
        let avg = t.len() as f64 / b.len() as f64;
        assert!((7.0..=10.0).contains(&avg), "average chapter size {avg}");
    }
}
