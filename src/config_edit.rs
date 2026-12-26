//! Comment-preserving config.toml editing via toml_edit.

use anyhow::Context;
use std::path::{Path, PathBuf};

pub const MODELS: &[(&str, &str)] = &[
    ("base.en", "0.7s"),
    ("distil-small.en", "1.5s"),
    ("small.en", "1.9s"),
];

pub struct ConfigDoc {
    path: PathBuf,
    pub doc: toml_edit::DocumentMut,
}

impl ConfigDoc {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            doc: text.parse().context("config.toml parse failed")?,
        })
    }

    pub fn str_at(&self, path: &[&str], default: &str) -> String {
        self.item_at(path)
            .and_then(|i| i.as_str())
            .unwrap_or(default)
            .to_string()
    }
    pub fn bool_at(&self, path: &[&str], default: bool) -> bool {
        self.item_at(path)
            .and_then(|i| i.as_bool())
            .unwrap_or(default)
    }
    pub fn int_at(&self, path: &[&str], default: i64) -> i64 {
        self.item_at(path)
            .and_then(|i| i.as_integer())
            .unwrap_or(default)
    }
    fn item_at(&self, path: &[&str]) -> Option<&toml_edit::Item> {
        let mut item: &toml_edit::Item = self.doc.as_item();
        for key in path {
            item = item.get(key)?;
        }
        Some(item)
    }

    /// Sets a value; a comment on the replaced line (`key = 1  # note`) stays.
    pub fn set(&mut self, path: &[&str], mut value: toml_edit::Value) {
        let mut item = self.doc.as_item_mut();
        for key in &path[..path.len() - 1] {
            if item.get(key).is_none() {
                item[key] = toml_edit::Item::Table(toml_edit::Table::new());
            }
            item = &mut item[key];
        }
        let key = path[path.len() - 1];
        if let Some(old) = item.get(key).and_then(toml_edit::Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        item[key] = toml_edit::value(value);
    }

    /// Fails if Bolo could not start with these settings.
    pub fn check(&self) -> anyhow::Result<()> {
        toml::from_str::<crate::config::Config>(&self.doc.to_string())
            .context("Bolo cannot start with these settings")?;
        Ok(())
    }

    /// Writes the settings, unless Bolo could not start with them.
    pub fn save(&self) -> anyhow::Result<()> {
        self.check()?;
        crate::saving::replace(&self.path, &self.doc.to_string())
            .with_context(|| format!("cannot write {}", self.path.display()))
    }
}
