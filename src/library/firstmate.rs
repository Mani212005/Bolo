//! Read-only evidence from an explicitly configured Firstmate home.

use super::embed::{dot, HashEmbedder};
use super::engine::{parse_date, Corpus};
use super::label::PromptData;
use super::registry::{Registry, Role};
use super::types::{slugify, PromptId};
use regex::Regex;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

const MAX_RECORD_BYTES: u64 = 2 * 1024 * 1024;
const LINK_WINDOW: u64 = 2 * 3600;
const LINK_SIMILARITY: f32 = 0.60;
const RELATED_SIMILARITY: f32 = 0.35;
static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{4}-\d{2}-\d{2}\b").unwrap());

#[derive(Default)]
pub struct Records {
    pub registry: String,
    pub tasks: BTreeMap<String, Task>,
    pub rules: Vec<String>,
    /// Task prefixes that name no project here.
    pub exclude: Vec<String>,
}

#[derive(Default)]
pub struct Task {
    pub ts: Option<u64>,
    pub intent: String,
    pub finished: Option<u64>,
    pub held: bool,
    pub priority: bool,
    pub answers: Vec<Answer>,
}

pub struct Answer {
    pub id: PromptId,
    pub ts: Option<u64>,
    pub text: String,
}

pub struct Link {
    pub task: String,
    pub project: usize,
    pub prompt: usize,
    pub unit: usize,
    pub similarity: f32,
}

fn read(root: &Path, relative: &Path) -> Option<(String, fs::Metadata)> {
    let path = root.join(relative);
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    if !path.starts_with(root) {
        return None;
    }
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
        return None;
    }
    let mut body = String::new();
    File::open(path)
        .ok()?
        .take(MAX_RECORD_BYTES + 1)
        .read_to_string(&mut body)
        .ok()?;
    (body.len() as u64 <= MAX_RECORD_BYTES).then_some((body, meta))
}

fn date(line: &str) -> Option<u64> {
    DATE.find_iter(line)
        .filter_map(|m| parse_date(m.as_str()))
        .last()
}

fn brief_intent(body: &str) -> String {
    let mut lines = body.lines();
    let Some(heading) = lines.find(|l| {
        l.trim_start_matches('#')
            .trim()
            .eq_ignore_ascii_case("Captain's intent")
            && l.starts_with('#')
    }) else {
        return String::new();
    };
    let level = heading.bytes().take_while(|b| *b == b'#').count();
    lines
        .take_while(|l| {
            let n = l.bytes().take_while(|b| *b == b'#').count();
            n == 0 || n > level || l.as_bytes().get(n) != Some(&b' ')
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn parse_queue(records: &mut Records, body: &str, archive: bool) {
    let mut heading_time = None;
    let mut heading_priority = false;
    let mut current = None;
    let mut decision = false;
    for line in body.lines() {
        if line.starts_with('#') {
            heading_time = date(line);
            heading_priority = line.to_ascii_lowercase().contains("priorit");
            current = None;
        } else if let Some((item, checked)) = line
            .strip_prefix("- [x] ")
            .map(|s| (s, true))
            .or_else(|| line.strip_prefix("- [ ] ").map(|s| (s, false)))
        {
            current = item.split_once(" - ").and_then(|(id, description)| {
                let id = id.trim_matches('`');
                if id.is_empty() || slugify(id) != id {
                    return None;
                }
                let lower = description.to_ascii_lowercase();
                let task = records.tasks.entry(id.to_owned()).or_default();
                if checked {
                    let finished = lower
                        .rsplit_once("(done ")
                        .and_then(|(_, s)| s.get(..10).and_then(parse_date))
                        .or(heading_time)
                        .or_else(|| date(description));
                    task.finished = task.finished.or(finished);
                    task.held = false;
                } else if !archive && task.finished.is_none() {
                    task.held = lower.contains("captain-hold") || lower.contains("(blocked");
                    task.priority = heading_priority
                        || ["(priority:", "(p0)", "(p1)"]
                            .iter()
                            .any(|p| lower.contains(p));
                }
                decision = false;
                Some(id)
            });
        } else if let Some(id) = current {
            let field = line.trim_start();
            if field.starts_with("Captain decision:") || field.starts_with("Captain's Call:") {
                decision = true;
            }
            let answer = field.strip_prefix("Captain answer:").or_else(|| {
                if decision {
                    field.strip_prefix("Answer:")
                } else {
                    None
                }
            });
            if let Some(answer) = answer.filter(|a| !a.trim().is_empty()) {
                let task = records.tasks.get_mut(id).expect("current task exists");
                let text = answer.trim_start().to_owned();
                let answer_id =
                    PromptId::derive_with_row_id("firstmate-answer", Some(id), 0, &text);
                if task.answers.iter().all(|a| a.id != answer_id) {
                    task.answers.push(Answer {
                        id: answer_id,
                        ts: heading_time.or(task.finished).or(task.ts),
                        text,
                    });
                }
            }
        }
    }
}

pub fn load(home: Option<&Path>, exclude: &[String]) -> Records {
    let mut records = Records {
        exclude: exclude.iter().map(|e| slugify(e)).collect(),
        ..Records::default()
    };
    let Some(home) = home.and_then(|p| p.canonicalize().ok()) else {
        return records;
    };
    let Ok(root) = home.join("data").canonicalize() else {
        return records;
    };
    if root != home.join("data") {
        return records;
    }
    let named = |name| read(&root, Path::new(name)).map(|(body, _)| body);
    records.registry = named("projects.md").unwrap_or_default();
    records.rules = named("captain.md")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("- "))
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect();

    if let Ok(entries) = fs::read_dir(&root) {
        let mut ids: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| PathBuf::from(e.file_name()))
            .collect();
        ids.sort_unstable();
        for id in ids {
            let Some(key) = id.to_str().filter(|s| slugify(s) == *s) else {
                continue;
            };
            if let Some((body, meta)) = read(&root, &id.join("brief.md")) {
                let intent = brief_intent(&body);
                if intent.is_empty() {
                    continue;
                }
                let ts = meta
                    .created()
                    .or_else(|_| meta.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
                records.tasks.insert(
                    key.to_owned(),
                    Task {
                        ts,
                        intent,
                        ..Task::default()
                    },
                );
            }
        }
    }
    if let Some(body) = named("done-archive.md") {
        parse_queue(&mut records, &body, true);
    }
    if let Some(body) = named("backlog.md") {
        parse_queue(&mut records, &body, false);
    }
    records
}

impl Records {
    /// The project a task id names: the longest prefix that names one project wins.
    pub fn project(&self, registry: &Registry, task: &str) -> Option<usize> {
        let mut best = None;
        let forms = registry.alias_forms();
        for end in task.match_indices('-').map(|(i, _)| i).chain([task.len()]) {
            if self.exclude.iter().any(|e| *e == task[..end]) {
                continue;
            }
            let prefix = task[..end].replace('-', "");
            let mut projects = forms
                .iter()
                .filter(|(_, form)| form.joined == prefix)
                .map(|(pi, _)| *pi);
            if let Some(project) = projects.next() {
                best = projects.all(|pi| pi == project).then_some(project);
            }
        }
        best
    }

    pub fn links(&self, corpus: &Corpus, hash: &HashEmbedder) -> Vec<Link> {
        let mut links = Vec::new();
        for (id, task) in &self.tasks {
            let (Some(ts), Some(project)) = (task.ts, self.project(&corpus.registry, id)) else {
                continue;
            };
            if task.intent.is_empty() || corpus.registry.projects[project].role != Role::Work {
                continue;
            }
            let v = hash.vector(&task.intent);
            let first = corpus
                .prompts
                .partition_point(|p| p.row.ts < ts.saturating_sub(LINK_WINDOW));
            let mut best: Option<Link> = None;
            for (pi, p) in corpus
                .prompts
                .iter()
                .enumerate()
                .skip(first)
                .take_while(|(_, p)| p.row.ts <= ts)
            {
                for (ui, f) in p.feats.iter().enumerate() {
                    if f.words < 4
                        || f.noise > 0.0
                        || f.general > 0.0
                        || (!f.alias.is_empty() && !f.alias.iter().any(|(i, _, _)| *i == project))
                    {
                        continue;
                    }
                    let similarity = dot(&v, &p.emb[ui]);
                    if similarity >= RELATED_SIMILARITY
                        && best.as_ref().is_none_or(|b| similarity > b.similarity)
                    {
                        best = Some(Link {
                            task: id.clone(),
                            project,
                            prompt: pi,
                            unit: ui,
                            similarity,
                        });
                    }
                }
            }
            if let Some(link) = best {
                links.push(link);
            }
        }
        links
    }
}

impl Link {
    pub fn is_example(&self) -> bool {
        self.similarity >= LINK_SIMILARITY
    }
}

pub fn apply_examples(links: &[Link], prompts: &mut [PromptData]) {
    let mut unique = BTreeMap::new();
    for link in links.iter().filter(|l| l.is_example()) {
        let key = (link.project, link.prompt, link.unit);
        unique
            .entry(key)
            .or_insert_with(|| prompts[link.prompt].emb[link.unit].clone());
    }
    if unique.is_empty() {
        return;
    }
    for prompt in prompts {
        for (unit, feature) in prompt.emb.iter().zip(&mut prompt.feats) {
            if feature.words < 4
                || !feature.alias.is_empty()
                || feature.general > 0.0
                || feature.noise > 0.0
            {
                continue;
            }
            let mut scores = BTreeMap::<usize, f32>::new();
            for (&(project, _, _), example) in &unique {
                let sim = dot(unit, example);
                if sim >= 0.76 {
                    let score = scores.entry(project).or_default();
                    *score = score.max(sim);
                }
            }
            let mut scores: Vec<_> = scores.into_iter().collect();
            scores.sort_by(|a, b| b.1.total_cmp(&a.1));
            if let Some(&best) = scores.first() {
                if scores.get(1).is_none_or(|other| best.1 - other.1 >= 0.08) {
                    feature.weak_project = Some(best);
                }
            }
        }
    }
}
