//! Ingest: Bolo's `history.jsonl` into the library's own copy of each prompt,
//! and the rule for what to do when a row disappears from it.
//!
//! Bolo atomically replaces the history file to delete one row and
//! removes it entirely to clear all. So a row that vanishes is not trusted at once:
//! it is purged only after it has been absent on two syncs with the file's size and
//! mtime unchanged between them (D6). A source whose known rows vanish together
//! (more than max(20, 20%)), whose known rows all vanish, or whose file is gone or empty,
//! is treated as reset: nothing is
//! purged and the report says so.

use super::store::{Absence, NewPrompt, PromptRow, Store, STATE_IGNORED, STATE_LIVE, STATE_PURGED};
use super::types::PromptId;
use super::{Paths, SOURCE};
use crate::userdata::{read_history_rows, HistoryRow};
use anyhow::Context;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

const IMPORT_PREFIX: &str = "import:";

pub struct Source {
    pub label: String,
    pub path: Option<PathBuf>,
}

impl Source {
    pub fn ignore_windows<'a>(&self, windows: &'a [(u64, u64)]) -> &'a [(u64, u64)] {
        if self.label == SOURCE {
            windows
        } else {
            &[]
        }
    }
}

/// Discover new snapshots and keep scanning missing files for sources we already know.
pub fn sources(paths: &Paths, store: Option<&Store>) -> anyhow::Result<Vec<Source>> {
    let dir = paths.imports();
    let entries = match dir.symlink_metadata() {
        Ok(m) if m.is_dir() => Some(std::fs::read_dir(&dir)?),
        Ok(_) => anyhow::bail!("{} must be a directory", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", dir.display())),
    };
    let mut imports = BTreeMap::new();
    if let Some(store) = store {
        for label in store.live_sources()? {
            if label.starts_with(IMPORT_PREFIX) {
                imports.insert(label, None);
            }
        }
    }
    for entry in entries.into_iter().flatten() {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            continue;
        }
        if let Some(stem) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
            .filter(|stem| {
                !stem.is_empty() && !stem.starts_with('.') && !stem.chars().any(char::is_control)
            })
        {
            imports.insert(format!("{IMPORT_PREFIX}{stem}"), Some(path));
        }
    }
    let local = Source {
        label: SOURCE.to_string(),
        path: Some(paths.history.clone()),
    };
    Ok(std::iter::once(local)
        .chain(
            imports
                .into_iter()
                .map(|(label, path)| Source { label, path }),
        )
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub mtime: i64,
}

/// `Absence::syncs` of a prompt kept through a reset: it is never purged, and stays
/// held (so a later sync of the same file does not treat it as a fresh deletion)
/// until it reappears in the file.
const HELD: u32 = 0;

#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Keep everything and warn: the source looks reset, not edited.
    Reset(String),
    Apply {
        mark: Vec<(PromptId, Absence)>,
        purge: Vec<PromptId>,
        reappeared: Vec<PromptId>,
    },
}

/// The deletion rule, as a pure function.
///
/// * `known`: this source's live prompts.
/// * `absences`: those already seen missing once (with the file stamp then).
/// * `seen`: ids in the file now. `stamp`: the file now (`None` = it is gone).
pub fn reconcile(
    known: &[PromptId],
    absences: &HashMap<PromptId, Absence>,
    seen: &HashSet<PromptId>,
    stamp: Option<Stamp>,
) -> Plan {
    let Some(stamp) = stamp else {
        return Plan::Reset("the history file is gone; keeping every prompt".to_string());
    };
    if stamp.size == 0 {
        return Plan::Reset("the history file is empty; keeping every prompt".to_string());
    }
    // Prompts kept through an earlier reset are no longer tracked: they neither count
    // toward the rule nor are they ever purged.
    let tracked: Vec<&PromptId> = known
        .iter()
        .filter(|id| absences.get(*id).is_none_or(|a| a.syncs != HELD))
        .collect();
    let missing: Vec<&PromptId> = tracked
        .iter()
        .copied()
        .filter(|id| !seen.contains(*id))
        .collect();
    let limit = (tracked.len() / 5).max(20);
    if !missing.is_empty() && (missing.len() == tracked.len() || missing.len() > limit) {
        return Plan::Reset(format!(
            "{} of {} known prompts vanished at once (limit {}); treating the history as reset and keeping them",
            missing.len(),
            tracked.len(),
            limit
        ));
    }
    let mut mark = Vec::new();
    let mut purge = Vec::new();
    for id in missing {
        match absences.get(id) {
            Some(a) if a.size == stamp.size && a.mtime == stamp.mtime => purge.push(*id),
            _ => mark.push((
                *id,
                Absence {
                    syncs: 1,
                    size: stamp.size,
                    mtime: stamp.mtime,
                },
            )),
        }
    }
    let reappeared = absences
        .keys()
        .filter(|id| seen.contains(id))
        .copied()
        .collect();
    Plan::Apply {
        mark,
        purge,
        reappeared,
    }
}

#[derive(serde::Serialize, Debug, Default, Clone, PartialEq, Eq)]
pub struct IngestReport {
    pub rows_seen: usize,
    pub skipped: usize,
    pub new: usize,
    pub ignored: usize,
    pub newly_absent: usize,
    pub purged: usize,
    pub reappeared: usize,
    pub reset: Option<String>,
}

impl IngestReport {
    pub fn add_scan(&mut self, source: &str, scan: Self) {
        self.rows_seen += scan.rows_seen;
        self.skipped += scan.skipped;
        self.new += scan.new;
        self.ignored += scan.ignored;
        self.newly_absent += scan.newly_absent;
        self.purged += scan.purged;
        self.reappeared += scan.reappeared;
        if let Some(why) = scan.reset {
            let warnings = self.reset.get_or_insert_with(String::new);
            if !warnings.is_empty() {
                warnings.push('\n');
            }
            warnings.push_str(&format!("{source}: {why}"));
        }
    }
}

fn stamp(m: &std::fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    Stamp {
        size: m.len(),
        mtime: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
    }
}

pub fn file_stamp(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path).ok().as_ref().map(stamp)
}

/// Each row with its id. A row repeated under the same Bolo id is one dictation
/// written twice and is dropped; identical rows without an id are separate
/// dictations and each keeps its own id.
fn row_ids<'a>(source: &str, rows: &'a [HistoryRow]) -> Vec<(PromptId, &'a HistoryRow)> {
    let mut count: HashMap<PromptId, u32> = HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let base = PromptId::derive_with_row_id(source, r.bolo_id.as_deref(), r.ts, &r.text);
        let n = count.entry(base).or_default();
        if r.bolo_id.is_some() && *n > 0 {
            continue;
        }
        out.push((base.nth_occurrence(*n), r));
        *n += 1;
    }
    out
}

fn in_window(ts: u64, windows: &[(u64, u64)]) -> bool {
    windows.iter().any(|(s, e)| ts >= *s && ts <= *e)
}

fn read_source(path: &Path) -> anyhow::Result<Option<(Vec<HistoryRow>, usize)>> {
    match read_history_rows(path) {
        Ok(r) => Ok(Some(r)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[derive(Default)]
struct Snapshot {
    rows: Vec<HistoryRow>,
    skipped: usize,
    stamp: Option<Stamp>,
    warning: Option<String>,
}

fn snapshot(source: &str, path: Option<&Path>) -> anyhow::Result<Snapshot> {
    let Some(path) = path else {
        return Ok(Snapshot::default());
    };
    if source == SOURCE {
        let stamp = file_stamp(path);
        let (rows, skipped) = read_source(path)?.unwrap_or_default();
        return Ok(Snapshot::new(rows, skipped, stamp, file_stamp(path)));
    }
    Ok(import_snapshot(path).unwrap_or_else(|e| Snapshot {
        warning: Some(format!("could not read import: {e}")),
        ..Default::default()
    }))
}

impl Snapshot {
    fn new(
        rows: Vec<HistoryRow>,
        skipped: usize,
        before: Option<Stamp>,
        after: Option<Stamp>,
    ) -> Self {
        Self {
            rows,
            skipped,
            stamp: before,
            warning: (before != after)
                .then(|| "history changed during the scan and will be retried".into()),
        }
    }
}

fn import_snapshot(path: &Path) -> std::io::Result<Snapshot> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    // Open only regular snapshots. O_NONBLOCK also avoids hanging if a file was
    // replaced with a pipe between discovery and open.
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(Snapshot::default());
        }
        Err(e) => return Err(e),
    };
    let before = file.metadata()?;
    if !before.is_file() {
        return Ok(Snapshot::default());
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    let after = file.metadata()?;
    let (rows, skipped) = crate::userdata::parse_history_rows(&String::from_utf8_lossy(&content));
    Ok(Snapshot::new(
        rows,
        skipped,
        Some(stamp(&before)),
        Some(stamp(&after)),
    ))
}

/// Copies new rows into the store and applies the deletion rule.
pub fn ingest(
    store: &mut Store,
    source: &str,
    path: Option<&Path>,
    now: u64,
    windows: &[(u64, u64)],
) -> anyhow::Result<IngestReport> {
    let Snapshot {
        rows,
        skipped,
        stamp,
        warning,
    } = snapshot(source, path)?;
    let mut report = IngestReport {
        skipped,
        ..Default::default()
    };
    if warning.is_some() {
        report.reset = warning;
        return Ok(report);
    }
    // The prompts known before this pass: rows that arrive now must not count, or a
    // history replaced wholesale would look like a few deletions instead of a reset.
    let known = store.live_prompt_ids(source)?;
    let mut seen: HashSet<PromptId> = HashSet::new();
    for (id, r) in row_ids(source, &rows) {
        seen.insert(id);
        report.rows_seen += 1;
        let ignored = in_window(r.ts, windows);
        let stored = store.insert_prompt(&NewPrompt {
            id,
            source,
            ts: r.ts,
            kind: r.kind.as_str(),
            text: if ignored { "" } else { &r.text },
            duration_s: r.duration_s,
            bolo_id: r.bolo_id.as_deref(),
            image_count: r.image_count as u32,
            state: if ignored { STATE_IGNORED } else { STATE_LIVE },
        })?;
        if stored {
            if ignored {
                report.ignored += 1;
            } else {
                report.new += 1;
            }
        }
    }

    if source != SOURCE && skipped > 0 {
        report.reset = Some("import contains unreadable rows and deletions were skipped".into());
        return Ok(report);
    }
    let absences = store.absences(source)?;
    let plan = reconcile(&known, &absences, &seen, stamp);
    let outcome;
    let missing_now;
    match plan {
        Plan::Reset(why) => {
            store.clear_all_absences(source)?;
            let stamp_now = stamp.unwrap_or(Stamp { size: 0, mtime: 0 });
            let mut gone = 0;
            for id in known.iter().filter(|id| !seen.contains(id)) {
                store.set_absence(
                    source,
                    id,
                    Absence {
                        syncs: HELD,
                        size: stamp_now.size,
                        mtime: stamp_now.mtime,
                    },
                )?;
                gone += 1;
            }
            missing_now = gone;
            outcome = "reset".to_string();
            report.reset = Some(why);
        }
        Plan::Apply {
            mark,
            purge,
            reappeared,
        } => {
            for (id, a) in &mark {
                store.set_absence(source, id, *a)?;
            }
            for id in &purge {
                store.erase_prompt(id, STATE_PURGED)?;
            }
            for id in &reappeared {
                store.clear_absence(source, id)?;
            }
            missing_now = mark.len() + purge.len();
            report.newly_absent = mark.len();
            report.purged = purge.len();
            report.reappeared = reappeared.len();
            outcome = "ok".to_string();
        }
    }
    store.record_scan(
        source,
        now,
        report.rows_seen,
        report.skipped,
        stamp.map(|s| (s.size, s.mtime)),
        missing_now,
        &outcome,
    )?;
    Ok(report)
}

/// What a sync would do, without writing anything: the stored prompts plus the new
/// rows (unsaved), and the report the deletion rule would produce.
pub fn preview(
    store: Option<&Store>,
    sources: &[Source],
    windows: &[(u64, u64)],
) -> anyhow::Result<(Vec<PromptRow>, IngestReport)> {
    let mut prompts: Vec<PromptRow> = match store {
        Some(s) => s.live_prompts()?,
        None => Vec::new(),
    };
    let stored_ids: HashSet<PromptId> = match store {
        Some(s) => s.known_prompt_ids()?,
        None => HashSet::new(),
    };
    let mut report = IngestReport::default();
    for source in sources {
        let scan = preview_source(store, source, windows, &stored_ids, &mut prompts)?;
        report.add_scan(&source.label, scan);
    }
    prompts.sort_by_key(|p| (p.ts, p.rowid));
    Ok((prompts, report))
}

fn preview_source(
    store: Option<&Store>,
    source: &Source,
    windows: &[(u64, u64)],
    stored_ids: &HashSet<PromptId>,
    prompts: &mut Vec<PromptRow>,
) -> anyhow::Result<IngestReport> {
    let Snapshot {
        rows,
        skipped,
        stamp,
        warning,
    } = snapshot(&source.label, source.path.as_deref())?;
    let mut report = IngestReport {
        skipped,
        ..Default::default()
    };
    if warning.is_some() {
        report.reset = warning;
        return Ok(report);
    }
    let mut seen = HashSet::new();
    for (id, r) in row_ids(&source.label, &rows) {
        seen.insert(id);
        report.rows_seen += 1;
        if stored_ids.contains(&id) {
            continue;
        }
        if in_window(r.ts, source.ignore_windows(windows)) {
            report.ignored += 1;
            continue;
        }
        report.new += 1;
        prompts.push(PromptRow {
            rowid: 0,
            id,
            source: source.label.clone(),
            ts: r.ts,
            kind: r.kind.as_str().to_string(),
            text: r.text.clone(),
            duration_s: r.duration_s,
            image_count: r.image_count as u32,
            redacted: false,
        });
    }
    if source.label != SOURCE && skipped > 0 {
        report.reset = Some("import contains unreadable rows and deletions were skipped".into());
    } else if let Some(s) = store {
        let known = s.live_prompt_ids(&source.label)?;
        match reconcile(&known, &s.absences(&source.label)?, &seen, stamp) {
            Plan::Reset(why) => report.reset = Some(why),
            Plan::Apply {
                mark,
                purge,
                reappeared,
            } => {
                report.newly_absent = mark.len();
                report.purged = purge.len();
                report.reappeared = reappeared.len();
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ingest(
        store: &mut Store,
        source: &str,
        path: &Path,
        now: u64,
        windows: &[(u64, u64)],
    ) -> anyhow::Result<IngestReport> {
        super::ingest(store, source, Some(path), now, windows)
    }

    fn preview(
        store: Option<&Store>,
        source: &str,
        path: &Path,
        windows: &[(u64, u64)],
    ) -> anyhow::Result<(Vec<PromptRow>, IngestReport)> {
        super::preview(
            store,
            &[Source {
                label: source.to_string(),
                path: Some(path.to_path_buf()),
            }],
            windows,
        )
    }

    fn ids(n: usize) -> Vec<PromptId> {
        (0..n)
            .map(|i| PromptId::derive("mac", i as u64, "x"))
            .collect()
    }

    fn stamp(size: u64) -> Option<Stamp> {
        Some(Stamp { size, mtime: 7 })
    }

    fn apply(plan: Plan) -> (Vec<(PromptId, Absence)>, Vec<PromptId>, Vec<PromptId>) {
        match plan {
            Plan::Apply {
                mark,
                purge,
                reappeared,
            } => (mark, purge, reappeared),
            Plan::Reset(w) => panic!("unexpected reset: {w}"),
        }
    }

    #[test]
    fn a_single_vanished_row_is_marked_then_purged_on_the_second_stable_sync() {
        let known = ids(50);
        let seen: HashSet<_> = known[1..].iter().copied().collect();
        let (mark, purge, _) = apply(reconcile(&known, &HashMap::new(), &seen, stamp(1000)));
        assert_eq!(mark.len(), 1);
        assert!(purge.is_empty(), "never on the first sync");
        assert_eq!(mark[0].0, known[0]);
        assert_eq!(
            mark[0].1,
            Absence {
                syncs: 1,
                size: 1000,
                mtime: 7
            }
        );
        // second sync, file unchanged since the mark
        let absences: HashMap<_, _> = mark.into_iter().collect();
        let (mark, purge, _) = apply(reconcile(&known, &absences, &seen, stamp(1000)));
        assert!(mark.is_empty());
        assert_eq!(purge, vec![known[0]]);
    }

    #[test]
    fn a_changed_file_restarts_the_clock_instead_of_purging() {
        let known = ids(50);
        let seen: HashSet<_> = known[1..].iter().copied().collect();
        let absences: HashMap<_, _> = [(
            known[0],
            Absence {
                syncs: 1,
                size: 1000,
                mtime: 7,
            },
        )]
        .into();
        // a new dictation was appended in between: size differs
        let (mark, purge, _) = apply(reconcile(&known, &absences, &seen, stamp(1200)));
        assert!(purge.is_empty());
        assert_eq!(mark[0].1.size, 1200);
        // same size, different mtime
        let (_, purge, _) = apply(reconcile(
            &known,
            &absences,
            &seen,
            Some(Stamp {
                size: 1000,
                mtime: 8,
            }),
        ));
        assert!(purge.is_empty());
    }

    #[test]
    fn a_row_that_comes_back_clears_its_absence() {
        let known = ids(5);
        let seen: HashSet<_> = known.iter().copied().collect();
        let absences: HashMap<_, _> = [(
            known[2],
            Absence {
                syncs: 1,
                size: 5,
                mtime: 5,
            },
        )]
        .into();
        let (mark, purge, reappeared) = apply(reconcile(&known, &absences, &seen, stamp(10)));
        assert!(mark.is_empty() && purge.is_empty());
        assert_eq!(reappeared, vec![known[2]]);
    }

    #[test]
    fn a_missing_file_or_a_mass_disappearance_is_a_reset_never_a_purge() {
        let known = ids(50);
        let seen: HashSet<PromptId> = HashSet::new();
        assert!(matches!(
            reconcile(&known, &HashMap::new(), &seen, None),
            Plan::Reset(_)
        ));
        // 50 known, none seen: 50 > max(20, 10)
        assert!(matches!(
            reconcile(&known, &HashMap::new(), &seen, stamp(0)),
            Plan::Reset(_)
        ));
        // even with absences already stable, a mass vanish keeps everything
        let absences: HashMap<_, _> = known
            .iter()
            .map(|id| {
                (
                    *id,
                    Absence {
                        syncs: 1,
                        size: 0,
                        mtime: 7,
                    },
                )
            })
            .collect();
        assert!(matches!(
            reconcile(&known, &absences, &seen, stamp(0)),
            Plan::Reset(_)
        ));
    }

    #[test]
    fn the_mass_limit_is_max_twenty_or_twenty_percent() {
        // 1000 known: 20% = 200
        let known = ids(1000);
        let seen_minus = |n: usize| -> HashSet<PromptId> { known[n..].iter().copied().collect() };
        assert!(matches!(
            reconcile(&known, &HashMap::new(), &seen_minus(200), stamp(1)),
            Plan::Apply { .. }
        ));
        assert!(matches!(
            reconcile(&known, &HashMap::new(), &seen_minus(201), stamp(1)),
            Plan::Reset(_)
        ));
        // 50 known: floor of 20
        let small = ids(50);
        let s20: HashSet<_> = small[20..].iter().copied().collect();
        let s21: HashSet<_> = small[21..].iter().copied().collect();
        assert!(matches!(
            reconcile(&small, &HashMap::new(), &s20, stamp(1)),
            Plan::Apply { .. }
        ));
        assert!(matches!(
            reconcile(&small, &HashMap::new(), &s21, stamp(1)),
            Plan::Reset(_)
        ));
    }

    // ---- against a real store and file ----

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "bolo-lib-corpus-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_history(path: &Path, texts: &[(u64, &str)]) {
        let body: String = texts
            .iter()
            .map(|(ts, t)| format!("{}\n", serde_json::json!({"id": format!("rec_{ts}"), "ts": ts, "kind": "dictation", "text": t})))
            .collect();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn a_row_an_older_build_cut_inside_a_character_skips_only_that_row() {
        let dir = scratch("cut-character");
        let hist = dir.join("history.jsonl");
        let row = |ts: u64, text: &str| {
            serde_json::json!({"id": format!("rec_{ts}"), "ts": ts, "kind": "dictation", "text": text})
                .to_string()
                .into_bytes()
        };
        let cut = row(1001, "दूसरा वाक्य");
        let at = cut.windows(3).position(|c| c == "द".as_bytes()).unwrap() + 1;
        let body = [
            &row(1000, "पहला वाक्य")[..],
            b"\n",
            &cut[..at],
            b"\n",
            &row(1002, "तीसरा वाक्य")[..],
            b"\n",
        ]
        .concat();
        std::fs::write(&hist, body).unwrap();
        let mut store = Store::open(&dir.join("lib")).unwrap();
        let report = ingest(&mut store, "mac", &hist, 5000, &[]).unwrap();
        assert_eq!((report.rows_seen, report.skipped, report.new), (2, 1, 2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ingest_is_idempotent_and_keeps_all_rows() {
        let dir = scratch("idem");
        let hist = dir.join("history.jsonl");
        let texts: Vec<(u64, String)> = (0..30)
            .map(|i| {
                (
                    1000 + i,
                    format!("prompt number {i} about the harbor build"),
                )
            })
            .collect();
        let refs: Vec<(u64, &str)> = texts.iter().map(|(t, s)| (*t, s.as_str())).collect();
        write_history(&hist, &refs);
        let mut store = Store::open(&dir.join("lib")).unwrap();
        let r1 = ingest(&mut store, "mac", &hist, 5000, &[]).unwrap();
        assert_eq!((r1.rows_seen, r1.new, r1.reset.is_none()), (30, 30, true));
        let r2 = ingest(&mut store, "mac", &hist, 5001, &[]).unwrap();
        assert_eq!(
            (r2.rows_seen, r2.new, r2.newly_absent, r2.purged),
            (30, 0, 0, 0)
        );
        assert_eq!(store.live_prompts().unwrap().len(), 30);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clearing_ten_history_rows_never_purges_them_after_two_syncs() {
        let dir = scratch("clear-small");
        let hist = dir.join("history.jsonl");
        let texts: Vec<(u64, String)> = (0..10)
            .map(|i| {
                (
                    1000 + i,
                    format!("prompt number {i} about the harbor build"),
                )
            })
            .collect();
        let refs: Vec<(u64, &str)> = texts
            .iter()
            .map(|(ts, text)| (*ts, text.as_str()))
            .collect();
        write_history(&hist, &refs);
        let mut store = Store::open(&dir.join("lib")).unwrap();
        ingest(&mut store, "mac", &hist, 1, &[]).unwrap();

        std::fs::write(&hist, "").unwrap();
        for now in [2, 3] {
            let report = ingest(&mut store, "mac", &hist, now, &[]).unwrap();
            assert_eq!(report.purged, 0);
            assert!(report.reset.is_some());
            assert_eq!(store.live_prompts().unwrap().len(), 10);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_history_replaced_wholesale_is_a_reset_and_purges_nothing() {
        let dir = scratch("replaced");
        let hist = dir.join("history.jsonl");
        let old: Vec<(u64, String)> = (0..10)
            .map(|i| (1000 + i, format!("old prompt {i} about the harbor build")))
            .collect();
        let refs: Vec<(u64, &str)> = old.iter().map(|(t, x)| (*t, x.as_str())).collect();
        write_history(&hist, &refs);
        let mut store = Store::open(&dir.join("lib")).unwrap();
        ingest(&mut store, "mac", &hist, 1, &[]).unwrap();

        let fresh: Vec<(u64, String)> = (0..3)
            .map(|i| (5000 + i, format!("fresh prompt {i} about the lantern app")))
            .collect();
        let refs: Vec<(u64, &str)> = fresh.iter().map(|(t, x)| (*t, x.as_str())).collect();
        write_history(&hist, &refs);
        let (_, report) = preview(Some(&store), "mac", &hist, &[]).unwrap();
        assert!(report.reset.is_some());
        let first = ingest(&mut store, "mac", &hist, 2, &[]).unwrap();
        assert!(first.reset.is_some());
        // the vanished prompts stay held: later syncs of the same file never purge them
        for now in [3, 4, 5] {
            let report = ingest(&mut store, "mac", &hist, now, &[]).unwrap();
            assert_eq!((report.purged, report.newly_absent), (0, 0));
            assert_eq!(store.live_prompts().unwrap().len(), 13);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_history_file_never_purges_prompts_after_two_syncs() {
        let dir = scratch("missing-file");
        let hist = dir.join("history.jsonl");
        let texts: Vec<(u64, String)> = (0..10)
            .map(|i| {
                (
                    2000 + i,
                    format!("prompt number {i} about the harbor build"),
                )
            })
            .collect();
        let refs: Vec<(u64, &str)> = texts
            .iter()
            .map(|(ts, text)| (*ts, text.as_str()))
            .collect();
        write_history(&hist, &refs);
        let mut store = Store::open(&dir.join("lib")).unwrap();
        ingest(&mut store, "mac", &hist, 1, &[]).unwrap();
        std::fs::remove_file(&hist).unwrap();

        for now in [2, 3] {
            let report = ingest(&mut store, "mac", &hist, now, &[]).unwrap();
            assert_eq!(report.purged, 0);
            assert!(report.reset.is_some());
            assert_eq!(store.live_prompts().unwrap().len(), 10);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bolo_row_ids_keep_same_second_identical_dictations_distinct() {
        let dir = scratch("row-ids");
        let hist = dir.join("history.jsonl");
        std::fs::write(
            &hist,
            "{\"id\":\"rec_a\",\"ts\":3000,\"text\":\"same dictation\"}\n{\"id\":\"rec_b\",\"ts\":3000,\"text\":\"same dictation\"}\n",
        )
        .unwrap();
        let mut store = Store::open(&dir.join("lib")).unwrap();
        let report = ingest(&mut store, "mac", &hist, 1, &[]).unwrap();
        assert_eq!(report.new, 2);
        assert_eq!(store.live_prompts().unwrap().len(), 2);
        let (preview, _) = preview(Some(&store), "mac", &hist, &[]).unwrap();
        assert_eq!(preview.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_single_delete_in_bolo_is_mirrored_only_after_two_stable_syncs() {
        let dir = scratch("single");
        let hist = dir.join("history.jsonl");
        let texts: Vec<(u64, String)> = (0..30)
            .map(|i| {
                (
                    1000 + i,
                    format!("prompt number {i} about the harbor build"),
                )
            })
            .collect();
        let all: Vec<(u64, &str)> = texts.iter().map(|(t, s)| (*t, s.as_str())).collect();
        write_history(&hist, &all);
        let mut store = Store::open(&dir.join("lib")).unwrap();
        ingest(&mut store, "mac", &hist, 1, &[]).unwrap();

        // Bolo deletes row 7 (rewrites the file without it)
        let without: Vec<(u64, &str)> = all.iter().copied().filter(|(t, _)| *t != 1007).collect();
        write_history(&hist, &without);
        let r = ingest(&mut store, "mac", &hist, 2, &[]).unwrap();
        assert_eq!((r.newly_absent, r.purged), (1, 0));
        assert_eq!(
            store.live_prompts().unwrap().len(),
            30,
            "first sync keeps it"
        );
        let r = ingest(&mut store, "mac", &hist, 3, &[]).unwrap();
        assert_eq!((r.newly_absent, r.purged), (0, 1));
        let live = store.live_prompts().unwrap();
        assert_eq!(live.len(), 29);
        assert!(live.iter().all(|p| p.ts != 1007));
        // and it never comes back, even though history was rewritten with it later
        write_history(&hist, &all);
        let r = ingest(&mut store, "mac", &hist, 4, &[]).unwrap();
        assert_eq!(r.new, 0);
        assert_eq!(store.live_prompts().unwrap().len(), 29);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clear_all_and_a_missing_file_keep_every_prompt() {
        let dir = scratch("clear");
        let hist = dir.join("history.jsonl");
        let texts: Vec<(u64, String)> = (0..30)
            .map(|i| {
                (
                    1000 + i,
                    format!("prompt number {i} about the harbor build"),
                )
            })
            .collect();
        let all: Vec<(u64, &str)> = texts.iter().map(|(t, s)| (*t, s.as_str())).collect();
        write_history(&hist, &all);
        let mut store = Store::open(&dir.join("lib")).unwrap();
        ingest(&mut store, "mac", &hist, 1, &[]).unwrap();
        std::fs::remove_file(&hist).unwrap();
        for now in 2..6 {
            let r = ingest(&mut store, "mac", &hist, now, &[]).unwrap();
            assert!(r.reset.is_some());
            assert_eq!(r.purged, 0);
        }
        assert_eq!(store.live_prompts().unwrap().len(), 30);
        // an empty file left by clear-all, then a few new dictations
        std::fs::write(&hist, "").unwrap();
        let r = ingest(&mut store, "mac", &hist, 7, &[]).unwrap();
        assert!(r.reset.is_some(), "{r:?}");
        write_history(&hist, &[(9000, "a brand new dictation after the clear")]);
        let r = ingest(&mut store, "mac", &hist, 8, &[]).unwrap();
        assert_eq!(r.purged, 0);
        assert_eq!(store.live_prompts().unwrap().len(), 31);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dictations_made_into_the_library_search_box_are_never_stored() {
        let dir = scratch("window");
        let hist = dir.join("history.jsonl");
        write_history(
            &hist,
            &[
                (100, "a real prompt about the tide table export"),
                (200, "what did i decide about the harbor schema"),
                (300, "another real prompt about the release notes"),
            ],
        );
        let mut store = Store::open(&dir.join("lib")).unwrap();
        let r = ingest(&mut store, "mac", &hist, 1, &[(190, 210)]).unwrap();
        assert_eq!((r.new, r.ignored), (2, 1));
        let texts: Vec<String> = store
            .live_prompts()
            .unwrap()
            .into_iter()
            .map(|p| p.text)
            .collect();
        assert!(texts.iter().all(|t| !t.contains("decide")));
        // still ignored on a later sync, after the window is long gone
        let r = ingest(&mut store, "mac", &hist, 2, &[]).unwrap();
        assert_eq!((r.new, r.ignored), (0, 0));
        assert_eq!(store.live_prompts().unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_row_repeated_under_one_bolo_id_is_one_dictation() {
        let dir = scratch("dup");
        let hist = dir.join("history.jsonl");
        std::fs::write(
            &hist,
            concat!(
                r#"{"id":"rec_1","ts":10,"text":"same words same time"}"#,
                "\n",
                r#"{"id":"rec_1","ts":10,"text":"same words same time"}"#,
                "\n",
                r#"{"ts":10,"text":"same words same time but different"}"#,
                "\n",
                "garbage line\n",
            ),
        )
        .unwrap();
        let mut store = Store::open(&dir.join("lib")).unwrap();
        let r = ingest(&mut store, "mac", &hist, 1, &[]).unwrap();
        assert_eq!((r.rows_seen, r.new, r.skipped), (2, 2, 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn identical_rows_without_ids_are_kept_as_separate_dictations() {
        let dir = scratch("legacy-dups");
        let hist = dir.join("history.jsonl");
        std::fs::write(
            &hist,
            concat!(
                r#"{"ts":7,"text":"same dictation"}"#,
                "\n",
                r#"{"ts":7,"text":"same dictation"}"#,
                "\n",
                r#"{"ts":7,"text":"same dictation"}"#,
                "\n",
            ),
        )
        .unwrap();
        let (previewed, rep) = preview(None, "mac", &hist, &[]).unwrap();
        assert_eq!((previewed.len(), rep.new), (3, 3));
        let mut store = Store::open(&dir.join("lib")).unwrap();
        let r = ingest(&mut store, "mac", &hist, 1, &[]).unwrap();
        assert_eq!((r.rows_seen, r.new), (3, 3));
        assert_eq!(store.live_prompts().unwrap().len(), 3);
        let r = ingest(&mut store, "mac", &hist, 2, &[]).unwrap();
        assert_eq!((r.rows_seen, r.new, r.newly_absent), (3, 0, 0));
        let (previewed, rep) = preview(Some(&store), "mac", &hist, &[]).unwrap();
        assert_eq!((previewed.len(), rep.new), (3, 0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_reports_new_rows_and_writes_nothing() {
        let dir = scratch("preview");
        let hist = dir.join("history.jsonl");
        write_history(
            &hist,
            &[
                (1, "first stored prompt text here"),
                (2, "second stored prompt text here"),
            ],
        );
        let mut store = Store::open(&dir.join("lib")).unwrap();
        ingest(&mut store, "mac", &hist, 1, &[]).unwrap();
        write_history(
            &hist,
            &[
                (1, "first stored prompt text here"),
                (2, "second stored prompt text here"),
                (3, "a third prompt that is new today"),
            ],
        );
        let (prompts, report) = preview(Some(&store), "mac", &hist, &[]).unwrap();
        assert_eq!(prompts.len(), 3);
        assert_eq!((report.new, report.rows_seen), (1, 3));
        assert_eq!(
            store.live_prompts().unwrap().len(),
            2,
            "nothing was written"
        );
        let (prompts, _) = preview(None, "mac", &hist, &[]).unwrap();
        assert_eq!(prompts.len(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
