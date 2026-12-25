//! `bolo library ...`: the command line side of the prompt library.

use super::{Library, SyncOptions, SyncReport};
use crate::config::Config;
use crate::config_edit::ConfigDoc;
use std::path::Path;
use std::time::Duration;

const USAGE: &str = "usage: bolo library <command>

  enable                   turn the library on in config.toml (shows the Library tab)
  disable                  turn it off again (your data is kept)
  sync [--dry-run]         read local and imported history; --dry-run writes nothing
                           and shows how the labeller would do on your last 30 days
  schedule enable|disable  install or remove the macOS background sync (every 30 min on AC)
  eval [--synthetic] [--tune]
                           measure the labeller against the prompts you labelled in Gold
                           mode (--synthetic: against a generated corpus instead)
  status                   what the library holds and where it stands
  export-actions           print your library actions, one JSON object per line
  prd <project>            print the project’s cited Markdown PRD
  demo <dir>               write an invented history and project list into <dir> and print
                           the [library] settings that use them (to try the tab safely)
  serve                    run the library process (the dashboard starts it for you)";

pub fn run(args: &[String], config_path: &Path) -> anyhow::Result<()> {
    let rest: Vec<&str> = args
        .iter()
        .skip(3)
        .map(String::as_str)
        .filter(|a| *a != "--config")
        .collect();
    let flag = |name: &str| rest.contains(&name);
    match args.get(2).map(String::as_str) {
        Some("enable") => set_enabled(config_path, true),
        Some("disable") => set_enabled(config_path, false),
        Some("serve") => serve(config_path),
        Some("demo") => demo(rest.first().copied()),
        Some("schedule") => match rest.first() {
            Some(&"enable") => super::schedule::configure(true, config_path),
            Some(&"disable") => super::schedule::configure(false, config_path),
            _ => anyhow::bail!("usage: bolo library schedule enable|disable"),
        },
        Some("sync") => {
            let cfg = Config::load(config_path)?;
            sync(&cfg, flag("--dry-run"), flag("--scheduled"))
        }
        Some("eval") => {
            let cfg = Config::load(config_path)?;
            eval(&cfg, flag("--synthetic"), flag("--tune"))
        }
        Some("status") => status(&Config::load(config_path)?),
        Some("export-actions") => export_actions(&Config::load(config_path)?),
        Some("prd") => {
            let project = rest
                .first()
                .filter(|p| !p.starts_with('-'))
                .ok_or_else(|| anyhow::anyhow!("usage: bolo library prd <project>"))?;
            let cfg = Config::load(config_path)?;
            require_enabled(&cfg)?;
            print!("{}", super::prd::export(&cfg.library, project)?);
            Ok(())
        }
        Some("-h" | "--help" | "help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown library command {other:?}\n\n{USAGE}"),
    }
}

fn set_enabled(config_path: &Path, on: bool) -> anyhow::Result<()> {
    let mut doc = ConfigDoc::load(config_path)?;
    doc.set(&["library", "enabled"], on.into());
    doc.save()?;
    if on {
        let cfg = Config::load(config_path)?;
        println!("[library] enabled in {}", config_path.display());
        if cfg.library.registry.is_empty() && cfg.library.firstmate_home.is_empty() {
            println!(
                "[library] no project list set: only projects you create yourself will exist."
            );
            println!("          To use a project list, set `firstmate_home` or `registry` under [library]");
        }
        println!("[library] next: `bolo library sync --dry-run`, then open the Library tab in `bolo settings`.");
    } else {
        println!("[library] disabled; your library data is untouched.");
    }
    Ok(())
}

pub(super) fn require_enabled(cfg: &Config) -> anyhow::Result<()> {
    if !cfg.library.enabled {
        anyhow::bail!("the library is off. Run `bolo library enable` (or set `enabled = true` under [library] in config.toml)");
    }
    Ok(())
}

fn serve(config_path: &Path) -> anyhow::Result<()> {
    let cfg = Config::load(config_path)?;
    require_enabled(&cfg)?;
    let lib = std::sync::Arc::new(Library::open(&cfg.library)?);
    let listener = super::server::bind(&lib.paths.socket())?;
    eprintln!(
        "[library] serving on {} ({} prompts)",
        lib.paths.socket().display(),
        lib.engine().corpus.prompts.len()
    );
    lib.start_sync(SyncOptions::default());
    let idle = Duration::from_secs(cfg.library.idle_minutes.max(1) * 60);
    super::server::run(lib, listener, Some(idle));
    Ok(())
}

fn print_report(r: &SyncReport) {
    let i = &r.ingest;
    println!(
        "history rows read:     {} ({} skipped as unreadable)",
        i.rows_seen, i.skipped
    );
    println!("new prompts:           {}", i.new);
    if i.ignored > 0 {
        println!("ignored (search box):  {}", i.ignored);
    }
    if i.newly_absent > 0 || i.purged > 0 || i.reappeared > 0 {
        println!(
            "missing from history:  {} newly, {} purged, {} reappeared",
            i.newly_absent, i.purged, i.reappeared
        );
    }
    if let Some(why) = &i.reset {
        for line in why.lines() {
            println!("WARNING: {line}");
        }
    }
    println!("prompts in library:    {}", r.prompts);
    if !r.dry_run {
        println!("model work:            {}", r.model_work);
        println!("chapters sealed:       {}", r.sealed_chapters);
    }
    if let Some(s) = &r.summary {
        println!();
        println!(
            "last {} days: {} prompts, {} segments, {} would be asked about ({:.0}%)",
            s.recent_days,
            s.recent_prompts,
            s.recent_segments,
            s.recent_review,
            s.review_share() * 100.0
        );
        println!("labels:");
        for (label, n) in s.per_label.iter().take(20) {
            println!("  {n:>5}  {label}");
        }
    }
    if let Some(reason) = r.deferred {
        println!("[library] scheduled sync deferred: {reason}");
    }
}

fn sync(cfg: &Config, dry: bool, scheduled: bool) -> anyhow::Result<()> {
    if scheduled {
        anyhow::ensure!(!dry, "--scheduled cannot be used with --dry-run");
        if !cfg.library.enabled {
            println!("[library] scheduled sync skipped: library is disabled");
            return Ok(());
        }
        let paths = super::Paths::from_config(&cfg.library);
        if let Some(reason) = super::schedule::skip_reason(&paths.daemon_socket) {
            println!("[library] scheduled sync deferred: {reason}");
            return Ok(());
        }
    }
    let report = if dry {
        super::dry_run(&cfg.library)?
    } else {
        require_enabled(cfg)?;
        if let Some(report) = sync_serving_instance(cfg, scheduled)? {
            print_sync_report(&report);
            return Ok(());
        }
        Library::open(&cfg.library)?.sync(SyncOptions { scheduled })?
    };
    if dry {
        println!("DRY RUN - nothing was written.\n");
    }
    print_report(&report);
    Ok(())
}

fn print_sync_report(v: &serde_json::Value) {
    println!(
        "history rows read:     {} ({} skipped as unreadable)",
        v["ingest"]["rows_seen"], v["ingest"]["skipped"]
    );
    println!("new prompts:           {}", v["ingest"]["new"]);
    if v["ingest"]["ignored"].as_u64().unwrap_or(0) > 0 {
        println!("ignored (search box):  {}", v["ingest"]["ignored"]);
    }
    if v["ingest"]["newly_absent"].as_u64().unwrap_or(0) > 0
        || v["ingest"]["purged"].as_u64().unwrap_or(0) > 0
        || v["ingest"]["reappeared"].as_u64().unwrap_or(0) > 0
    {
        println!(
            "missing from history:  {} newly, {} purged, {} reappeared",
            v["ingest"]["newly_absent"], v["ingest"]["purged"], v["ingest"]["reappeared"]
        );
    }
    if let Some(why) = v["ingest"]["reset"].as_str() {
        for line in why.lines() {
            println!("WARNING: {line}");
        }
    }
    println!("prompts in library:    {}", v["prompts"]);
    println!("model work:            {}", v["model_work"]);
    println!("chapters sealed:       {}", v["sealed_chapters"]);
    if let Some(reason) = v["deferred"].as_str() {
        println!("[library] scheduled sync deferred: {reason}");
    }
}

fn print_eval(label: &str, r: &super::eval::Report) {
    let m = &r.metrics;
    println!(
        "{label}: {} gold prompts ({} spanning several projects), {} characters",
        m.gold_prompts, m.multi_project_prompts, m.chars
    );
    for c in &r.checks {
        println!(
            "  [{}] {:<42} {:>5.1}%  (target {:.0}%)",
            if c.pass { "pass" } else { "FAIL" },
            c.name,
            c.value * 100.0,
            c.target * 100.0
        );
    }
    println!("  calibration error {:.3}", m.ece);
}

fn eval(cfg: &Config, synthetic: bool, tune: bool) -> anyhow::Result<()> {
    if synthetic {
        let r = super::eval_synthetic(20260101);
        print_eval("synthetic corpus", &r);
        println!("\nThese numbers prove the plumbing and guard against regressions. They say nothing about your real accuracy: label prompts in the Library tab's Gold mode, then run `bolo library eval`.");
        if !r.passed {
            anyhow::bail!("synthetic targets missed");
        }
        return Ok(());
    }
    require_enabled(cfg)?;
    if let Some(result) = eval_serving_instance(cfg, tune)? {
        print_eval_value("current weights", &result["report"]);
        if !result["report"]["enough_gold"].as_bool().unwrap_or(false) {
            println!("Open the Library tab, choose Gold, and label some.");
        }
        if !result["tuned"].is_null() {
            println!();
            print_eval_value("after tuning", &result["tuned"]);
        }
        return Ok(());
    }
    let (now, tuned) = Library::open(&cfg.library)?.eval(tune)?;
    if !now.enough_gold {
        println!(
            "Only {} prompts are labelled; at least {} are needed for numbers worth trusting.",
            now.metrics.gold_prompts,
            super::eval::MIN_GOLD
        );
        println!("Open the Library tab, choose Gold, and label some.");
    }
    if !now.enough_gold {
        return Ok(());
    }
    print_eval("current weights", &now);
    if let Some(t) = tuned {
        println!();
        print_eval("after tuning", &t);
    }
    Ok(())
}

fn sync_serving_instance(
    cfg: &Config,
    scheduled: bool,
) -> anyhow::Result<Option<serde_json::Value>> {
    let socket = super::Paths::from_config(&cfg.library).socket();
    let request = |method: &str, path: &str, body: &[u8]| {
        super::client::request(&socket, method, path, body, Duration::from_secs(30))
    };
    let payload = if scheduled {
        br#"{"scheduled":true}"#.as_slice()
    } else {
        b"{}"
    };
    let (status, body) = match request("POST", "/sync", payload) {
        Ok(reply) => reply,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e.into()),
    };
    if status != 200 {
        anyhow::bail!(
            "library sync request failed: {}",
            String::from_utf8_lossy(&body)
        );
    }
    loop {
        let (status, body) = request("GET", "/status", b"")?;
        if status != 200 {
            anyhow::bail!(
                "library status request failed: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let status: serde_json::Value = serde_json::from_slice(&body)?;
        if status["sync"]["running"] == false {
            if let Some(error) = status["sync"]["error"].as_str() {
                anyhow::bail!("library sync failed: {error}");
            }
            return Ok(Some(status["sync"]["last"].clone()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn eval_serving_instance(cfg: &Config, tune: bool) -> anyhow::Result<Option<serde_json::Value>> {
    let socket = super::Paths::from_config(&cfg.library).socket();
    let reply = super::client::request(
        &socket,
        "POST",
        "/eval",
        &serde_json::to_vec(&serde_json::json!({"tune": tune}))?,
        Duration::from_secs(30),
    );
    let (status, body) = match reply {
        Ok(reply) => reply,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e.into()),
    };
    if status != 200 {
        anyhow::bail!(
            "library eval request failed: {}",
            String::from_utf8_lossy(&body)
        );
    }
    Ok(Some(serde_json::from_slice(&body)?))
}

fn print_eval_value(label: &str, report: &serde_json::Value) {
    println!(
        "{label}: {} gold prompts ({} spanning several projects), {} characters",
        report["metrics"]["gold_prompts"],
        report["metrics"]["multi_project_prompts"],
        report["metrics"]["chars"]
    );
    if let Some(checks) = report["checks"].as_array() {
        for check in checks {
            println!(
                "  [{}] {:<42} {:>5.1}%  (target {:.0}%)",
                if check["pass"].as_bool().unwrap_or(false) {
                    "pass"
                } else {
                    "FAIL"
                },
                check["name"].as_str().unwrap_or(""),
                check["value"].as_f64().unwrap_or(0.0) * 100.0,
                check["target"].as_f64().unwrap_or(0.0) * 100.0
            );
        }
    }
    println!(
        "  calibration error {:.3}",
        report["metrics"]["ece"].as_f64().unwrap_or(0.0)
    );
}

fn status(cfg: &Config) -> anyhow::Result<()> {
    println!("enabled:   {}", cfg.library.enabled);
    let paths = super::Paths::from_config(&cfg.library);
    println!("store:     {}", paths.dir.display());
    println!("history:   {}", paths.history.display());
    println!("imports:   {}", paths.imports().display());
    println!(
        "registry:  {}",
        paths
            .registry
            .clone()
            .or_else(|| paths
                .firstmate_home
                .as_ref()
                .map(|p| p.join("data/projects.md")))
            .map_or("(none)".to_string(), |p| p.display().to_string())
    );
    let sock = paths.socket();
    match super::client::request(&sock, "GET", "/status", b"", super::client::FORWARD_TIMEOUT) {
        Ok((200, body)) => {
            let v: serde_json::Value = serde_json::from_slice(&body)?;
            println!(
                "process:   running ({} prompts, {} projects, {} decisions of yours)",
                v["prompts"], v["projects"], v["owner_pins"]
            );
        }
        _ => println!("process:   not running (the Library tab starts it)"),
    }
    Ok(())
}

fn export_actions(cfg: &Config) -> anyhow::Result<()> {
    let paths = super::Paths::from_config(&cfg.library);
    let Some(store) = super::store::Store::open_readonly(&paths.dir)? else {
        anyhow::bail!("no library at {} yet", paths.dir.display());
    };
    for a in store.actions()? {
        println!(
            "{}",
            serde_json::json!({ "id": a.id, "ts": a.ts, "origin": a.origin, "kind": a.kind, "body": a.body })
        );
    }
    Ok(())
}

fn demo(dir: Option<&str>) -> anyhow::Result<()> {
    let Some(dir) = dir else {
        anyhow::bail!("usage: bolo library demo <dir>");
    };
    let dir = std::path::absolute(dir)?;
    let routers = super::write_demo(&dir, 7, 400)?;
    println!(
        "Wrote {}/history.jsonl and projects.md (400 invented prompts, 12 invented projects).",
        dir.display()
    );
    println!("To look around with them, put this in a config.toml (use --config <file> so your own is untouched):\n");
    println!("[library]\nenabled = true\ndir = \"{}\"\nhistory = \"{}\"\nregistry = \"{}\"\nrouters = {:?}",
        dir.join("library").display(), dir.join("history.jsonl").display(), dir.join("projects.md").display(), routers);
    Ok(())
}
