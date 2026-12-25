//! Explicit Markdown export of the extractive project story.

use super::decisions::{Kind, Quote, Reason};
use super::engine::{civil_from_days, local_day};
use super::insights::{Analysis, Intent};
use super::story::ProjectStory;
use super::topics::Topic;
use super::types::Span;
use std::fmt::Write;

const MAIN_FEATURES: usize = 12;

#[derive(Default)]
struct Document<'a> {
    markdown: String,
    sources: Vec<&'a Quote>,
}

impl<'a> Document<'a> {
    fn quote(&mut self, q: &'a Quote) {
        let key = (q.prompt, q.span);
        let index = self
            .sources
            .iter()
            .position(|a| (a.prompt, a.span) == key)
            .unwrap_or_else(|| {
                self.sources.push(q);
                self.sources.len() - 1
            });
        literal(&mut self.markdown, &q.text);
        let _ = writeln!(self.markdown, "Source {} · {}\n", index + 1, date(q.ts));
    }

    fn field(&mut self, title: &str, quote: &'a Quote) {
        let _ = writeln!(self.markdown, "**{title}**\n");
        self.quote(quote);
    }

    fn field_or_gap(&mut self, title: &str, quote: Option<&'a Quote>) {
        match quote {
            Some(q) => self.field(title, q),
            None => {
                let _ = writeln!(self.markdown, "**{title}**\n\nNot stated.\n");
            }
        }
    }

    fn text(&mut self, title: &str, text: &str) {
        let _ = writeln!(self.markdown, "**{title}**\n");
        literal(&mut self.markdown, text);
    }

    fn sources(&mut self) {
        self.markdown.push_str("## Sources\n\n");
        if self.sources.is_empty() {
            self.markdown.push_str("No Bolo prompts cited.\n");
        }
        for (i, q) in self.sources.iter().enumerate() {
            let Span { start, end } = q.span;
            let _ = writeln!(
                self.markdown,
                "{}. {} · prompt `{}` · bytes `{start}..{end}`",
                i + 1,
                date(q.ts),
                q.prompt
            );
        }
    }
}

/// Quotes the text unchanged. Text that Markdown would read as markup is fenced instead,
/// so it stays both exact and literal.
fn literal(out: &mut String, text: &str) {
    let markup = |c| "\\`*_[]<>&#|~\n\r".contains(c);
    let list = text.starts_with(['-', '+', '=']) || text.starts_with(|c: char| c.is_ascii_digit());
    if !list && !text.contains(markup) {
        let _ = writeln!(out, "> {text}\n");
        return;
    }
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    let _ = writeln!(out, "{fence}\n{text}\n{fence}\n");
}

fn date(ts: u64) -> String {
    let (y, m, d) = civil_from_days(local_day(ts) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

fn heading(text: &str) -> String {
    text.chars()
        .flat_map(|c| match c {
            '\n' | '\r' => vec![' '],
            '\\' | '#' | '*' | '_' | '[' | ']' | '`' | '<' | '>' | '&' => vec!['\\', c],
            _ => vec![c],
        })
        .collect()
}

pub fn render(story: &ProjectStory, analysis: &Analysis) -> String {
    let mut doc = Document::default();
    let decisions: Vec<_> = analysis
        .decisions
        .iter()
        .filter(|d| d.evidence.is_some())
        .collect();
    let _ = writeln!(
        doc.markdown,
        "# {} - PRD\n\n{} Bolo prompts · {} prompt decisions\n",
        heading(&story.name),
        story.prompts,
        decisions.len()
    );
    if let (Some(first), Some(last)) = (story.chapters.first(), story.chapters.last()) {
        let _ = writeln!(
            doc.markdown,
            "{} to {}\n",
            date(first.start_ts),
            date(last.end_ts)
        );
    }

    doc.markdown.push_str("## Purpose\n\n");
    if !story.description.is_empty() {
        doc.markdown.push_str("Project description\n\n");
        literal(&mut doc.markdown, &story.description);
    }
    doc.field_or_gap("Current purpose", analysis.current.purpose.as_ref());

    doc.markdown.push_str("## Original purpose and changes\n\n");
    let purpose = |intent: &'_ Intent| intent.purpose.as_ref().map(|q| q.text.clone());
    if purpose(&analysis.original).is_some()
        && purpose(&analysis.original) == purpose(&analysis.current)
    {
        doc.markdown.push_str("The purpose has not changed.\n\n");
    } else {
        doc.field_or_gap("Original purpose", analysis.original.purpose.as_ref());
    }
    for change in &analysis.changes {
        let _ = write!(
            doc.markdown,
            "- Chapter {} · {} · {}: ",
            change.chapter, change.kind, change.field
        );
        match decisions.iter().position(|d| Some(d.id) == change.decision) {
            Some(n) => {
                let _ = writeln!(doc.markdown, "decision {}", n + 1);
            }
            None => {
                doc.markdown.push_str("stated outright\n\n");
                doc.quote(&change.evidence);
            }
        }
    }
    doc.markdown.push('\n');

    doc.markdown.push_str("## End users and value\n\n");
    doc.field_or_gap("End users", analysis.current.users.as_ref());
    doc.field_or_gap("User value", analysis.current.value.as_ref());

    doc.markdown.push_str("## Scope\n\n");
    for (title, quotes) in [
        ("In scope", &analysis.current.in_scope),
        ("Out of scope", &analysis.current.out_of_scope),
    ] {
        let _ = writeln!(doc.markdown, "### {title}\n");
        if quotes.is_empty() {
            doc.markdown.push_str("Not stated.\n\n");
        }
        for q in quotes {
            doc.quote(q);
        }
    }

    doc.markdown.push_str("## Features\n\n");
    let features: Vec<&Topic> = analysis
        .topics
        .iter()
        .filter(|t| t.status != "Dropped")
        .collect();
    if features.is_empty() {
        doc.markdown.push_str("No recurring topic yet.\n\n");
    }
    // The rest are named in one line, so that a long history still gives a readable PRD.
    let (main, minor) = features.split_at(features.len().min(MAIN_FEATURES));
    for topic in main {
        let _ = writeln!(
            doc.markdown,
            "### {}\n\n{} · {} prompts · {} to {}\n",
            heading(&topic.name),
            topic.status,
            topic.segments,
            date(topic.first_ts),
            date(topic.last_ts)
        );
        for source in &topic.evidence {
            doc.quote(source);
        }
        if let Some(why) = &topic.why {
            doc.field("Why", why);
        }
        let shown = |q: &Quote| topic.evidence.iter().any(|e| e.text == q.text);
        if let Some(value) = topic.value.as_ref().filter(|q| !shown(q)) {
            doc.field("User value", value);
        }
    }

    if !minor.is_empty() {
        let names: Vec<_> = minor
            .iter()
            .map(|t| format!("{} ({})", heading(&t.name), t.segments))
            .collect();
        let _ = writeln!(doc.markdown, "Also mentioned: {}.\n", names.join(", "));
    }

    doc.markdown.push_str("## Decisions\n\n");
    if decisions.is_empty() {
        doc.markdown.push_str("No decisions detected.\n\n");
    }
    for (i, d) in decisions.iter().enumerate() {
        let _ = writeln!(doc.markdown, "### {}. {}\n", i + 1, d.kind.label());
        if let Some(q) = &d.evidence {
            doc.quote(q);
        }
        if let Some(over) = &d.over {
            doc.text("Instead of", &over.text);
        }
        match &d.reason {
            Reason::Stated(q) => {
                doc.text("Stated reason", &q.text);
                if let Some(note) = &d.note {
                    doc.text("Owner's note", note);
                }
            }
            Reason::Owner(text) => doc.text("Reason added by owner", text),
            Reason::Unstated => match &d.followed_by {
                Some(next) => doc.field("No reason stated. The next sentence was", next),
                None => doc.markdown.push_str("No reason stated.\n\n"),
            },
        }
        let replaced = decisions.iter().position(|p| Some(p.id) == d.supersedes);
        if let Some(n) = replaced {
            let _ = writeln!(doc.markdown, "Replaces decision {}.\n", n + 1);
        }
    }
    // A recorded Firstmate answer never leaves this machine; the owner's own note does.
    let answers = analysis.decisions.iter().filter(|d| d.evidence.is_none());
    for (ts, note) in answers.filter_map(|d| Some((d.ts, d.note.as_ref()?))) {
        let day = ts.map_or("Undated".into(), date);
        let _ = writeln!(
            doc.markdown,
            "**Owner's note on a recorded answer, {day} (answer not exported)**\n"
        );
        literal(&mut doc.markdown, note);
    }

    doc.markdown.push_str("## Dropped or reversed\n\n");
    for topic in analysis.topics.iter().filter(|t| t.status == "Dropped") {
        let _ = writeln!(doc.markdown, "**{}**\n", heading(&topic.name));
        if let Some(q) = topic.evidence.last() {
            doc.quote(q);
        }
    }
    for d in decisions
        .iter()
        .filter(|d| d.kind == Kind::Reverse || d.restores())
    {
        if let Some(q) = &d.evidence {
            doc.quote(q);
        }
    }

    doc.markdown.push_str("## Open questions and gaps\n\n");
    let missing = decisions
        .iter()
        .filter(|d| matches!(d.reason, Reason::Unstated))
        .count();
    let _ = writeln!(doc.markdown, "- {missing} decisions without a reason.");
    if analysis.current.users.is_none() {
        doc.markdown.push_str("- State who the product is for.\n");
    }
    let mut gap = |missing: &str, is_missing: &dyn Fn(&Topic) -> bool| {
        let names: Vec<_> = main
            .iter()
            .filter(|t| is_missing(t))
            .map(|t| heading(&t.name))
            .collect();
        if !names.is_empty() {
            let _ = writeln!(
                doc.markdown,
                "- Not stated, {missing}: {}.",
                names.join(", ")
            );
        }
    };
    gap("why it exists", &|t| t.why.is_none());
    gap("who it helps", &|t| t.value.is_none());
    doc.markdown.push('\n');
    doc.sources();
    doc.markdown
}

pub fn export(cfg: &crate::config::LibraryConfig, project: &str) -> anyhow::Result<String> {
    use super::{
        engine::Engine, now_secs, owner, prepare_corpus_for, store::Store, weights_from_meta, Paths,
    };
    let paths = Paths::from_config(cfg);
    let store = Store::open_readonly(&paths.dir)?
        .ok_or_else(|| anyhow::anyhow!("no library yet; run bolo library sync"))?;
    let owner = owner::fold(&store.actions()?);
    let (corpus, vectors) =
        prepare_corpus_for(cfg, &paths, Some(&store), &store.live_prompts()?, &owner)?;
    let engine = Engine::new(
        std::sync::Arc::new(corpus),
        owner,
        weights_from_meta(&store),
        vectors,
    );
    let now = now_secs();
    let id = super::types::slugify(project);
    let story = engine
        .project_story(&id, &store.seals()?, super::chapter_rule(cfg), now)
        .ok_or_else(|| anyhow::anyhow!("no such project: {project}"))?;
    Ok(render(&story, &engine.analyze_project(&story, now)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_preserves_markdown_syntax_as_literal_text() {
        let mut out = String::new();
        let text = "```\n[link](https://example.invalid)\ncafé";
        literal(&mut out, text);
        literal(&mut out, "Keep it plain, like this.");
        let plain = "> Keep it plain, like this.\n\n";
        assert_eq!(out, format!("````\n{text}\n````\n\n{plain}"));
    }
}
