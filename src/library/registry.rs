//! The project registry: Firstmate's `projects.md` (read live, never written)
//! plus the owner's own `CreateProject`, `AddAlias` and `MergeProject` actions
//! folded on top.

use super::text::{self, AliasForm};
use super::types::slugify;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Work,
    /// Firstmate-like: prompts are addressed to it, but it is not the work. Saying
    /// its name is no evidence for it.
    Router,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    Registry,
    Owner,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub description: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub added: Option<String>,
    pub role: Role,
    pub origin: Origin,
    pub extra_aliases: Vec<String>,
    /// Extra vocabulary (e.g. from the repo's README), read locally.
    pub repo_terms: Vec<String>,
}

/// Parses `- <name> [<mode>] - <description> (added <date>)` lines. Anything that
/// is not a list item is ignored; every part after the name is optional.
pub fn parse_projects_md(text: &str, routers: &[String]) -> Vec<Project> {
    let mut out: Vec<Project> = Vec::new();
    for line in text.lines() {
        let Some(item) = line.trim_start().strip_prefix("- ") else {
            continue;
        };
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (head, mut description) = match item.split_once(" - ") {
            Some((h, d)) => (h.trim(), d.trim().to_string()),
            None => (item, String::new()),
        };
        let (name, mode) = match head.split_once('[') {
            Some((n, rest)) => (
                n.trim(),
                rest.split_once(']')
                    .map(|(m, _)| m.trim().to_string())
                    .unwrap_or_default(),
            ),
            None => (head, String::new()),
        };
        let name = name.trim_matches(|c: char| c == '*' || c == '`' || c.is_whitespace());
        let id = slugify(name);
        if id.is_empty() || out.iter().any(|p| p.id == id) {
            continue;
        }
        let mut added = None;
        if let Some(i) = description.rfind("(added ") {
            if description.ends_with(')') {
                added = Some(description[i + 7..description.len() - 1].trim().to_string());
                description = description[..i].trim().to_string();
            }
        }
        let role = if routers.iter().any(|r| r.eq_ignore_ascii_case(name)) {
            Role::Router
        } else {
            Role::Work
        };
        out.push(Project {
            id,
            name: name.to_string(),
            mode,
            description,
            added,
            role,
            origin: Origin::Registry,
            extra_aliases: Vec::new(),
            repo_terms: Vec::new(),
        });
    }
    out
}

/// Terms from a project's README and top-level file names under `root/<id>`,
/// read-only and size-capped. Empty when there is nothing there.
pub fn read_repo_terms(root: &Path, project: &Project) -> Vec<String> {
    let dir = [root.join(&project.id), root.join(&project.name)]
        .into_iter()
        .find(|d| d.is_dir());
    let Some(dir) = dir else { return Vec::new() };
    let mut counts: HashMap<String, u32> = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten().take(200) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let lower = name.to_lowercase();
            if lower.starts_with("readme") && entry.path().is_file() {
                if let Ok(bytes) = std::fs::read(entry.path()) {
                    let cap = bytes.len().min(16 * 1024);
                    for term in text::content_terms(&String::from_utf8_lossy(&bytes[..cap])) {
                        *counts.entry(term).or_default() += 1;
                    }
                }
            } else {
                for term in text::content_terms(&name) {
                    *counts.entry(term).or_default() += 2;
                }
            }
        }
    }
    let mut terms: Vec<(String, u32)> = counts.into_iter().collect();
    terms.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    terms.into_iter().take(80).map(|(t, _)| t).collect()
}

/// What the owner's actions add to the registry.
#[derive(Clone, Debug, Default)]
pub struct OwnerRegistry {
    /// (name, description) in creation order.
    pub created: Vec<(String, String)>,
    pub aliases: Vec<(String, String)>,
    /// from project id -> into project id.
    pub merges: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Registry {
    pub projects: Vec<Project>,
    /// Merged-away id -> surviving id (already resolved to the end of any chain).
    pub merged: BTreeMap<String, String>,
}

impl Registry {
    pub fn build(mut base: Vec<Project>, owner: &OwnerRegistry) -> Registry {
        for (name, description) in &owner.created {
            let id = slugify(name);
            if id.is_empty() || base.iter().any(|p| p.id == id) {
                continue;
            }
            base.push(Project {
                id,
                name: name.clone(),
                mode: String::new(),
                description: description.clone(),
                added: None,
                role: Role::Work,
                origin: Origin::Owner,
                extra_aliases: Vec::new(),
                repo_terms: Vec::new(),
            });
        }
        let mut merged: BTreeMap<String, String> = BTreeMap::new();
        for (from, into) in &owner.merges {
            if from != into {
                merged.insert(from.clone(), into.clone());
            }
        }
        // resolve chains a -> b -> c, guarding against cycles
        let keys: Vec<String> = merged.keys().cloned().collect();
        for k in keys {
            let mut cur = merged[&k].clone();
            let mut seen = HashSet::from([k.clone()]);
            while let Some(next) = merged.get(&cur) {
                if !seen.insert(cur.clone()) {
                    break;
                }
                cur = next.clone();
            }
            merged.insert(k, cur);
        }
        for (project, alias) in &owner.aliases {
            let target = merged.get(project).unwrap_or(project);
            if let Some(p) = base.iter_mut().find(|p| &p.id == target) {
                p.extra_aliases.push(alias.clone());
            }
        }
        // a merged-away project is no longer a label of its own
        base.retain(|p| !merged.contains_key(&p.id));
        Registry {
            projects: base,
            merged,
        }
    }

    pub fn resolve<'a>(&'a self, id: &'a str) -> &'a str {
        self.merged.get(id).map(String::as_str).unwrap_or(id)
    }

    pub fn find(&self, id: &str) -> Option<&Project> {
        let id = self.resolve(id);
        self.projects.iter().find(|p| p.id == id)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn index_of(&self, id: &str) -> Option<usize> {
        let id = self.resolve(id);
        self.projects.iter().position(|p| p.id == id)
    }

    /// Every way a project can be named, as `(project index, form)`. Routers have
    /// none: naming them is not evidence.
    pub fn alias_forms(&self) -> Vec<(usize, AliasForm)> {
        let first_tokens: Vec<Option<String>> = self
            .projects
            .iter()
            .map(|p| text::tokenize(&p.name).into_iter().next().map(|t| t.lower))
            .collect();
        let mut out = Vec::new();
        for (i, p) in self.projects.iter().enumerate() {
            if p.role == Role::Router {
                continue;
            }
            let toks: Vec<String> = text::tokenize(&p.name)
                .into_iter()
                .map(|t| t.lower)
                .collect();
            let mut texts: Vec<String> = vec![toks.join(" ")];
            if toks.len() >= 3 {
                for n in 2..toks.len() {
                    texts.push(toks[..n].join(" "));
                }
            }
            if let (Some(first), true) = (toks.first(), toks.len() >= 2) {
                let shared = first_tokens
                    .iter()
                    .enumerate()
                    .any(|(j, t)| j != i && t.as_deref() == Some(first.as_str()));
                if !shared && first.chars().count() >= 4 && !text::is_stopword(first) {
                    texts.push(first.clone());
                }
            }
            texts.extend(p.extra_aliases.iter().cloned());
            let mut seen = HashSet::new();
            for t in texts {
                if let Some(form) = AliasForm::new(&t) {
                    if seen.insert(form.joined.clone()) {
                        out.push((i, form));
                    }
                }
            }
        }
        out
    }

    /// Per-project vocabulary weighted by how rare each term is across projects.
    pub fn vocab(&self) -> Vocab {
        let n = self.projects.len().max(1) as f32;
        let sets: Vec<HashSet<String>> = self
            .projects
            .iter()
            .map(|p| {
                let mut terms: HashSet<String> =
                    text::content_terms(&p.description).into_iter().collect();
                terms.extend(p.repo_terms.iter().cloned());
                // the name's own words are alias evidence, not vocabulary
                for t in text::tokenize(&p.name) {
                    terms.remove(&t.lower);
                }
                terms
            })
            .collect();
        let mut df: HashMap<&str, f32> = HashMap::new();
        for s in &sets {
            for t in s {
                *df.entry(t.as_str()).or_default() += 1.0;
            }
        }
        let norm = (n + 1.0).ln();
        let per_project = sets
            .iter()
            .map(|s| {
                s.iter()
                    .map(|t| {
                        let idf = ((n + 1.0) / (df[t.as_str()] + 0.5)).ln() / norm;
                        (t.clone(), idf.max(0.0))
                    })
                    .collect()
            })
            .collect();
        Vocab { per_project }
    }

    /// Changes whenever anything that affects matching changes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for p in &self.projects {
            h.update(p.id.as_bytes());
            h.update([p.role as u8, 0]);
            h.update(p.name.as_bytes());
            h.update([0]);
            h.update(p.description.as_bytes());
            h.update([0]);
            for a in &p.extra_aliases {
                h.update(a.as_bytes());
                h.update([1]);
            }
            for t in &p.repo_terms {
                h.update(t.as_bytes());
                h.update([2]);
            }
        }
        h.finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

pub struct Vocab {
    pub per_project: Vec<HashMap<String, f32>>,
}

impl Vocab {
    /// 0..1: how strongly these terms belong to project `p`.
    pub fn score(&self, p: usize, terms: &HashSet<&str>) -> (f32, Vec<String>) {
        let mut sum = 0.0;
        let mut hit = Vec::new();
        for (t, w) in &self.per_project[p] {
            if terms.contains(t.as_str()) {
                sum += w;
                hit.push(t.clone());
            }
        }
        hit.sort();
        (1.0 - (-1.2 * sum).exp(), hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MD: &str = "\
# Projects
Some prose that is not a project.
- Tidepool [active] - analytics dashboard for tide and harbor data (added 2026-07-01)
- Bloc Geo Platform [active] - satellite climate data pipeline and map tiles
- Bloc Inventory - stock counting app for shops
- Firstmate [infra] - the router that dispatches tasks to agents
- Harbor
- Tidepool - duplicate line is ignored
";

    fn registry() -> Registry {
        Registry::build(
            parse_projects_md(MD, &["firstmate".to_string()]),
            &OwnerRegistry::default(),
        )
    }

    #[test]
    fn projects_md_lines_parse_with_optional_parts() {
        let ps = parse_projects_md(MD, &["Firstmate".to_string()]);
        let ids: Vec<&str> = ps.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "tidepool",
                "bloc-geo-platform",
                "bloc-inventory",
                "firstmate",
                "harbor"
            ]
        );
        assert_eq!(ps[0].mode, "active");
        assert_eq!(ps[0].added.as_deref(), Some("2026-07-01"));
        assert_eq!(
            ps[0].description,
            "analytics dashboard for tide and harbor data"
        );
        assert_eq!(ps[2].mode, "");
        assert_eq!(ps[4].description, "");
        assert_eq!(ps[3].role, Role::Router);
        assert_eq!(ps[0].role, Role::Work);
    }

    #[test]
    fn aliases_cover_prefixes_but_never_a_shared_first_word() {
        let r = registry();
        let forms = r.alias_forms();
        let for_project = |id: &str| -> Vec<String> {
            let i = r.index_of(id).unwrap();
            forms
                .iter()
                .filter(|(p, _)| *p == i)
                .map(|(_, f)| f.joined.clone())
                .collect()
        };
        assert!(for_project("bloc-geo-platform").contains(&"blocgeoplatform".to_string()));
        assert!(for_project("bloc-geo-platform").contains(&"blocgeo".to_string()));
        assert!(
            !for_project("bloc-geo-platform").contains(&"bloc".to_string()),
            "'bloc' alone is ambiguous between two projects"
        );
        assert!(!for_project("bloc-inventory").contains(&"bloc".to_string()));
        assert!(for_project("bloc-inventory").contains(&"blocinventory".to_string()));
        assert!(
            for_project("firstmate").is_empty(),
            "a router is never named as evidence"
        );
    }

    #[test]
    fn owner_actions_create_alias_and_merge_projects() {
        let owner = OwnerRegistry {
            created: vec![("Marketing Site".into(), "landing pages".into())],
            aliases: vec![("harbor".into(), "the port app".into())],
            merges: vec![("bloc-inventory".into(), "bloc-geo-platform".into())],
        };
        let r = Registry::build(parse_projects_md(MD, &[]), &owner);
        assert!(r.find("marketing-site").is_some());
        assert_eq!(r.find("marketing-site").unwrap().origin, Origin::Owner);
        assert!(
            r.find("bloc-inventory").is_some(),
            "a merged id resolves to its target"
        );
        assert_eq!(r.find("bloc-inventory").unwrap().id, "bloc-geo-platform");
        assert!(r.projects.iter().all(|p| p.id != "bloc-inventory"));
        assert!(r
            .find("harbor")
            .unwrap()
            .extra_aliases
            .contains(&"the port app".to_string()));
    }

    #[test]
    fn merge_chains_and_cycles_resolve() {
        let owner = OwnerRegistry {
            created: vec![],
            aliases: vec![],
            merges: vec![
                ("a".into(), "b".into()),
                ("b".into(), "tidepool".into()),
                ("x".into(), "y".into()),
                ("y".into(), "x".into()),
            ],
        };
        let r = Registry::build(parse_projects_md(MD, &[]), &owner);
        assert_eq!(r.resolve("a"), "tidepool");
        // a cycle terminates instead of hanging
        let _ = r.resolve("x");
    }

    #[test]
    fn vocabulary_weights_rare_terms_higher() {
        let r = registry();
        let v = r.vocab();
        let tide = r.index_of("tidepool").unwrap();
        let geo = r.index_of("bloc-geo-platform").unwrap();
        let terms: HashSet<&str> = ["satellite", "climate"].into_iter().collect();
        let (s_geo, hit) = v.score(geo, &terms);
        let (s_tide, _) = v.score(tide, &terms);
        assert!(s_geo > 0.5, "{s_geo}");
        assert_eq!(hit, ["climate", "satellite"]);
        assert_eq!(s_tide, 0.0);
        let none: HashSet<&str> = HashSet::new();
        assert_eq!(v.score(geo, &none).0, 0.0);
    }

    #[test]
    fn fingerprint_changes_with_aliases() {
        let a = registry().fingerprint();
        let owner = OwnerRegistry {
            aliases: vec![("harbor".into(), "port".into())],
            ..Default::default()
        };
        let b = Registry::build(parse_projects_md(MD, &["firstmate".into()]), &owner).fingerprint();
        assert_ne!(a, b);
        assert_eq!(a, registry().fingerprint());
    }

    #[test]
    fn repo_terms_read_readme_and_file_names_only_under_the_root() {
        let root = std::env::temp_dir().join(format!("bolo-lib-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("harbor");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("README.md"),
            "Mooring scheduler for ferry timetables. Timetables everywhere.",
        )
        .unwrap();
        std::fs::write(
            repo.join("tidal_model.rs"),
            "secret contents are never read",
        )
        .unwrap();
        let p = parse_projects_md("- Harbor - port app", &[]).remove(0);
        let terms = read_repo_terms(&root, &p);
        assert!(terms.contains(&"timetables".to_string()), "{terms:?}");
        assert!(terms.contains(&"mooring".to_string()));
        assert!(
            terms.contains(&"tidal".to_string()),
            "file names count: {terms:?}"
        );
        assert!(
            !terms.contains(&"secret".to_string()),
            "only README bodies are read"
        );
        let other = parse_projects_md("- Nowhere", &[]).remove(0);
        assert!(read_repo_terms(&root, &other).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
