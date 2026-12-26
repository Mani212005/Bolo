//! The library's JSON API. One function maps a request to a response; the socket
//! server and the tests both call it. Every route is the thin edge of a `Library`
//! or `Engine` method, so a screen is one call.

use super::embed::{free_bytes, model_work_allowed, MIN_FREE_BYTES};
use super::engine::{local_day, DAY};
use super::owner::{ActionRequest, Origin};
use super::search::parse_query;
use super::types::PromptId;
use super::{now_secs, Library};
use serde_json::{json, Value};
use std::sync::Arc;

pub struct ApiResponse {
    pub status: u16,
    pub body: Value,
}

fn ok(body: Value) -> ApiResponse {
    ApiResponse { status: 200, body }
}

fn err(status: u16, msg: impl std::fmt::Display) -> ApiResponse {
    ApiResponse {
        status,
        body: json!({ "error": msg.to_string() }),
    }
}

fn percent_decode(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match (
                    (b[i + 1] as char).to_digit(16),
                    (b[i + 2] as char).to_digit(16),
                ) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

fn query_num(query: &str, key: &str, default: usize) -> usize {
    query_param(query, key)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub fn handle(lib: &Arc<Library>, method: &str, url: &str, body: &[u8]) -> ApiResponse {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let path = path.trim_end_matches('/');
    match route(lib, method, path, query, body) {
        Ok(r) => r,
        Err(e) => err(500, format!("{e:#}")),
    }
}

fn route(
    lib: &Arc<Library>,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
) -> anyhow::Result<ApiResponse> {
    let now = now_secs();
    let json_body = || -> Result<Value, ApiResponse> {
        if body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(body).map_err(|e| err(400, format!("bad JSON body: {e}")))
    };
    Ok(match (method, path) {
        ("GET", "/status") => ok(status(lib)?),
        ("POST", "/sync") => {
            let v = match json_body() {
                Ok(v) => v,
                Err(r) => return Ok(r),
            };
            if v["dry_run"].as_bool() == Some(true) {
                let report = super::dry_run(&lib.cfg)?;
                ok(json!({ "dry_run": true, "report": report }))
            } else {
                let started = lib.start_sync(super::SyncOptions {
                    scheduled: v["scheduled"].as_bool() == Some(true),
                });
                ok(json!({ "started": started, "running": true }))
            }
        }
        ("GET", "/direction") => ok(serde_json::to_value(
            lib.engine().direction(now, lib.chapter_rule().gap_secs),
        )?),
        ("GET", "/overview") => {
            let e = lib.engine();
            ok(serde_json::to_value(e.overview(now, 30))?)
        }
        ("GET", p) if p.starts_with("/analysis/") || p.starts_with("/prd/") => {
            let (view, id) = p[1..].split_once('/').expect("route prefix includes slash");
            let e = lib.engine();
            let seals = lib.with_store(|s| s.seals())?;
            match e.project_story(&percent_decode(id), &seals, lib.chapter_rule(), now) {
                Some(story) => {
                    let analysis = e.analyze_project(&story, now);
                    if view == "prd" {
                        ok(json!({ "markdown": super::prd::render(&story, &analysis) }))
                    } else {
                        ok(serde_json::to_value(analysis)?)
                    }
                }
                None => err(404, "no such project"),
            }
        }
        ("GET", p) if p.starts_with("/project/") => {
            let id = percent_decode(&p["/project/".len()..]);
            let e = lib.engine();
            let seals = lib.with_store(|s| s.seals())?;
            match e.project_story(&id, &seals, lib.chapter_rule(), now) {
                Some(story) => ok(serde_json::to_value(story)?),
                None => err(404, "no such project"),
            }
        }
        ("GET", p) if p.starts_with("/prompt/") => {
            let Some(id) = PromptId::parse(&p["/prompt/".len()..]) else {
                return Ok(err(400, "bad prompt id"));
            };
            match lib.engine().prompt_view(&id) {
                Some(v) => ok(serde_json::to_value(v)?),
                None => err(404, "no such prompt"),
            }
        }
        ("GET", "/inbox") => {
            let e = lib.engine();
            let limit = query_num(query, "limit", 60).clamp(1, 200);
            match query_param(query, "mode").as_deref().unwrap_or("low") {
                "candidates" => {
                    let thr = if e.vectors.starts_with("ollama") {
                        0.6
                    } else {
                        0.45
                    };
                    ok(
                        json!({ "mode": "candidates", "clusters": e.candidate_clusters(thr, limit), "missing": e.missing_projects() }),
                    )
                }
                "gold" => {
                    let sample = lib.gold_sample()?;
                    let items = e.gold_items(&sample);
                    let done = items.iter().filter(|i| i.done).count();
                    let todo: Vec<_> = items.iter().filter(|i| !i.done).take(limit).collect();
                    ok(json!({ "mode": "gold", "total": items.len(), "done": done, "items": todo }))
                }
                _ => {
                    let days = query_num(query, "days", 30) as u64;
                    let items = e.low_confidence(now, days, limit);
                    let total = e.low_confidence(now, days, usize::MAX).len();
                    ok(json!({ "mode": "low", "days": days, "total": total, "items": items }))
                }
            }
        }
        ("POST", "/action") => {
            let v = match json_body() {
                Ok(v) => v,
                Err(r) => return Ok(r),
            };
            let origin = Origin::parse(v["origin"].as_str().unwrap_or("inbox"));
            let req: ActionRequest = match serde_json::from_value(v) {
                Ok(r) => r,
                Err(e) => return Ok(err(400, format!("bad action: {e}"))),
            };
            match lib.apply(req, origin) {
                Ok(effect) => ok(serde_json::to_value(effect)?),
                Err(e) => err(400, format!("{e:#}")),
            }
        }
        ("GET", "/search") => {
            let raw = query_param(query, "q").unwrap_or_default();
            let q = parse_query(&raw);
            let hits = lib.search(&q, 40)?;
            ok(json!({ "q": raw, "hits": hits }))
        }
        ("POST", "/focus") => {
            let v = match json_body() {
                Ok(v) => v,
                Err(r) => return Ok(r),
            };
            lib.focus(v["on"].as_bool().unwrap_or(false))?;
            ok(json!({ "ok": true }))
        }
        ("GET", "/eval") => {
            let (report, _) = lib.eval(false)?;
            ok(serde_json::to_value(report)?)
        }
        ("POST", "/eval") => {
            let v = match json_body() {
                Ok(v) => v,
                Err(r) => return Ok(r),
            };
            let (report, tuned) = lib.eval(v["tune"].as_bool() == Some(true))?;
            ok(json!({ "report": report, "tuned": tuned }))
        }
        (
            _,
            "/status" | "/sync" | "/overview" | "/direction" | "/inbox" | "/action" | "/search"
            | "/focus" | "/eval",
        ) => err(405, "method not allowed"),
        _ => err(404, "not found"),
    })
}

fn status(lib: &Arc<Library>) -> anyhow::Result<Value> {
    let e = lib.engine();
    let free = free_bytes(&lib.paths.dir);
    let (last_sync, scan, counts, tuned) = lib.with_store(|s| {
        Ok((
            s.meta("last_sync")?.and_then(|v| v.parse::<u64>().ok()),
            s.last_scan(super::SOURCE)?,
            s.count_by_state()?,
            s.meta("weights")?.is_some(),
        ))
    })?;
    let st = lib.sync_state.lock().unwrap();
    Ok(json!({
        "state": "ready",
        "enabled": lib.cfg.enabled,
        "prompts": e.corpus.prompts.len(),
        "erased": counts[1] + counts[2],
        "ignored": counts[3],
        "projects": e.registry().projects.iter().filter(|p| p.role == super::registry::Role::Work).count(),
        "registry_configured": lib.paths.registry.is_some() || lib.paths.firstmate_home.is_some(),
        "owner_pins": e.owner.pin_count(),
        "vectors": e.vectors,
        "embedder": lib.cfg.embedder,
        "weights_tuned": tuned,
        "last_sync": last_sync,
        "last_scan": scan.map(|(at, outcome, rows)| json!({ "at": at, "outcome": outcome, "rows": rows })),
        "sync": { "running": st.running, "started": st.started, "error": st.error, "last": st.last },
        "disk_free_gib": free.map(|f| (f as f64 / 1073741824.0 * 10.0).round() / 10.0),
        "disk_needed_gib": MIN_FREE_BYTES as f64 / 1073741824.0,
        "model_work": match model_work_allowed(free) { Ok(()) => "allowed".to_string(), Err(why) => why },
        "today": local_day(now_secs()),
        "day_secs": DAY,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::SyncOptions;
    use super::*;
    use crate::config::LibraryConfig;

    pub(crate) fn scratch(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "bl-{tag}-{}-{}",
            std::process::id(),
            nanos % 1_000_000
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A library over a synthetic history in a scratch directory (never the real one).
    /// Timestamps are shifted so the newest prompt is "just now".
    pub(crate) fn synthetic_library(tag: &str, n: usize) -> (Arc<Library>, std::path::PathBuf) {
        let root = scratch(tag);
        let routers = super::super::write_demo(&root, 42, n).unwrap();
        let cfg = LibraryConfig {
            enabled: true,
            registry: root.join("projects.md").to_string_lossy().to_string(),
            history: root.join("history.jsonl").to_string_lossy().to_string(),
            dir: root.join("lib").to_string_lossy().to_string(),
            routers,
            ..LibraryConfig::default()
        };
        let lib = Arc::new(Library::open(&cfg).unwrap());
        (lib, root)
    }

    fn get(lib: &Arc<Library>, url: &str) -> Value {
        let r = handle(lib, "GET", url, b"");
        assert_eq!(r.status, 200, "{url}: {}", r.body);
        r.body
    }

    fn post(lib: &Arc<Library>, url: &str, body: Value) -> ApiResponse {
        handle(lib, "POST", url, body.to_string().as_bytes())
    }

    #[test]
    fn firstmate_evidence_is_read_only_and_story_actions_survive_reopening() {
        use std::fs;

        let root = scratch("slice2");
        let home = root.join("firstmate");
        let data = home.join("data");
        fs::create_dir_all(data.join("alder-station-task")).unwrap();
        let registry = "- Alder Station [active] - A volunteer harbor registry\n- Bloc Geo [active] - Terrain\n- Bloc CRM [active] - Contacts\n";
        fs::write(data.join("projects.md"), registry).unwrap();
        let weak = "Consolidate the cobalt ceramic inventory ledger entries.";
        let brief = format!("## Captain's intent\n{weak}\n\n## Firstmate spec\nKeep this outside the brief intent.\n");
        fs::write(data.join("alder-station-task/brief.md"), &brief).unwrap();
        let backlog = "# Backlog\n## Priorities\n- [ ] alder-station-task - inventory (captain-hold: clarify dates)\n  Captain decision:\n  Answer: Keep the audit trail verbatim.\n- [ ] bloc-task - ambiguous\n  Captain answer: Do not guess the Bloc project.\n";
        fs::write(data.join("backlog.md"), backlog).unwrap();
        let archive = "## Done 2026-11-30\n- [x] alder-station-delivered - complete\n";
        fs::write(data.join("done-archive.md"), archive).unwrap();
        fs::create_dir_all(data.join("alder-station-delivered")).unwrap();
        fs::write(data.join("alder-station-delivered/brief.md"), &brief).unwrap();
        fs::create_dir_all(data.join("alder-station-external")).unwrap();
        fs::write(root.join("external.md"), &brief).unwrap();
        std::os::unix::fs::symlink(
            root.join("external.md"),
            data.join("alder-station-external/brief.md"),
        )
        .unwrap();
        let rules = "- Prioritize Alder Station for the review.\n";
        fs::write(data.join("captain.md"), rules).unwrap();
        let history = root.join("history.jsonl");
        let cfg = LibraryConfig {
            enabled: true,
            history: history.to_string_lossy().to_string(),
            dir: root.join("lib").to_string_lossy().to_string(),
            firstmate_home: home.to_string_lossy().to_string(),
            chapter_min: 1,
            chapter_cap: 2,
            ..LibraryConfig::default()
        };
        let decision_text =
            "For Alder Station, let's export PDF instead of PNG because café printers need it.";
        let undecided_text = "For Alder Station, let's add tide station filters.";
        let intent_text = "For Alder Station, our goal is to publish harbor alerts.";
        let now = now_secs();
        let rows = [
            (
                now - 12_000,
                "For Alder Station, our goal is to archive weekly tide tables.",
            ),
            (now - 11_000, decision_text),
            (now - 10_000, undecided_text),
            (now - 6000, intent_text),
            (now - 60, weak),
        ];
        let jsonl: String = rows.iter().enumerate().map(|(i, (ts, text))| {
            format!("{}\n", json!({"id": format!("rec_{i}"), "ts": ts, "kind": "dictation", "text": text, "duration_s": 12.0}))
        }).collect();
        fs::write(&history, &jsonl).unwrap();

        let lib = Arc::new(Library::open(&cfg).unwrap());
        lib.sync(SyncOptions::default()).unwrap();
        let engine = lib.engine();
        let pi = engine.corpus.prompts.len() - 1;
        assert_eq!(
            engine.labelled.segs[pi][0].label.project(),
            Some("alder-station")
        );
        assert!(super::super::engine::Engine::needs_review(
            &engine.labelled.segs[pi][0]
        ));
        assert_eq!(
            engine
                .corpus
                .firstmate_links
                .iter()
                .filter(|link| link.prompt == pi && link.is_example())
                .count(),
            2
        );
        assert!(!engine
            .corpus
            .firstmate
            .tasks
            .contains_key("alder-station-external"));
        let direction = get(&lib, "/direction");
        assert_eq!(direction["sessions"].as_array().unwrap().len(), 3);
        let latest_long = &direction["sessions"][2];
        assert_eq!(latest_long["prompts"], 3);
        let time = &latest_long["activity"]["project:alder-station"];
        assert_eq!(time["speech_seconds"], 36.0);
        assert!((time["attention_minutes"].as_f64().unwrap() - (2000.0 / 60.0)).abs() < 1e-8);
        assert_eq!(direction["priorities"][0]["project"], "alder-station");

        let story = get(&lib, "/analysis/alder-station");
        assert_eq!(story["current"]["purpose"]["text"], intent_text);
        assert!(story["original"]["purpose"]["text"]
            .as_str()
            .unwrap()
            .contains("archive weekly tide tables"));
        assert!(story["drift"].as_array().unwrap().len() >= 2);
        assert!(story["insights"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["title"] == "Linked task was held"));
        let decisions = story["decisions"].as_array().unwrap();
        let answer = decisions.iter().find(|d| d["kind"] == "answer").unwrap();
        assert_eq!(answer["text"], "Keep the audit trail verbatim.");
        assert_eq!(answer["reason"]["kind"], "unstated");
        let d = decisions
            .iter()
            .find(|d| d["text"] == decision_text)
            .unwrap();
        let reason = &d["reason"]["value"];
        assert_eq!(d["reason"]["kind"], "stated");
        let start = reason["start"].as_u64().unwrap() as usize;
        let end = reason["end"].as_u64().unwrap() as usize;
        assert_eq!(&decision_text[start..end], reason["text"]);
        assert_eq!(reason["text"], "café printers need it.");
        let target = decisions
            .iter()
            .find(|d| d["text"] == undecided_text)
            .unwrap()["id"]
            .clone();
        assert_eq!(
            post(
                &lib,
                "/action",
                json!({"type":"note_decision","decision":target,"text":"Volunteer request."})
            )
            .status,
            200
        );
        let dismiss = post(
            &lib,
            "/action",
            json!({"type":"dismiss_decision","decision":target}),
        );
        assert_eq!(dismiss.status, 200);
        drop(lib);

        let lib = Arc::new(Library::open(&cfg).unwrap());
        let story = get(&lib, "/analysis/alder-station");
        assert!(story["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["id"] != target));
        assert_eq!(
            post(
                &lib,
                "/action",
                json!({"type":"retract","action":dismiss.body["ids"][0]})
            )
            .status,
            200
        );
        let story = get(&lib, "/analysis/alder-station");
        let noted = story["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == target)
            .unwrap();
        assert_eq!(
            noted["reason"],
            json!({"kind":"owner","value":"Volunteer request."})
        );
        let actions_before = lib.with_store(|s| Ok(s.actions()?.len())).unwrap();
        let export = get(&lib, "/prd/alder-station");
        let md = export["markdown"].as_str().unwrap();
        for expected in [
            "# Alder Station - PRD",
            "## Sources",
            "café printers need it.",
            "Volunteer request.",
        ] {
            assert!(md.contains(expected), "{expected}");
        }
        assert!(!md.contains("Keep the audit trail verbatim."));
        assert_eq!(
            super::super::prd::export(&cfg, "Alder Station").unwrap(),
            md
        );
        assert_eq!(
            lib.with_store(|s| Ok(s.actions()?.len())).unwrap(),
            actions_before
        );
        assert!(!root.join("PRD.md").exists());
        assert_eq!(
            fs::read_to_string(data.join("projects.md")).unwrap(),
            registry
        );
        assert_eq!(
            fs::read_to_string(data.join("alder-station-task/brief.md")).unwrap(),
            brief
        );
        assert_eq!(fs::read_to_string(data.join("captain.md")).unwrap(), rules);
        assert_eq!(
            fs::read_to_string(data.join("backlog.md")).unwrap(),
            backlog
        );
        assert_eq!(
            fs::read_to_string(data.join("done-archive.md")).unwrap(),
            archive
        );
        assert_eq!(fs::read_to_string(history).unwrap(), jsonl);
        fs::remove_dir_all(root).unwrap();
    }

    /// Opens a library over an invented Firstmate home and history.
    fn with_firstmate(
        name: &str,
        registry: &str,
        briefs: &[(&str, &str)],
        backlog: &str,
        prompts: &[&str],
        exclude: &[&str],
    ) -> (std::path::PathBuf, Arc<Library>) {
        use std::fs;
        let root = scratch(name);
        let data = root.join("firstmate/data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("projects.md"), registry).unwrap();
        fs::write(data.join("backlog.md"), backlog).unwrap();
        for (id, intent) in briefs {
            fs::create_dir_all(data.join(id)).unwrap();
            let brief = format!("## Captain's intent\n{intent}\n");
            fs::write(data.join(id).join("brief.md"), brief).unwrap();
        }
        let now = now_secs();
        let jsonl: String = prompts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let ts = now - 60 * (prompts.len() - i) as u64;
                format!(
                    "{}\n",
                    json!({"id": format!("rec_{i}"), "ts": ts, "kind": "dictation", "text": text})
                )
            })
            .collect();
        fs::write(root.join("history.jsonl"), jsonl).unwrap();
        let cfg = LibraryConfig {
            enabled: true,
            history: root.join("history.jsonl").to_string_lossy().to_string(),
            dir: root.join("lib").to_string_lossy().to_string(),
            firstmate_home: root.join("firstmate").to_string_lossy().to_string(),
            firstmate_exclude: exclude.iter().map(|s| s.to_string()).collect(),
            ..LibraryConfig::default()
        };
        let lib = Arc::new(Library::open(&cfg).unwrap());
        lib.sync(SyncOptions::default()).unwrap();
        (root, lib)
    }

    #[test]
    fn a_task_prefix_is_ignored_only_when_the_settings_exclude_it() {
        let registry = "- Bloc [active] - Climbing gym bookings\n- Bloc Geo [active] - Terrain\n";
        let backlog = "- [ ] bloc-hours - hours\n  Captain answer: Open at seven.\n- [ ] bloc-geo-tiles - tiles\n  Captain answer: Tiles stay public.\n";
        for (name, exclude, bloc_answers) in [("all", &[][..], 1), ("excluded", &["Bloc"][..], 0)] {
            let (root, lib) =
                with_firstmate(name, registry, &[], backlog, &["For Bloc, hi."], exclude);
            let answers = |project: &str| {
                get(&lib, &format!("/analysis/{project}"))["decisions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|d| d["kind"] == "answer")
                    .count()
            };
            assert_eq!(answers("bloc"), bloc_answers, "{name}");
            assert_eq!(answers("bloc-geo"), 1, "{name}: a longer name still counts");
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn insights_never_quote_a_prompt_of_another_project() {
        let registry = "- Alder Station [active] - A volunteer harbor registry\n- Bramble [active] - Garden planner\n";
        let words = "Consolidate the cobalt ceramic inventory ledger entries";
        let (root, lib) = with_firstmate(
            "foreign",
            registry,
            &[("alder-station-ledger", words)],
            "- [ ] alder-station-ledger - ledger (captain-hold: dates)\n",
            &[
                "For Alder Station, publish the harbor alerts.",
                &format!("{words} before Friday."),
            ],
            &[],
        );
        let held = |project: &str| {
            let a = get(&lib, &format!("/analysis/{project}"));
            a["insights"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| i["title"] == "Linked task was held")
                .count()
        };
        assert_eq!(held("alder-station"), 1, "the brief is linked at first");
        let engine = lib.engine();
        let p = &engine.corpus.prompts[1];
        let span = p.spans[0];
        let moved = post(
            &lib,
            "/action",
            json!({"type":"assign","prompt":p.row.id,"start":span.start,"end":span.end,"label":"project:bramble","origin":"browse"}),
        );
        assert_eq!(moved.status, 200, "{:?}", moved.body);
        assert_eq!(held("alder-station"), 0, "that prompt is about Bramble now");
        assert_eq!(held("bramble"), 0, "and the task never was");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_story_names_what_keeps_coming_back() {
        let registry = "- Alder Station [active] - A volunteer harbor registry\n";
        let (root, lib) = with_firstmate(
            "topics",
            registry,
            &[("alder-station-map", "Paint the harbor map in dark green")],
            "- [x] alder-station-map - map (done 2099-01-01)\n",
            &[
                "Alder Station needs reminder emails before every tide.",
                "For Alder Station, let's drop the club code.",
                "The reminder emails from Alder Station went out twice, please fix it.",
                "In Alder Station the harbor map is hard to see.",
                "In Alder Station, let's paint the harbor map dark green.",
                "Alder Station reminder email again, still sent twice.",
            ],
            &[],
        );
        let a = get(&lib, "/analysis/alder-station");
        let topics = a["topics"].as_array().unwrap();
        let seen: Vec<_> = topics
            .iter()
            .map(|t| (t["name"].as_str().unwrap(), t["segments"].as_u64().unwrap()))
            .collect();
        assert_eq!(
            seen,
            [("Reminder emails", 3), ("Harbor map", 2)],
            "the club code came up once, so it is no topic"
        );
        assert_eq!(topics[0]["status"], "Active");
        assert_eq!(topics[1]["status"], "Delivered");
        let decisions = a["decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), 2);
        assert!(
            decisions.iter().all(|d| d["supersedes"].is_null()),
            "sharing the project's name does not make one replace the other"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_chapter_summary_leaves_out_a_sentence_that_was_taken_back() {
        let registry = "- Alder Station [active] - A volunteer harbor registry\n";
        let text = "For Alder Station, make the export a CSV file. No, wait, use Excel for the export because the treasurer has it.";
        let (root, lib) = with_firstmate("summary", registry, &[], "", &[text], &[]);
        let story = get(&lib, "/project/alder-station");
        let summary = story["chapters"][0]["summary"].as_array().unwrap();
        assert_eq!(summary.len(), 1, "{summary:?}");
        assert!(summary[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("No, wait, use Excel"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_prd_holds_every_note_the_owner_wrote() {
        let registry = "- Alder Station [active] - A volunteer harbor registry\n";
        let (root, lib) = with_firstmate(
            "notes",
            registry,
            &[],
            "- [ ] alder-station-hours - hours\n  Captain answer: Open at seven.\n",
            &[
                "For Alder Station, let's export PDF because the printers need it.",
                "For Alder Station, let's add tide filters.",
            ],
            &[],
        );
        let decisions = get(&lib, "/analysis/alder-station")["decisions"].clone();
        let decisions = decisions.as_array().unwrap();
        assert_eq!(
            decisions.len(),
            3,
            "a stated reason, no reason, a recorded answer"
        );
        for (i, d) in decisions.iter().enumerate() {
            let note = json!({"type":"note_decision","decision":d["id"],"text":format!("Owner note {i}.")});
            assert_eq!(post(&lib, "/action", note).status, 200);
        }
        let prd = get(&lib, "/prd/alder-station");
        let md = prd["markdown"].as_str().unwrap();
        for i in 0..3 {
            assert!(
                md.contains(&format!("Owner note {i}.")),
                "note {i} is missing:\n{md}"
            );
        }
        assert!(!md.contains("Open at seven."), "recorded answers stay out");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn percent_decoding_handles_plus_escapes_and_stray_percent() {
        assert_eq!(percent_decode("a+b%20c%2Fd"), "a b c/d");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        assert_eq!(
            query_param("a=1&q=hello%20world", "q").as_deref(),
            Some("hello world")
        );
        assert_eq!(query_num("limit=7", "limit", 3), 7);
        assert_eq!(query_num("limit=x", "limit", 3), 3);
    }

    #[test]
    fn a_dry_run_reports_and_writes_nothing_then_a_sync_fills_the_library() {
        let (lib, root) = synthetic_library("sync", 120);
        let before = lib.with_store(|s| Ok(s.live_prompts()?.len())).unwrap();
        assert_eq!(before, 0);
        let r = post(&lib, "/sync", json!({"dry_run": true}));
        assert_eq!(r.status, 200);
        let rep = &r.body["report"];
        assert_eq!(rep["prompts"], 120);
        assert_eq!(rep["ingest"]["new"], 120);
        assert!(rep["summary"]["recent_review"].is_number());
        assert_eq!(
            lib.with_store(|s| Ok(s.live_prompts()?.len())).unwrap(),
            0,
            "dry run stored nothing"
        );
        let report = lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(report.ingest.new, 120);
        assert_eq!(report.prompts, 120);
        let st = get(&lib, "/status");
        assert_eq!(st["prompts"], 120);
        assert_eq!(st["state"], "ready");
        assert!(st["last_sync"].is_number());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_keep_their_source_and_reconcile_each_snapshot_independently() {
        use std::fs;

        let (lib, root) = synthetic_library("import", 40);
        let imports = lib.paths.imports();
        fs::create_dir(&imports).unwrap();
        let linux = imports.join("linux-fleet.jsonl");
        let spare = imports.join("spare.jsonl");
        let ts = now_secs();
        let lines: Vec<_> = (0..25)
            .map(|i| {
                json!({
                    "id": format!("linux-{i}"),
                    "ts": ts - i,
                    "kind": "dictation",
                    "text": format!("Imported fleet prompt number {i}."),
                })
            })
            .map(|row| format!("{row}\n"))
            .collect();
        // Duplicate one row within the snapshot. The same row from a different
        // machine uses a different prompt ID.
        fs::write(&linux, lines.concat() + &lines[0]).unwrap();
        fs::write(&spare, &lines[0]).unwrap();
        // An import Bolo may not open. (Bytes that are not UTF-8 no longer
        // make one unreadable: each line is decoded on its own.)
        let unreadable = imports.join("unreadable.jsonl");
        fs::write(&unreadable, &lines[2]).unwrap();
        fs::set_permissions(
            &unreadable,
            std::os::unix::fs::PermissionsExt::from_mode(0o000),
        )
        .unwrap();
        fs::write(imports.join("upload.part"), &lines[1]).unwrap();
        std::os::unix::fs::symlink(&spare, imports.join("linked.jsonl")).unwrap();
        post(&lib, "/focus", json!({"on": true}));

        let preview = post(&lib, "/sync", json!({"dry_run": true}));
        assert_eq!(preview.status, 200);
        assert_eq!(preview.body["report"]["ingest"]["new"], 66);
        assert!(preview.body["report"]["ingest"]["reset"]
            .as_str()
            .unwrap()
            .contains("import:unreadable: could not read import"));
        assert_eq!(get(&lib, "/status")["prompts"], 0);
        let sync = || lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(sync().ingest.new, 66);
        assert_eq!(sync().ingest.new, 0);

        let prompt = |source, i: usize| {
            let id = PromptId::derive_with_row_id(
                source,
                Some(&format!("linux-{i}")),
                ts - i as u64,
                &format!("Imported fleet prompt number {i}."),
            );
            format!("/prompt/{id}")
        };
        let linux_first = prompt("import:linux-fleet", 0);
        let spare_first = prompt("import:spare", 0);
        assert_eq!(get(&lib, &linux_first)["source"], "import:linux-fleet");
        assert_eq!(get(&lib, &spare_first)["source"], "import:spare");

        fs::write(&linux, lines[1..].concat() + "{partially written").unwrap();
        for _ in 0..2 {
            let report = sync();
            assert_eq!(report.ingest.purged, 0);
            assert!(report.ingest.reset.unwrap().contains("unreadable rows"));
        }
        assert_eq!(get(&lib, &linux_first)["source"], "import:linux-fleet");

        fs::write(&linux, lines[1..].concat()).unwrap();
        assert_eq!(sync().ingest.newly_absent, 1);
        assert_eq!(sync().ingest.purged, 1);
        assert_eq!(handle(&lib, "GET", &linux_first, b"").status, 404);
        assert_eq!(get(&lib, &spare_first)["source"], "import:spare");

        fs::write(&linux, &lines[24]).unwrap();
        let report = sync();
        assert!(report.ingest.reset.unwrap().contains("import:linux-fleet"));
        assert_eq!(sync().prompts, 65);
        fs::remove_file(&linux).unwrap();
        let report = sync();
        assert!(report
            .ingest
            .reset
            .unwrap()
            .contains("history file is gone"));
        assert_eq!(sync().prompts, 65);
        assert_eq!(
            get(&lib, &prompt("import:linux-fleet", 1))["source"],
            "import:linux-fleet"
        );
        assert_eq!(get(&lib, &spare_first)["source"], "import:spare");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn overview_prompt_project_inbox_and_search_screens_answer() {
        let (lib, root) = synthetic_library("screens", 160);
        lib.sync(SyncOptions::default()).unwrap();
        let ov = get(&lib, "/overview");
        assert_eq!(ov["prompts"], 160);
        let projects = ov["projects"].as_array().unwrap();
        assert!(projects.len() >= 12);
        let busy = projects
            .iter()
            .max_by_key(|p| p["prompts"].as_u64().unwrap())
            .unwrap();
        assert!(busy["prompts"].as_u64().unwrap() >= 5);
        assert_eq!(busy["spark"].as_array().unwrap().len(), 12);
        // a project page has chapters whose prompts add up
        let id = busy["id"].as_str().unwrap();
        let story = get(&lib, &format!("/project/{id}"));
        let in_chapters: u64 = story["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["prompts"].as_u64().unwrap())
            .sum();
        assert_eq!(in_chapters, story["prompts"].as_u64().unwrap());
        // a prompt view slices back to its text
        let first = &story["chapters"][0]["entries"][0]["prompt"];
        let pv = get(&lib, &format!("/prompt/{}", first.as_str().unwrap()));
        let text = pv["text"].as_str().unwrap();
        for seg in pv["segments"].as_array().unwrap() {
            let (s, e) = (
                seg["start"].as_u64().unwrap() as usize,
                seg["end"].as_u64().unwrap() as usize,
            );
            assert_eq!(&text[s..e], seg["text"].as_str().unwrap());
        }
        // the inbox lists only unpinned, unsure segments, most urgent first
        let inbox = get(&lib, "/inbox?mode=low&days=36500&limit=500");
        let items = inbox["items"].as_array().unwrap();
        assert!(!items.is_empty());
        let conf = |i: &Value| i["confidence"].as_f64().unwrap();
        assert!(items
            .iter()
            .all(|i| conf(i) < 0.8 || i["label"] == "unfiled"));
        let first_band1 = items
            .iter()
            .position(|i| conf(i) >= 0.5 && i["label"] != "unfiled");
        if let Some(k) = first_band1 {
            assert!(
                items[..k]
                    .iter()
                    .all(|i| conf(i) < 0.5 || i["label"] == "unfiled"),
                "band 0 comes before band 1"
            );
        }
        // search finds a word that is in the corpus
        let hits = get(&lib, "/search?q=checkout");
        assert!(!hits["hits"].as_array().unwrap().is_empty());
        // every hit is about what was asked: no filler matches past the real ones
        let hits = get(&lib, "/search?q=checkout%20totals");
        let hits = hits["hits"].as_array().unwrap();
        assert!(!hits.is_empty());
        for h in hits {
            let t = h["text"].as_str().unwrap().to_lowercase();
            assert!(
                t.contains("checkout") || t.contains("total"),
                "unrelated hit: {t}"
            );
        }
        let none = get(&lib, "/search?q=xylophone%20quartet%20rehearsal");
        assert!(none["hits"].as_array().unwrap().is_empty());
        let gold = get(&lib, "/inbox?mode=gold");
        assert_eq!(gold["mode"], "gold");
        assert!(gold["total"].as_u64().unwrap() >= 20);
        let cands = get(&lib, "/inbox?mode=candidates");
        assert!(cands["clusters"].is_array());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_correction_pins_the_segment_retains_it_and_undo_restores_the_old_label() {
        let (lib, root) = synthetic_library("correct", 160);
        lib.sync(SyncOptions::default()).unwrap();
        let inbox = get(&lib, "/inbox?mode=low&days=36500&limit=1");
        let item = inbox["items"][0].clone();
        let pid = item["prompt"].as_str().unwrap().to_string();
        let (start, end) = (
            item["start"].as_u64().unwrap(),
            item["end"].as_u64().unwrap(),
        );
        let before_label = item["label"].as_str().unwrap().to_string();
        let target = if before_label == "project:tidepool" {
            "project:orchard"
        } else {
            "project:tidepool"
        };
        let r = post(
            &lib,
            "/action",
            json!({"type": "assign", "prompt": pid, "start": start, "end": end, "label": target, "origin": "inbox"}),
        );
        assert_eq!(r.status, 200, "{}", r.body);
        let id = r.body["ids"][0].as_i64().unwrap();
        let pv = get(&lib, &format!("/prompt/{pid}"));
        let seg = pv["segments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["start"] == start)
            .unwrap();
        assert_eq!(seg["label"], target);
        assert_eq!(seg["confidence"], 1.0);
        assert_eq!(seg["owner_action"], id);
        assert_eq!(seg["why"][0], "you labelled this");
        // it left the inbox
        let again = get(&lib, "/inbox?mode=low&days=36500&limit=500");
        assert!(again["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| !(i["prompt"] == pid.as_str() && i["start"] == start)));
        // undo is a new log entry, and the old label comes back
        let r = post(&lib, "/action", json!({"type": "undo"}));
        assert_eq!(r.status, 200, "{}", r.body);
        let pv = get(&lib, &format!("/prompt/{pid}"));
        let seg = pv["segments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["start"] == start)
            .unwrap();
        assert_eq!(seg["label"], before_label);
        assert_eq!(
            lib.with_store(|s| Ok(s.actions()?.len())).unwrap(),
            2,
            "the log kept both entries"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bad_actions_are_refused_with_a_reason_and_change_nothing() {
        let (lib, root) = synthetic_library("refuse", 60);
        lib.sync(SyncOptions::default()).unwrap();
        let pid = lib.engine().corpus.prompts[0].row.id.hex();
        let len = lib.engine().corpus.prompts[0].row.text.len();
        for (body, needle) in [
            (
                json!({"type": "assign", "prompt": pid, "start": 0, "end": len + 5, "label": "general"}),
                "valid range",
            ),
            (
                json!({"type": "assign", "prompt": pid, "start": 5, "end": 5, "label": "general"}),
                "valid range",
            ),
            (
                json!({"type": "assign", "prompt": pid, "start": 0, "end": 5, "label": "project:nope"}),
                "unknown project",
            ),
            (
                json!({"type": "assign", "prompt": pid, "start": 0, "end": 5, "label": "unfiled"}),
                "Unfiled",
            ),
            (
                json!({"type": "assign", "prompt": "00".repeat(16), "start": 0, "end": 5, "label": "general"}),
                "no such prompt",
            ),
            (
                json!({"type": "create_project", "name": "  ", "description": ""}),
                "name",
            ),
            (
                json!({"type": "create_project", "name": "Tidepool", "description": ""}),
                "already exists",
            ),
            (
                json!({"type": "merge_project", "from": "a", "into": "a"}),
                "merge",
            ),
            (json!({"type": "retract", "action": 999}), "does not exist"),
            (json!({"type": "undo"}), "nothing to undo"),
        ] {
            let r = post(&lib, "/action", body.clone());
            assert_eq!(r.status, 400, "{body}: {}", r.body);
            assert!(
                r.body["error"].as_str().unwrap().contains(needle),
                "{body}: {}",
                r.body
            );
        }
        assert_eq!(post(&lib, "/action", json!({"type": "bogus"})).status, 400);
        assert_eq!(handle(&lib, "POST", "/action", b"{not json").status, 400);
        assert_eq!(lib.with_store(|s| Ok(s.actions()?.len())).unwrap(), 0);
        assert_eq!(handle(&lib, "GET", "/nope", b"").status, 404);
        assert_eq!(handle(&lib, "DELETE", "/status", b"").status, 405);
        assert_eq!(handle(&lib, "GET", "/prompt/not-hex", b"").status, 400);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn marking_text_noise_drops_it_and_forget_erases_the_prompt_for_good() {
        let (lib, root) = synthetic_library("noise", 80);
        lib.sync(SyncOptions::default()).unwrap();
        let e = lib.engine();
        let p = e
            .corpus
            .prompts
            .iter()
            .find(|p| p.spans.len() >= 2)
            .unwrap();
        let (pid, text) = (p.row.id, p.row.text.clone());
        let first = p.spans[0];
        let sentence = first.slice(&text).to_string();
        let r = post(
            &lib,
            "/action",
            json!({"type": "assign", "prompt": pid.hex(), "start": first.start, "end": first.end, "label": "noise"}),
        );
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.body["note"].as_str().unwrap().contains("dropped"));
        let stored = lib
            .with_store(|s| Ok(s.prompt_by_id(&pid)?.unwrap()))
            .unwrap();
        assert!(
            !stored.text.contains(&sentence),
            "the Noise text is gone from the store"
        );
        assert_eq!(stored.text.len(), text.len());
        let hits = get(
            &lib,
            &format!(
                "/search?q={}",
                sentence
                    .split_whitespace()
                    .take(4)
                    .collect::<Vec<_>>()
                    .join("%20")
            ),
        );
        assert!(hits["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["prompt"] != pid.hex().as_str()
                || !h["text"].as_str().unwrap().contains(&sentence)));
        // a later sync never brings the dropped text back
        lib.sync(SyncOptions::default()).unwrap();
        let stored = lib
            .with_store(|s| Ok(s.prompt_by_id(&pid)?.unwrap()))
            .unwrap();
        assert!(!stored.text.contains(&sentence));
        // forget erases the whole prompt and cannot be undone
        let r = post(
            &lib,
            "/action",
            json!({"type": "forget", "prompt": pid.hex()}),
        );
        assert_eq!(r.status, 200);
        assert_eq!(
            handle(&lib, "GET", &format!("/prompt/{}", pid.hex()), b"").status,
            404
        );
        let forget_id = r.body["ids"][0].as_i64().unwrap();
        let r = post(
            &lib,
            "/action",
            json!({"type": "retract", "action": forget_id}),
        );
        assert_eq!(r.status, 400);
        assert!(r.body["error"]
            .as_str()
            .unwrap()
            .contains("cannot be undone"));
        lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(
            handle(&lib, "GET", &format!("/prompt/{}", pid.hex()), b"").status,
            404,
            "re-sync does not resurrect it"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn creating_a_project_and_an_alias_changes_how_prompts_are_labelled() {
        let (lib, root) = synthetic_library("create", 100);
        lib.sync(SyncOptions::default()).unwrap();
        let r = post(
            &lib,
            "/action",
            json!({"type": "create_project", "name": "Marketing Site", "description": "landing pages and campaigns"}),
        );
        assert_eq!(r.status, 200);
        let ov = get(&lib, "/overview");
        assert!(ov["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "marketing-site" && p["owner_created"] == true));
        let r = post(
            &lib,
            "/action",
            json!({"type": "add_alias", "project": "marketing-site", "text": "mkt site"}),
        );
        assert_eq!(r.status, 200);
        let e = lib.engine();
        assert!(e
            .registry()
            .find("marketing-site")
            .unwrap()
            .extra_aliases
            .contains(&"mkt site".to_string()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dictating_into_the_search_box_is_never_ingested_as_a_prompt() {
        let (lib, root) = synthetic_library("focus", 40);
        lib.sync(SyncOptions::default()).unwrap();
        let before = lib.engine().corpus.prompts.len();
        // the tab reports the box focused, then a dictation lands in Bolo's history
        post(&lib, "/focus", json!({"on": true}));
        let ts = now_secs();
        let history = root.join("history.jsonl");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&history)
            .unwrap();
        use std::io::Write;
        writeln!(f, "{}", json!({"id": "rec_q", "ts": ts, "kind": "dictation", "text": "what did I decide about the harbor chart exporter"})).unwrap();
        post(&lib, "/focus", json!({"on": false}));
        let report = lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(report.ingest.ignored, 1, "{report:?}");
        assert_eq!(lib.engine().corpus.prompts.len(), before);
        // a dictation outside the window is a normal prompt
        writeln!(f, "{}", json!({"id": "rec_r", "ts": ts + 3600, "kind": "dictation", "text": "a perfectly normal prompt about the harbor charts"})).unwrap();
        let report = lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(report.ingest.new, 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_store_is_private_and_a_hosted_model_url_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (lib, root) = synthetic_library("private", 20);
        lib.sync(SyncOptions::default()).unwrap();
        let dir = lib.paths.dir.clone();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for entry in std::fs::read_dir(&dir).unwrap() {
            let m = std::fs::metadata(entry.unwrap().path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(m, 0o600);
        }
        let mut cfg = lib.cfg.clone();
        cfg.embedder = "ollama".into();
        cfg.ollama_url = "https://api.example.com".into();
        assert!(super::super::ollama_for(&cfg).is_err());
        cfg.ollama_url = "http://127.0.0.1:11434".into();
        assert!(super::super::ollama_for(&cfg).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }
}
