//! `bolo library ...`: the command line side of the prompt library.

use super::{Library, SyncOptions, SyncReport};
use crate::config::Config;
use crate::config_edit::ConfigDoc;
use std::path::Path;
use std::time::Duration;

const USAGE: &str = "usage: bolo library <command>

  enable                   turn the library on in config.toml (shows the Library tab)
  disable                  turn it off again (your data is kept)
  sync [--dry-run]         read Bolo's history into the library; --dry-run writes nothing
                           and shows how the labeller would do on your last 30 days
  eval [--synthetic] [--tune]
                           measure the labeller against the prompts you labelled in Gold
                           mode (--synthetic: against a generated corpus instead)
  status                   what the library holds and where it stands
  export-actions           print everything you have decided, one JSON object per line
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
        Some("sync") => {
            let cfg = Config::load(config_path)?;
            sync(&cfg, flag("--dry-run"))
        }
        Some("eval") => {
            let cfg = Config::load(config_path)?;
            eval(&cfg, flag("--synthetic"), flag("--tune"))
        }
        Some("status") => status(&Config::load(config_path)?),
        Some("export-actions") => export_actions(&Config::load(config_path)?),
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
        if cfg.library.registry.is_empty() {
            println!("[library] no `registry` set: only projects you create yourself will exist.");
            println!("          To use a project list, add under [library]:  registry = \"/path/to/projects.md\"");
        }
        println!("[library] next: `bolo library sync --dry-run`, then open the Library tab in `bolo settings`.");
    } else {
        println!("[library] disabled; your library data is untouched.");
    }
    Ok(())
}

fn require_enabled(cfg: &Config) -> anyhow::Result<()> {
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
    lib.start_sync();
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
        println!("WARNING: {why} - the library kept everything");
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
}

fn sync(cfg: &Config, dry: bool) -> anyhow::Result<()> {
    let report = if dry {
        super::dry_run(&cfg.library)?
    } else {
        require_enabled(cfg)?;
        Library::open(&cfg.library)?.sync(SyncOptions::default())?
    };
    if dry {
        println!("DRY RUN - nothing was written.\n");
    }
    print_report(&report);
    Ok(())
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
    let lib = Library::open(&cfg.library)?;
    let (now, tuned) = lib.eval(tune)?;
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

fn status(cfg: &Config) -> anyhow::Result<()> {
    println!("enabled:   {}", cfg.library.enabled);
    let paths = super::Paths::from_config(&cfg.library);
    println!("store:     {}", paths.dir.display());
    println!("history:   {}", paths.history.display());
    println!(
        "registry:  {}",
        paths
            .registry
            .as_ref()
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
