use serde::{Deserialize, Serialize};

use crate::model::field::FieldId;

/// An AI-submitted Proposed Fill held visibly distinct from user content until accepted or rejected.
/// Never baked into exported PDFs while pending.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposedFill {
    pub id: String,
    pub field_id: FieldId,
    pub page_index: usize,
    pub value: String,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub rationale: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProposalKind {
    Fill { proposal_id: String, field_id: FieldId },
    Shape { shape_id: String },
}

/// Unified entry shown in the `:copen` quickfix-style review menu and navigated by `]p` / `[p`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalSummary {
    pub page_index: usize,
    pub kind: ProposalKind,
    pub label: String,
    pub preview: String,
    pub rationale: Option<String>,
}
