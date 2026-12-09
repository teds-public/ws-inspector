use serde::{Deserialize, Serialize};

use crate::Direction;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum Pattern {
    Substring(String),
    /// JavaScript regular expression source; it is compiled in the page.
    Regex(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Action {
    Drop,
    Delay {
        ms: u64,
    },
    Duplicate,
    /// Replaces the matched part, or the whole text message when the rule has no pattern.
    Replace {
        with: String,
    },
}

impl Action {
    pub fn label(&self) -> String {
        match self {
            Action::Drop => "drop".into(),
            Action::Delay { ms } => format!("delay {ms}ms"),
            Action::Duplicate => "duplicate".into(),
            Action::Replace { with } => format!("replace with {with:?}"),
        }
    }
}

/// Message-level fault rule. Rules run in order inside the page; the first whose
/// conditions match and whose probability roll succeeds applies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub id: u64,
    pub enabled: bool,
    /// Empty matches every WebSocket URL.
    pub url_contains: String,
    pub direction: Option<Direction>,
    pub pattern: Option<Pattern>,
    /// 0.0 to 1.0.
    pub probability: f64,
    pub action: Action,
}

impl Rule {
    pub fn new(id: u64) -> Self {
        Rule {
            id,
            enabled: true,
            url_contains: String::new(),
            direction: None,
            pattern: None,
            probability: 1.0,
            action: Action::Drop,
        }
    }
}
