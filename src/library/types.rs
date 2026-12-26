//! Identity and address types shared by every library module.
//!
//! A prompt's text is immutable, so a `(PromptId, Span)` pair (an `Anchor`) is a
//! permanent address: corrections, citations and cluster members all use it, and a
//! re-split, a parameter change or a rebuild never orphans one.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::fmt;

/// The first 16 bytes of the SHA-256 of what `h` was fed: the width of prompt
/// ids and embedding cache keys. Stored ids depend on it, so it never changes.
pub fn first_16_bytes(h: Sha256) -> [u8; 16] {
    let digest = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Stable identity of a prompt: a hash of its source, Bolo row id when present,
/// timestamp and text. Legacy rows without ids do not depend on line numbers.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PromptId([u8; 16]);

impl PromptId {
    pub fn derive(source: &str, ts: u64, text: &str) -> Self {
        Self::derive_with_row_id(source, None, ts, text)
    }

    pub fn derive_with_row_id(source: &str, row_id: Option<&str>, ts: u64, text: &str) -> Self {
        let mut h = Sha256::new();
        h.update(source.as_bytes());
        h.update([0u8]);
        if let Some(row_id) = row_id {
            h.update(row_id.as_bytes());
            h.update([0u8]);
        }
        h.update(ts.to_le_bytes());
        h.update([0u8]);
        h.update(text.as_bytes());
        PromptId(first_16_bytes(h))
    }

    /// The id of the `n`th identical row of a file, for rows that carry no Bolo id.
    pub fn nth_occurrence(self, n: u32) -> Self {
        if n == 0 {
            return self;
        }
        let mut h = Sha256::new();
        h.update(self.0);
        h.update(n.to_le_bytes());
        PromptId(first_16_bytes(h))
    }

    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn parse(s: &str) -> Option<Self> {
        if s.len() != 32 || !s.is_ascii() {
            return None;
        }
        let mut id = [0u8; 16];
        for (i, byte) in id.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(PromptId(id))
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        <[u8; 16]>::try_from(b).ok().map(PromptId)
    }
}

impl fmt::Debug for PromptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PromptId({})", &self.hex()[..8])
    }
}

impl fmt::Display for PromptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl Serialize for PromptId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for PromptId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        PromptId::parse(&s).ok_or_else(|| serde::de::Error::custom("bad prompt id"))
    }
}

/// A byte range of a prompt's text, always on char boundaries.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Span {
            start: start as u32,
            end: end as u32,
        }
    }

    /// The only way to turn untrusted offsets into a span: non-empty, in range,
    /// and on char boundaries of `text`.
    pub fn within(text: &str, start: usize, end: usize) -> Option<Span> {
        if start >= end
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            return None;
        }
        Some(Span::new(start, end))
    }

    pub fn len(&self) -> u32 {
        self.end - self.start
    }

    pub fn overlap(&self, other: &Span) -> u32 {
        self.end
            .min(other.end)
            .saturating_sub(self.start.max(other.start))
    }

    pub fn slice<'a>(&self, text: &'a str) -> &'a str {
        text.get(self.start as usize..self.end as usize)
            .unwrap_or("")
    }
}

/// What a stretch of text is about.
#[derive(Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Label {
    Project(String),
    /// No project clears the floor: a candidate for a new project.
    Unfiled,
    /// A fleet-wide rule or remark, not tied to one project.
    General,
    /// Personal or not work. The text is dropped once the owner marks it so (D13).
    Noise,
}

impl Label {
    pub fn to_wire(&self) -> String {
        match self {
            Label::Project(id) => format!("project:{id}"),
            Label::Unfiled => "unfiled".to_string(),
            Label::General => "general".to_string(),
            Label::Noise => "noise".to_string(),
        }
    }

    pub fn parse(s: &str) -> Option<Label> {
        match s {
            "unfiled" => Some(Label::Unfiled),
            "general" => Some(Label::General),
            "noise" => Some(Label::Noise),
            _ => s
                .strip_prefix("project:")
                .filter(|id| !id.is_empty())
                .map(|id| Label::Project(id.to_string())),
        }
    }

    pub fn project(&self) -> Option<&str> {
        match self {
            Label::Project(id) => Some(id),
            _ => None,
        }
    }
}

impl Serialize for Label {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_wire())
    }
}

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Label::parse(&s).ok_or_else(|| serde::de::Error::custom("bad label"))
    }
}

/// `Tide Pool` -> `tide-pool`. Empty input gives an empty string.
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stored prompt ids and cache keys are these exact bytes; the values come
    /// from Python's hashlib over the same input layout.
    #[test]
    fn ids_are_the_first_16_bytes_of_sha256_and_never_change() {
        let a = PromptId::derive("src", 7, "hello");
        assert_eq!(a.hex(), "8f7f938c795d902e61fe337e38b8603e");
        assert_eq!(
            PromptId::derive_with_row_id("src", Some("rec_1"), 7, "hello").hex(),
            "9c92f95e02169ae28ff42980fffac1a0"
        );
        assert_eq!(a.nth_occurrence(0), a);
        assert_eq!(
            a.nth_occurrence(2).hex(),
            "32aa4906fd41e7a8c1e3634202ec8d85"
        );
    }

    #[test]
    fn prompt_id_depends_on_source_time_and_text_only() {
        let a = PromptId::derive("mac", 10, "hello");
        assert_eq!(a, PromptId::derive("mac", 10, "hello"));
        assert_ne!(a, PromptId::derive("linux", 10, "hello"));
        assert_ne!(a, PromptId::derive("mac", 11, "hello"));
        assert_ne!(a, PromptId::derive("mac", 10, "hello "));
        // ("ab","c") and ("a","bc") style splits must not collide
        assert_ne!(
            PromptId::derive("ma", 1, "c"),
            PromptId::derive("m", 1, "ac")
        );
        assert_eq!(PromptId::parse(&a.hex()), Some(a));
        assert_eq!(PromptId::parse("zz"), None);
    }

    #[test]
    fn spans_reject_bad_offsets_and_split_chars() {
        // h=0, é=1..3, l=3, l=4, o=5
        let text = "héllo wörld";
        assert!(Span::within(text, 0, 2).is_none(), "2 is the middle of é");
        assert!(Span::within(text, 2, 5).is_none(), "2 is the middle of é");
        assert_eq!(Span::within(text, 0, 3).map(|s| s.slice(text)), Some("hé"));
        assert!(Span::within(text, 4, 4).is_none(), "empty");
        assert!(Span::within(text, 5, 4).is_none(), "backwards");
        assert!(
            Span::within(text, 0, text.len() + 1).is_none(),
            "past the end"
        );
        assert_eq!(Span::new(0, 4).slice(text), "hél");
        assert_eq!(Span::new(0, 4).overlap(&Span::new(2, 9)), 2);
        assert_eq!(Span::new(0, 2).overlap(&Span::new(5, 9)), 0);
    }

    #[test]
    fn labels_round_trip_through_the_wire_form() {
        for l in [
            Label::Project("tide-pool".into()),
            Label::Unfiled,
            Label::General,
            Label::Noise,
        ] {
            assert_eq!(Label::parse(&l.to_wire()), Some(l));
        }
        assert_eq!(Label::parse("project:"), None);
        assert_eq!(Label::parse("bogus"), None);
        let json = serde_json::to_string(&Label::Project("x".into())).unwrap();
        assert_eq!(json, "\"project:x\"");
    }

    #[test]
    fn slugify_handles_punctuation_and_case() {
        assert_eq!(slugify("Tide Pool"), "tide-pool");
        assert_eq!(slugify("  bloc.geo / platform!! "), "bloc-geo-platform");
        assert_eq!(slugify("---"), "");
    }
}
