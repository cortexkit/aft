//! Shared consent/v1 plan card bodies for the daemon requester and responders.
//!
//! A reply can approve only the pending request on the daemon-owned connection,
//! after that connection's trust and active registration are rechecked. Matching
//! these body fields is necessary, never sufficient authority. Rendering a card
//! or asserting that a terminal showed a diff is not approval.

use serde::{Deserialize, Serialize};
pub use subc_config::{
    CanonicalError, ConfigFieldDirection, ConfigFieldText, Digest, FieldDirection, InputVector,
    Plan,
};

pub const CONSENT_V1: &str = "consent/v1";

/// The control op name by which a surface says that it keeps a card without an
/// end: it honours [`ConsentRequest::waits`]. A surface that doesn't advertise
/// it may answer `declined` when its own time runs out, so the service ends the
/// request first and never takes that answer for a person's.
pub const CONSENT_WAITS_V1: &str = "consent.waits/v1";

/// The control op name by which a surface says that a yes counts only for what
/// the person could see: it refuses an approval of a card with content that it
/// can't describe, shows characters that hide or reorder text, and doesn't take
/// an old answer for a new one. The service sends settings cards to no other
/// surface.
pub const CONSENT_STRICT_V1: &str = "consent.strict/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum ConsentProtocol {
    #[serde(rename = "consent/v1")]
    V1,
}

crate::config::open_string_enum! {
    /// Only an explicit approved answer can approve; future decisions fail closed.
    /// `Declined` is a person's "no". `Expired` says that the card ended without
    /// a person's answer; it never restores or changes a file.
    ConsentDecision { Approved => "approved", Declined => "declined", Expired => "expired" }
}
impl ConsentDecision {
    pub fn is_approved(&self) -> bool {
        matches!(self, Self::Approved)
    }
}

crate::config::open_string_enum! {
    /// How the change of an author came into a settings file.
    ///
    /// `Command` means only that the file changed while a command of the agent
    /// ran. Say it like that: the agent may not have changed the file itself.
    ConfigAuthorBy { Tool => "tool", Command => "command" }
}
impl From<crate::session::ConfigEditBy> for ConfigAuthorBy {
    fn from(by: crate::session::ConfigEditBy) -> Self {
        match by {
            crate::session::ConfigEditBy::Tool => Self::Tool,
            crate::session::ConfigEditBy::Command => Self::Command,
        }
    }
}

/// An agent that changed a settings file of a plan. For display only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigPlanAuthor {
    /// Absent when the session wasn't one of a named agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub by: ConfigAuthorBy,
    /// Whether a worker of this agent made the change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker: bool,
    /// What the agent wrote about its command. It can say anything, so show it
    /// as a quotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
impl ConfigPlanAuthor {
    pub fn new(by: impl Into<ConfigAuthorBy>) -> Self {
        Self {
            agent_id: None,
            by: by.into(),
            worker: false,
            description: None,
        }
    }
}

/// Who changed the file that a change is in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigAuthorRow {
    /// Positions in the list of authors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<usize>,
    /// Whether a person, a program or somebody unknown changed the file, too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub others: bool,
}
impl ConfigAuthorRow {
    pub fn new(authors: Vec<usize>, others: bool) -> Self {
        Self { authors, others }
    }
}

/// The [`ConsentAnswer::id`] of the answer that approves the plan.
pub const ANSWER_APPROVE: &str = "approve";
/// The [`ConsentAnswer::id`] of the answer that declines it.
pub const ANSWER_DECLINE: &str = "decline";

/// A [`ConsentRequest::note_code`]: a "no" leaves the file as it is, and its new
/// values have no effect.
pub const NOTE_LEAVES_THE_FILE: &str = "leaves_the_file";
/// A [`ConsentRequest::note_code`]: a "no" puts the approved contents back into
/// the file. It comes without a `note`, because a surface's usual words say so.
pub const NOTE_RESTORES_THE_FILE: &str = "restores_the_file";

/// One of a card's two answers in words. A surface goes by the id, never by the
/// position. The words change nothing about what the answer means.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConsentAnswer {
    pub id: String,
    /// 1 to 40 characters on one line, as plain text.
    pub label: String,
}
impl ConsentAnswer {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
        }
    }
}

/// What a surface shows instead of its usual words for the two answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AnswerWords<'a> {
    pub approve: &'a str,
    pub decline: &'a str,
    pub note: &'a str,
}

/// Canonical plan view and exact approval binding, not a caller-composed summary.
///
/// `field_directions` and `field_texts` say what the plan's changes mean. Each
/// has one row for every entry of `plan.changeset.fields`, in the same order, or
/// is empty, which means that the daemon didn't compute it. Neither is part of
/// what a person approves: whoever shows them must also show the path and the
/// plain values when asked.
///
/// `authors` and `field_authors` say who changed the settings files, as far as
/// that was known when the card was filed. They are for display only, too.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsentRequest {
    protocol: ConsentProtocol,
    pub plan_digest: Digest,
    pub base_revision: u64,
    pub input_vector: InputVector,
    pub plan: Plan,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_directions: Vec<ConfigFieldDirection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_texts: Vec<ConfigFieldText>,
    /// Everybody whom a row of `field_authors` names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<ConfigPlanAuthor>,
    /// One row for every change, in the plan's order. Empty means that nothing
    /// is known about any of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_authors: Vec<ConfigAuthorRow>,
    /// The card waits until somebody answers or the service withdraws it with
    /// CANCEL, also for days. Sent only to a surface that advertises
    /// [`CONSENT_WAITS_V1`]. It isn't part of the plan or its digest.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waits: bool,
    /// Ask for a new answer instead of recovering an earlier one for this plan.
    /// Sent only to a surface that advertises `approver.keys/v1`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh_answer: bool,
    /// The digest of the waiting card whose place this one takes. The surface
    /// answers that request with [`ConsentDecision::Expired`] once the new card
    /// stands; no CANCEL comes for it. Outside the plan and its digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Digest>,
    /// What the two answers do, in words, for a card about which the surface's
    /// usual words would mislead. Read them with [`Self::answer_words`]. Outside
    /// the plan and its digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<ConsentAnswer>,
    /// One sentence to show with [`Self::answers`], of 1 to 240 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// What [`Self::note`] says, for a surface that has words of its own in the
    /// person's language, such as [`NOTE_LEAVES_THE_FILE`]. A surface that
    /// doesn't know the code shows the words it was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_code: Option<String>,
}
impl ConsentRequest {
    /// Builds the request from the plan alone, so its digest, revision and
    /// input vector always describe the plan the card shows.
    pub fn new(plan: Plan) -> Result<Self, CanonicalError> {
        Ok(Self {
            protocol: ConsentProtocol::V1,
            plan_digest: plan.digest()?,
            base_revision: plan.base_revision,
            input_vector: plan.input_vector.clone(),
            plan,
            field_directions: Vec::new(),
            field_texts: Vec::new(),
            authors: Vec::new(),
            field_authors: Vec::new(),
            waits: false,
            fresh_answer: false,
            replaces: None,
            answers: Vec::new(),
            note: None,
            note_code: None,
        })
    }

    /// Whether each change loosens a protection, in the plan's order.
    pub fn with_field_directions(mut self, rows: Vec<ConfigFieldDirection>) -> Self {
        self.field_directions = rows;
        self
    }

    /// Each change in words, in the plan's order.
    pub fn with_field_texts(mut self, rows: Vec<ConfigFieldText>) -> Self {
        self.field_texts = rows;
        self
    }

    /// Who changed the settings files: the authors, and for each change in the
    /// plan's order the positions of those who changed its file.
    pub fn with_authors(
        mut self,
        authors: Vec<ConfigPlanAuthor>,
        rows: Vec<ConfigAuthorRow>,
    ) -> Self {
        self.authors = authors;
        self.field_authors = rows;
        self
    }

    /// The same request for a card without an end.
    pub fn waiting(mut self) -> Self {
        self.waits = true;
        self
    }

    /// The same request, taking the place of the waiting card for `earlier`.
    pub fn replacing(mut self, earlier: Digest) -> Self {
        self.replaces = Some(earlier);
        self
    }

    /// The words for the two answers and the sentence beside them. `None` means
    /// that the surface uses its usual words: the service sent none, or something
    /// else than exactly the two answers and one sentence that fit.
    pub fn answer_words(&self) -> Option<AnswerWords<'_>> {
        fn fits(text: &str, most: usize) -> bool {
            (1..=most).contains(&text.chars().count())
                && !text.trim().is_empty()
                && !text.chars().any(subc_config::safety_line_forbidden)
        }
        let label = |id: &str| {
            let answer = self.answers.iter().find(|answer| answer.id == id)?;
            fits(&answer.label, 40).then_some(answer.label.as_str())
        };
        if self.answers.len() != 2 {
            return None;
        }
        Some(AnswerWords {
            approve: label(ANSWER_APPROVE)?,
            decline: label(ANSWER_DECLINE)?,
            note: self.note.as_deref().filter(|note| fits(note, 240))?,
        })
    }

    /// Whether the binding fields describe the carried plan. A responder shows
    /// and answers only a consistent request, so a card can never display one
    /// plan while its approval binds another.
    pub fn is_consistent(&self) -> bool {
        self.plan
            .digest()
            .is_ok_and(|digest| digest == self.plan_digest)
            && self.base_revision == self.plan.base_revision
            && self.input_vector == self.plan.input_vector
    }
}

/// A response echoes every approval binding. Unknown decisions decode for
/// diagnostics but never approve. Decline, timeout or disconnect applies nothing.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentResponse {
    protocol: ConsentProtocol,
    pub plan_digest: Digest,
    pub base_revision: u64,
    pub input_vector: InputVector,
    pub decision: ConsentDecision,
    /// What the device signed for this yes. Only on a yes, and only to a service that lists
    /// [`TAKE_OVER_OP`](crate::approver::TAKE_OVER_OP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<crate::approver::ApprovalProof>,
}
impl ConsentResponse {
    pub fn new(request: &ConsentRequest, decision: ConsentDecision) -> Self {
        Self {
            protocol: ConsentProtocol::V1,
            plan_digest: request.plan_digest.clone(),
            base_revision: request.base_revision,
            input_vector: request.input_vector.clone(),
            decision,
            proof: None,
        }
    }

    /// Check body binding only. The caller must additionally authenticate the
    /// response connection and the still-pending request before consuming it.
    pub fn approves(&self, request: &ConsentRequest) -> bool {
        self.decision.is_approved()
            && self.plan_digest == request.plan_digest
            && self.base_revision == request.base_revision
            && self.input_vector == request.input_vector
    }
}
