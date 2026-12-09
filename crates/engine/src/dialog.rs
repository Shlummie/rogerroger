//! omp dialogs that can be answered by voice, shared by the omp client
//! (which reads them from the bridge) and the router (which turns speech into an answer).

use serde::{Deserialize, Serialize};

/// One question of an open `ask` dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Question {
    pub id: String,
    pub question: String,
    /// Option labels in display order.
    pub options: Vec<String>,
    pub multi: bool,
    /// The labels of the options the form preselects; a text field's preset value. An answer
    /// that leaves this question out keeps them.
    pub defaults: Vec<String>,
    /// The form won't be sent while this question has no answer.
    pub required: bool,
}

/// An open `ask` dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PendingAsk {
    pub call_id: String,
    pub questions: Vec<Question>,
}

/// An open plan review.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PendingPlan {
    pub review_id: String,
    pub title: Option<String>,
}

/// A tool approval waiting for the keyboard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PendingApproval {
    pub tool_call_id: String,
    pub tool_name: String,
}

/// Everything open in one session (`pending` in `GET /v1/status`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Pending {
    pub ask: Option<PendingAsk>,
    pub plan_review: Option<PendingPlan>,
    pub approvals: Vec<PendingApproval>,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.ask.is_none() && self.plan_review.is_none() && self.approvals.is_empty()
    }
}

/// The answer to one `ask` question (`answers[]` of `POST /v1/ask/answer`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskAnswer {
    pub id: String,
    /// Chosen option labels, exactly as offered.
    pub selected: Vec<String>,
    /// Free text for "Other".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
}

/// What a spoken reply to an open dialog means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// `POST /v1/ask/answer`.
    Ask { call_id: String, answers: Vec<AskAnswer> },
    /// `POST /v1/plan-review/answer`; choice is "execute" | "compact" | "keep" | "refine" | "save".
    Plan { review_id: String, choice: String, feedback: Option<String> },
    /// "deny": the waiting tool call is denied (`POST /v1/approval`); with a `reason`, or when
    /// the bridge can't answer that dialog, every pending approval through a steer prompt
    /// `deny: <reason>`.
    Deny { tool_call_id: String, reason: Option<String> },
    /// "approve", "approve it", "allow it": that tool call is approved once (`POST /v1/approval`).
    Approve(String),
    /// A yes, or "approve …" with more words, while only a tool approval is open: said how to
    /// answer it.
    ApproveHow,
}
