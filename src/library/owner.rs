//! The owner's actions: the only irreplaceable human input. Stored append-only
//! (the store refuses UPDATE and DELETE); the current state is a fold over the log,
//! so an undo is a new `Retract` entry, never an edit.

use super::registry::OwnerRegistry;
use super::store::ActionRow;
use super::types::{Label, PromptId, Span};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    Inbox,
    /// Labels from Gold mode are the unbiased evaluation set.
    Gold,
    Browse,
    Cli,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Inbox => "inbox",
            Origin::Gold => "gold",
            Origin::Browse => "browse",
            Origin::Cli => "cli",
        }
    }

    pub fn parse(s: &str) -> Origin {
        match s {
            "gold" => Origin::Gold,
            "browse" => Origin::Browse,
            "cli" => Origin::Cli,
            _ => Origin::Inbox,
        }
    }
}

/// What the log stores.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OwnerAction {
    /// Relabel, split (a sub-span) and merge (a span across segments) are all this.
    Assign {
        prompt: PromptId,
        start: u32,
        end: u32,
        label: Label,
    },
    CreateProject {
        name: String,
        description: String,
    },
    AddAlias {
        project: String,
        text: String,
    },
    MergeProject {
        from: String,
        into: String,
    },
    /// Erase a prompt's text: the one irreversible action.
    Forget {
        prompt: PromptId,
    },
    NoteDecision {
        decision: PromptId,
        text: String,
    },
    DismissDecision {
        decision: PromptId,
    },
    /// Undo anything except `Forget`.
    Retract {
        action: i64,
    },
}

impl OwnerAction {
    pub fn kind(&self) -> &'static str {
        match self {
            OwnerAction::Assign { .. } => "assign",
            OwnerAction::CreateProject { .. } => "create_project",
            OwnerAction::AddAlias { .. } => "add_alias",
            OwnerAction::MergeProject { .. } => "merge_project",
            OwnerAction::Forget { .. } => "forget",
            OwnerAction::NoteDecision { .. } => "note_decision",
            OwnerAction::DismissDecision { .. } => "dismiss_decision",
            OwnerAction::Retract { .. } => "retract",
        }
    }
}

/// What a client may ask for. `AssignCluster` expands to `Assign`s when applied, so
/// the log stores resolved anchors rather than cluster ids that shift.
#[derive(Clone, PartialEq, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionRequest {
    Assign {
        prompt: PromptId,
        start: u32,
        end: u32,
        label: Label,
    },
    AssignCluster {
        members: Vec<ClusterMember>,
        label: Label,
    },
    CreateProject {
        name: String,
        description: String,
    },
    AddAlias {
        project: String,
        text: String,
    },
    MergeProject {
        from: String,
        into: String,
    },
    Forget {
        prompt: PromptId,
    },
    NoteDecision {
        decision: PromptId,
        text: String,
    },
    DismissDecision {
        decision: PromptId,
    },
    Retract {
        action: i64,
    },
    /// Undo the most recent action that can be undone.
    Undo,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize)]
pub struct ClusterMember {
    pub prompt: PromptId,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pin {
    pub action_id: i64,
    pub span: Span,
    pub label: Label,
    pub origin: Origin,
}

#[derive(Clone, Debug, Default)]
pub struct OwnerState {
    /// Per prompt, in log order: a later pin overrides an earlier one where they overlap.
    pub pins: HashMap<PromptId, Vec<Pin>>,
    pub registry: OwnerRegistry,
    pub decision_notes: HashMap<PromptId, String>,
    pub dismissed_decisions: HashSet<PromptId>,
    pub retracted: HashSet<i64>,
    /// Ids of live (not retracted) actions, in order.
    pub live_actions: Vec<(i64, &'static str)>,
}

impl OwnerState {
    pub fn pin_for(&self, prompt: &PromptId, unit: Span) -> Option<&Pin> {
        self.pins
            .get(prompt)?
            .iter()
            .rev()
            .find(|p| p.span.overlap(&unit) * 2 >= unit.len().max(1))
    }

    /// Whether every one of `spans` of `prompt` carries a Gold pin; a prompt
    /// with no sentences is not covered.
    pub fn gold_covers(&self, prompt: &PromptId, spans: &[Span]) -> bool {
        !spans.is_empty()
            && spans.iter().all(|sp| {
                self.pin_for(prompt, *sp)
                    .is_some_and(|pin| pin.origin == Origin::Gold)
            })
    }

    pub fn pin_count(&self) -> usize {
        self.pins.values().map(Vec::len).sum()
    }
}

/// The current state of the log.
pub fn fold(rows: &[ActionRow]) -> OwnerState {
    let mut st = OwnerState::default();
    for row in rows {
        if row.kind == "retract" {
            if let Ok(OwnerAction::Retract { action }) = serde_json::from_value(row.body.clone()) {
                st.retracted.insert(action);
            }
        }
    }
    for row in rows {
        if st.retracted.contains(&row.id) {
            continue;
        }
        let Ok(action) = serde_json::from_value::<OwnerAction>(row.body.clone()) else {
            continue;
        };
        let origin = Origin::parse(&row.origin);
        match &action {
            OwnerAction::Assign {
                prompt,
                start,
                end,
                label,
            } => {
                st.pins.entry(*prompt).or_default().push(Pin {
                    action_id: row.id,
                    span: Span {
                        start: *start,
                        end: *end,
                    },
                    label: label.clone(),
                    origin,
                });
            }
            OwnerAction::CreateProject { name, description } => {
                st.registry
                    .created
                    .push((name.clone(), description.clone()));
            }
            OwnerAction::AddAlias { project, text } => {
                st.registry.aliases.push((project.clone(), text.clone()));
            }
            OwnerAction::MergeProject { from, into } => {
                st.registry.merges.push((from.clone(), into.clone()));
            }
            OwnerAction::Forget { .. } => {}
            OwnerAction::NoteDecision { decision, text } => {
                st.decision_notes.insert(*decision, text.clone());
            }
            OwnerAction::DismissDecision { decision } => {
                st.dismissed_decisions.insert(*decision);
            }
            OwnerAction::Retract { .. } => continue,
        }
        st.live_actions.push((row.id, action.kind()));
    }
    st
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(id: i64, origin: &str, action: &OwnerAction) -> ActionRow {
        ActionRow {
            id,
            ts: id as u64,
            origin: origin.to_string(),
            kind: action.kind().to_string(),
            body: serde_json::to_value(action).unwrap(),
        }
    }

    fn assign(p: PromptId, start: u32, end: u32, l: Label) -> OwnerAction {
        OwnerAction::Assign {
            prompt: p,
            start,
            end,
            label: l,
        }
    }

    #[test]
    fn actions_round_trip_through_json() {
        let p = PromptId::derive("mac", 1, "x");
        let a = assign(p, 3, 9, Label::Project("harbor".into()));
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["type"], "assign");
        assert_eq!(v["label"], "project:harbor");
        assert_eq!(serde_json::from_value::<OwnerAction>(v).unwrap(), a);
        let req: ActionRequest = serde_json::from_value(json!({
            "type": "assign_cluster",
            "members": [{"prompt": p.hex(), "start": 0, "end": 5}],
            "label": "noise"
        }))
        .unwrap();
        assert!(matches!(req, ActionRequest::AssignCluster { .. }));
        assert!(serde_json::from_value::<ActionRequest>(json!({"type": "nope"})).is_err());
    }

    #[test]
    fn a_later_pin_overrides_an_earlier_one_where_they_overlap() {
        let p = PromptId::derive("mac", 1, "x");
        let rows = vec![
            row(1, "inbox", &assign(p, 0, 100, Label::Project("a".into()))),
            row(2, "inbox", &assign(p, 40, 100, Label::Project("b".into()))),
        ];
        let st = fold(&rows);
        let a = st.pin_for(&p, Span::new(0, 30)).unwrap();
        let b = st.pin_for(&p, Span::new(50, 90)).unwrap();
        assert_eq!(a.label, Label::Project("a".into()));
        assert_eq!(b.label, Label::Project("b".into()));
        assert!(st.pin_for(&p, Span::new(200, 220)).is_none());
        // a unit mostly outside a pin is not pinned by it
        assert!(st.pin_for(&p, Span::new(90, 190)).is_none());
    }

    #[test]
    fn retract_removes_an_action_from_the_current_state_but_not_the_log() {
        let p = PromptId::derive("mac", 1, "x");
        let rows = vec![
            row(1, "inbox", &assign(p, 0, 10, Label::Project("a".into()))),
            row(2, "inbox", &assign(p, 0, 10, Label::Project("b".into()))),
            row(3, "inbox", &OwnerAction::Retract { action: 2 }),
        ];
        let st = fold(&rows);
        assert_eq!(
            st.pin_for(&p, Span::new(0, 10)).unwrap().label,
            Label::Project("a".into())
        );
        assert_eq!(st.live_actions, vec![(1, "assign")]);
        assert!(st.retracted.contains(&2));
    }

    #[test]
    fn registry_actions_and_forget_fold_in_order() {
        let p = PromptId::derive("mac", 1, "x");
        let rows = vec![
            row(
                1,
                "cli",
                &OwnerAction::CreateProject {
                    name: "Marketing".into(),
                    description: "site".into(),
                },
            ),
            row(
                2,
                "cli",
                &OwnerAction::AddAlias {
                    project: "marketing".into(),
                    text: "mkt".into(),
                },
            ),
            row(
                3,
                "cli",
                &OwnerAction::MergeProject {
                    from: "old".into(),
                    into: "marketing".into(),
                },
            ),
            row(4, "cli", &OwnerAction::Forget { prompt: p }),
        ];
        let st = fold(&rows);
        assert_eq!(
            st.registry.created,
            vec![("Marketing".to_string(), "site".to_string())]
        );
        assert_eq!(st.registry.aliases.len(), 1);
        assert_eq!(
            st.registry.merges,
            vec![("old".to_string(), "marketing".to_string())]
        );
    }

    #[test]
    fn gold_origin_is_kept_on_each_pin() {
        let p = PromptId::derive("mac", 1, "x");
        let rows = vec![
            row(1, "gold", &assign(p, 0, 10, Label::General)),
            row(2, "inbox", &assign(p, 20, 30, Label::Noise)),
        ];
        let st = fold(&rows);
        let origins: Vec<Origin> = st.pins[&p].iter().map(|x| x.origin).collect();
        assert_eq!(origins, [Origin::Gold, Origin::Inbox]);
    }

    #[test]
    fn unreadable_rows_are_skipped_not_fatal() {
        let bad = ActionRow {
            id: 1,
            ts: 1,
            origin: "inbox".into(),
            kind: "assign".into(),
            body: json!({"type": "assign"}),
        };
        let st = fold(&[bad]);
        assert_eq!(st.pin_count(), 0);
    }
}
