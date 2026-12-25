//! The `requests` ledger: one row per request, insert-only.
//!
//! There is no `UPDATE` on `requests` anywhere in toker and the [Store API
//! exposed for it](super::Store) has no update or delete method — the ledger
//! only grows. The column list lives once, as the nullable [RequestRow]
//! struct plus one insert function; there is deliberately no `Default` or
//! builder, so callers must spell out every field and a new column is a
//! compile error at every call site.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::{
    BindingId, CandidateId, PresentationId, RecordedFacts, RewriteId, RouteFingerprint, RouteId,
    TraceEvent,
};

use super::{Error, Result, rows_of};
use rusqlite::Connection;

/// Proxy-written row kinds. A real API measurement is **not**
/// a variant — it is `None`, which is why [RequestRow::kind] is
/// `Option<RowKind>` and why [is_api_measurement] takes the `Option`.
/// Keep the string forms in sync with the `kind` column comment in the
/// `schema` submodule's migration list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// Quota gate stopped the request (synthetic 200, meter snapshot in `extra`).
    Blocked,
    /// Release-marker gate let a request through with the marker stripped.
    Released,
    /// Cold-gate notice served to the frontend.
    Cold,
    /// Cold gate active but the notice was withheld — silence ≠ breakage.
    ColdQuiet,
    /// A recap on a cold lane was answered by the gate, never forwarded.
    ColdRecap,
    /// Sleep-lock wake/sleep transition.
    Awake,
    /// Non-2xx on a usage path; `status`/`error_type`/`retry_after_ms` set, never priced.
    Error,
    /// Every policy candidate failed preflight, so no upstream send occurred.
    RouteUnavailable,
    /// Re-serialisation drifted from the request bytes (spec: WCANON#rendering); `drift_digest` set.
    FidelityDrift,
    /// A session's allowances were deleted from the TUI: its gate applies again.
    Revoked,
}

impl RowKind {
    /// The stored string form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Released => "released",
            Self::Cold => "cold",
            Self::ColdQuiet => "cold-quiet",
            Self::ColdRecap => "cold-recap",
            Self::Awake => "awake",
            Self::Error => "error",
            Self::RouteUnavailable => "route-unavailable",
            Self::FidelityDrift => "fidelity-drift",
            Self::Revoked => "revoked",
        }
    }

    /// Parse the stored string form; `None` for unknown values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "blocked" => Some(Self::Blocked),
            "released" => Some(Self::Released),
            "cold" => Some(Self::Cold),
            "cold-quiet" => Some(Self::ColdQuiet),
            "cold-recap" => Some(Self::ColdRecap),
            "awake" => Some(Self::Awake),
            "error" => Some(Self::Error),
            "route-unavailable" => Some(Self::RouteUnavailable),
            "fidelity-drift" => Some(Self::FidelityDrift),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }
}

/// Cost in three explicit kinds, never conflated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostKind {
    /// Provider-reported cost (openrouter today).
    Billed,
    /// Catalog-priced (API backends).
    Estimated,
    /// List-price on a subscription — "what is the plan worth?"
    PlanEquivalent,
}

impl CostKind {
    /// The stored string form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Billed => "billed",
            Self::Estimated => "estimated",
            Self::PlanEquivalent => "plan_equivalent",
        }
    }

    /// Parse the stored string form; `None` for unknown values.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "billed" => Some(Self::Billed),
            "estimated" => Some(Self::Estimated),
            "plan_equivalent" => Some(Self::PlanEquivalent),
            _ => None,
        }
    }
}

/// CLI-facing parse ([`CostKind::parse`] with the value spelled out in the
/// error, for `--cost-kind`).
impl std::str::FromStr for CostKind {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            format!("unknown cost kind {s:?} (expected billed, estimated, or plan_equivalent)")
        })
    }
}

/// spec: STORE#not-recorded-is-not-zero: proxy-written rows are never API measurements. A row is an
/// API measurement iff its kind is `None` — that is the whole rule, kept in
/// one place so every consumer (TUI, export) classifies identically.
pub fn is_api_measurement(kind: Option<RowKind>) -> bool {
    kind.is_none()
}

/// Lowercase random 128-bit identity shared by one logical request's attempts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttemptGroupId(String);

impl AttemptGroupId {
    pub fn fresh() -> Self {
        Self(uuid::Uuid::new_v4().simple().to_string())
    }

    pub fn new(value: impl Into<String>) -> std::result::Result<Self, String> {
        let value = value.into();
        if value.len() == 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            Ok(Self(value))
        } else {
            Err("attempt group id must be exactly 32 lowercase hexadecimal characters".into())
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AttemptGroupId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for AttemptGroupId {
    type Err = String;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::new(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildRole {
    Guardian,
}

impl ChildRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Guardian => "guardian",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        (value == "guardian").then_some(Self::Guardian)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationSource {
    CodexGuardian,
}

impl RelationSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::CodexGuardian => "codex_guardian",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        (value == "codex_guardian").then_some(Self::CodexGuardian)
    }
}

/// One validated explicit parent relation. Missing parents remain valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLineage {
    parent_session_id: String,
    child_role: ChildRole,
    relation_source: RelationSource,
}

impl SessionLineage {
    pub fn codex_guardian(raw_session_id: &str) -> Option<Self> {
        let parent_session_id = raw_session_id.strip_prefix("guardian:")?;
        if parent_session_id.is_empty() {
            return None;
        }
        Some(Self {
            parent_session_id: parent_session_id.to_owned(),
            child_role: ChildRole::Guardian,
            relation_source: RelationSource::CodexGuardian,
        })
    }

    pub fn parent_session_id(&self) -> &str {
        &self.parent_session_id
    }

    pub const fn child_role(&self) -> ChildRole {
        self.child_role
    }

    pub const fn relation_source(&self) -> RelationSource {
        self.relation_source
    }
}

pub const ROUTING_TRACE_VERSION: u8 = 2;
pub const MAX_ROUTING_TRACE_EVENTS: usize = 128;
pub const MAX_ROUTING_TRACE_BYTES: usize = 64 * 1024;
pub const MAX_ROUTING_TRACE_MODEL_BYTES: usize = 1_024;

/// Versioned, bounded, content-free routing provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRoutingTrace {
    pub version: u8,
    pub events: Vec<StoredRoutingTraceEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredLookupSource {
    ProfilePresentation,
    ProtocolPresentation,
    ProfileRewrite,
    ProtocolRewrite,
    ProfileDefault,
    ProtocolDefault,
    Compaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredCandidateState {
    Available,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredSkipReason {
    Disabled,
    BindingUnknown,
    ProviderUnconfigured,
    BindingDisabled,
    CredentialUnavailable,
    MissingRequiredCapability,
    LacksServerSafeguards,
    BindingAffinity,
    ModelMissingFromFreshCatalogue,
    ModelUnknown,
    SelectorUnresolved,
    HealthCircuitOpen,
    PreflightFallbackDisabled,
    LocalQuotaStop,
    BilledBoundaryDenied,
    WarmCacheTransitionDenied,
    WarmLaneTransitionDenied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoredRoutingTraceEvent {
    Lookup {
        source: StoredLookupSource,
        presentation_id: Option<PresentationId>,
        rewrite_id: Option<RewriteId>,
    },
    Candidate {
        candidate_id: CandidateId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crossed_from: Option<CandidateId>,
        binding_id: BindingId,
        model: Option<String>,
        state: StoredCandidateState,
        reason: Option<StoredSkipReason>,
    },
    Upgrade {
        from: String,
        to: String,
    },
    Alias {
        from: String,
        to: String,
    },
    /// The route honouring server safeguards left no candidate and was
    /// walked again without them.
    SafeguardsWalkedAgain,
    /// Terminal: no route matched the request, so there was no lookup to
    /// record. Only a route-unavailable row carries it, and then as its only
    /// event.
    NoRoute,
    /// Terminal: a route was chosen (or, for a stale revision, could not be)
    /// and the lane's pin refused the move. It closes the trace of a
    /// route-unavailable row.
    TransitionDenied {
        reason: StoredTransitionDenied,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredTransitionDenied {
    StaleRevision,
    LanePinned,
    LaneNotCold,
    CacheNotCold,
    WarmCacheLoss,
    InvalidCauseIdentity,
}

impl From<crate::policy::TransitionDenied> for StoredTransitionDenied {
    fn from(reason: crate::policy::TransitionDenied) -> Self {
        use crate::policy::TransitionDenied;
        match reason {
            TransitionDenied::StaleRevision => Self::StaleRevision,
            TransitionDenied::LanePinned => Self::LanePinned,
            TransitionDenied::LaneNotCold => Self::LaneNotCold,
            TransitionDenied::CacheNotCold => Self::CacheNotCold,
            TransitionDenied::WarmCacheLoss => Self::WarmCacheLoss,
            TransitionDenied::InvalidCauseIdentity => Self::InvalidCauseIdentity,
        }
    }
}

impl StoredRoutingTrace {
    pub fn from_resolver(events: &[TraceEvent]) -> Result<Self> {
        if events.len() > MAX_ROUTING_TRACE_EVENTS {
            return Err(Error::InvalidRoutingState(
                "routing trace has too many events".into(),
            ));
        }
        let events = events
            .iter()
            .filter_map(StoredRoutingTraceEvent::from_resolver)
            .collect();
        let mut trace = Self {
            version: ROUTING_TRACE_VERSION,
            events,
        };
        if serde_json::to_vec(&trace)?.len() > MAX_ROUTING_TRACE_BYTES {
            // Candidate identity and its closed verdict are the durable
            // decision. Model spellings are optional trace detail and may be
            // omitted when a maximum-sized valid route would otherwise exceed
            // the independent ledger bound.
            for event in &mut trace.events {
                if let StoredRoutingTraceEvent::Candidate { model, .. } = event {
                    *model = None;
                }
            }
        }
        trace.validate()?;
        Ok(trace)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if !matches!(self.version, 1 | ROUTING_TRACE_VERSION) {
            return Err(Error::InvalidRoutingState(
                "unsupported routing trace version".into(),
            ));
        }
        if self.events.len() > MAX_ROUTING_TRACE_EVENTS {
            return Err(Error::InvalidRoutingState(
                "routing trace has too many events".into(),
            ));
        }
        let mut previous_candidate = None;
        let last = self.events.len().saturating_sub(1);
        for (position, event) in self.events.iter().enumerate() {
            event.validate()?;
            if event.is_terminal() && position != last {
                return Err(Error::InvalidRoutingState(
                    "routing trace continues past its terminal event".into(),
                ));
            }
            if let StoredRoutingTraceEvent::Candidate {
                candidate_id,
                crossed_from,
                ..
            } = event
            {
                if self.version == 1 && crossed_from.is_some() {
                    return Err(Error::InvalidRoutingState(
                        "routing trace v1 carries crossed-edge evidence".into(),
                    ));
                }
                if let Some(source) = crossed_from
                    && (previous_candidate.as_ref() != Some(source) || source == candidate_id)
                {
                    return Err(Error::InvalidRoutingState(
                        "routing trace crossed edge is inconsistent".into(),
                    ));
                }
                previous_candidate = Some(candidate_id.clone());
            }
        }
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_ROUTING_TRACE_BYTES {
            return Err(Error::InvalidRoutingState(
                "routing trace exceeds its byte limit".into(),
            ));
        }
        Ok(())
    }
}

impl StoredRoutingTraceEvent {
    fn from_resolver(event: &TraceEvent) -> Option<Self> {
        use crate::policy::{RouteProvenance, SkipReason};
        let event = match event {
            TraceEvent::Lookup(provenance) => {
                let (source, presentation_id, rewrite_id) = match provenance {
                    RouteProvenance::ProfilePresentation(id) => (
                        StoredLookupSource::ProfilePresentation,
                        Some(id.clone()),
                        None,
                    ),
                    RouteProvenance::ProtocolPresentation(id) => (
                        StoredLookupSource::ProtocolPresentation,
                        Some(id.clone()),
                        None,
                    ),
                    RouteProvenance::ProfileRewrite(id) => {
                        (StoredLookupSource::ProfileRewrite, None, Some(id.clone()))
                    }
                    RouteProvenance::ProtocolRewrite(id) => {
                        (StoredLookupSource::ProtocolRewrite, None, Some(id.clone()))
                    }
                    RouteProvenance::ProfileDefault => {
                        (StoredLookupSource::ProfileDefault, None, None)
                    }
                    RouteProvenance::ProtocolDefault => {
                        (StoredLookupSource::ProtocolDefault, None, None)
                    }
                    RouteProvenance::Compaction => (StoredLookupSource::Compaction, None, None),
                };
                Self::Lookup {
                    source,
                    presentation_id,
                    rewrite_id,
                }
            }
            TraceEvent::Candidate(evidence) => {
                let (state, reason) = match &evidence.result {
                    Ok(()) => (StoredCandidateState::Available, None),
                    Err(reason) => (
                        StoredCandidateState::Skipped,
                        Some(match reason {
                            SkipReason::LocalQuotaStop => StoredSkipReason::LocalQuotaStop,
                            SkipReason::Disabled => StoredSkipReason::Disabled,
                            SkipReason::BindingUnknown => StoredSkipReason::BindingUnknown,
                            SkipReason::ProviderUnconfigured => {
                                StoredSkipReason::ProviderUnconfigured
                            }
                            SkipReason::BindingDisabled => StoredSkipReason::BindingDisabled,
                            SkipReason::CredentialUnavailable => {
                                StoredSkipReason::CredentialUnavailable
                            }
                            SkipReason::MissingRequiredCapability => {
                                StoredSkipReason::MissingRequiredCapability
                            }
                            SkipReason::LacksServerSafeguards => {
                                StoredSkipReason::LacksServerSafeguards
                            }
                            SkipReason::BindingAffinity => StoredSkipReason::BindingAffinity,
                            SkipReason::ModelMissingFromFreshCatalogue => {
                                StoredSkipReason::ModelMissingFromFreshCatalogue
                            }
                            SkipReason::ModelUnknown => StoredSkipReason::ModelUnknown,
                            SkipReason::SelectorUnresolved => StoredSkipReason::SelectorUnresolved,
                            SkipReason::HealthCircuitOpen => StoredSkipReason::HealthCircuitOpen,
                            SkipReason::PreflightFallbackDisabled => {
                                StoredSkipReason::PreflightFallbackDisabled
                            }
                            SkipReason::BilledBoundaryDenied => {
                                StoredSkipReason::BilledBoundaryDenied
                            }
                            SkipReason::WarmCacheTransitionDenied => {
                                StoredSkipReason::WarmCacheTransitionDenied
                            }
                            SkipReason::WarmLaneTransitionDenied => {
                                StoredSkipReason::WarmLaneTransitionDenied
                            }
                        }),
                    ),
                };
                Self::Candidate {
                    candidate_id: evidence.candidate_id.clone(),
                    crossed_from: evidence.crossed_from.clone(),
                    binding_id: evidence.binding_id.clone(),
                    model: evidence
                        .model
                        .as_ref()
                        .filter(|model| model.len() <= MAX_ROUTING_TRACE_MODEL_BYTES)
                        .cloned(),
                    state,
                    reason,
                }
            }
            TraceEvent::Upgrade { from, to } => {
                if from.len() > MAX_ROUTING_TRACE_MODEL_BYTES
                    || to.len() > MAX_ROUTING_TRACE_MODEL_BYTES
                {
                    return None;
                }
                Self::Upgrade {
                    from: from.clone(),
                    to: to.clone(),
                }
            }
            TraceEvent::SafeguardsWalkedAgain => Self::SafeguardsWalkedAgain,
            TraceEvent::Alias { from, to } => {
                if from.len() > MAX_ROUTING_TRACE_MODEL_BYTES
                    || to.len() > MAX_ROUTING_TRACE_MODEL_BYTES
                {
                    return None;
                }
                Self::Alias {
                    from: from.clone(),
                    to: to.clone(),
                }
            }
        };
        Some(event)
    }

    fn is_terminal(&self) -> bool {
        matches!(self, Self::NoRoute | Self::TransitionDenied { .. })
    }

    fn validate(&self) -> Result<()> {
        let bounded = |value: &str| {
            if value.len() > MAX_ROUTING_TRACE_MODEL_BYTES {
                Err(Error::InvalidRoutingState(
                    "routing trace model identity exceeds its byte limit".into(),
                ))
            } else {
                Ok(())
            }
        };
        match self {
            Self::Lookup {
                source,
                presentation_id,
                rewrite_id,
            } => {
                let valid = match source {
                    StoredLookupSource::ProfilePresentation
                    | StoredLookupSource::ProtocolPresentation => {
                        presentation_id.is_some() && rewrite_id.is_none()
                    }
                    StoredLookupSource::ProfileRewrite | StoredLookupSource::ProtocolRewrite => {
                        presentation_id.is_none() && rewrite_id.is_some()
                    }
                    StoredLookupSource::ProfileDefault
                    | StoredLookupSource::ProtocolDefault
                    | StoredLookupSource::Compaction => {
                        presentation_id.is_none() && rewrite_id.is_none()
                    }
                };
                if !valid {
                    return Err(Error::InvalidRoutingState(
                        "routing trace lookup identity is inconsistent".into(),
                    ));
                }
            }
            Self::Candidate {
                model,
                state,
                reason,
                ..
            } => {
                if model.as_deref().is_some_and(str::is_empty) {
                    return Err(Error::InvalidRoutingState(
                        "routing trace model identity is empty".into(),
                    ));
                }
                if let Some(model) = model {
                    bounded(model)?;
                }
                if (*state == StoredCandidateState::Available) != reason.is_none() {
                    return Err(Error::InvalidRoutingState(
                        "routing trace candidate state is inconsistent".into(),
                    ));
                }
            }
            Self::Upgrade { from, to } | Self::Alias { from, to } => {
                if from.is_empty() || to.is_empty() {
                    return Err(Error::InvalidRoutingState(
                        "routing trace transition model is empty".into(),
                    ));
                }
                bounded(from)?;
                bounded(to)?;
            }
            Self::NoRoute | Self::SafeguardsWalkedAgain | Self::TransitionDenied { .. } => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AttemptIndex(i64);

impl AttemptIndex {
    pub const fn zero() -> Self {
        Self(0)
    }

    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }

    pub const fn get(self) -> i64 {
        self.0
    }
}

impl TryFrom<i64> for AttemptIndex {
    type Error = String;

    fn try_from(value: i64) -> std::result::Result<Self, Self::Error> {
        (value >= 0)
            .then_some(Self(value))
            .ok_or_else(|| "attempt index must be non-negative".to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptProvenance {
    pub attempt_group_id: AttemptGroupId,
    pub attempt_index: AttemptIndex,
    pub reason: AttemptReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptReason {
    Initial,
    ThinkingNegotiation,
    SafeguardsNegotiation,
    Authentication,
    ModelNotFound,
    RateLimit,
    ProviderQuota,
    Overload,
    ServerError,
    TransportBeforeAccept,
    AmbiguousTransport,
}

impl From<crate::policy::FailureClass> for AttemptReason {
    fn from(failure: crate::policy::FailureClass) -> Self {
        match failure {
            crate::policy::FailureClass::Authentication => Self::Authentication,
            crate::policy::FailureClass::ModelNotFound => Self::ModelNotFound,
            crate::policy::FailureClass::RateLimit => Self::RateLimit,
            crate::policy::FailureClass::ProviderQuota => Self::ProviderQuota,
            crate::policy::FailureClass::Overload => Self::Overload,
            crate::policy::FailureClass::ServerError => Self::ServerError,
            crate::policy::FailureClass::TransportBeforeAccept => Self::TransportBeforeAccept,
            crate::policy::FailureClass::AmbiguousTransport => Self::AmbiguousTransport,
        }
    }
}

impl AttemptReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::ThinkingNegotiation => "thinking_negotiation",
            Self::SafeguardsNegotiation => "safeguards_negotiation",
            Self::Authentication => "authentication",
            Self::ModelNotFound => "model_not_found",
            Self::RateLimit => "rate_limit",
            Self::ProviderQuota => "provider_quota",
            Self::Overload => "overload",
            Self::ServerError => "server_error",
            Self::TransportBeforeAccept => "transport_before_accept",
            Self::AmbiguousTransport => "ambiguous_transport",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "initial" => Self::Initial,
            "thinking_negotiation" => Self::ThinkingNegotiation,
            "safeguards_negotiation" => Self::SafeguardsNegotiation,
            "authentication" => Self::Authentication,
            "model_not_found" => Self::ModelNotFound,
            "rate_limit" => Self::RateLimit,
            "provider_quota" => Self::ProviderQuota,
            "overload" => Self::Overload,
            "server_error" => Self::ServerError,
            "transport_before_accept" => Self::TransportBeforeAccept,
            "ambiguous_transport" => Self::AmbiguousTransport,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestLookupProvenance {
    ProfilePresentation(PresentationId),
    ProtocolPresentation(PresentationId),
    ProfileRewrite(RewriteId),
    ProtocolRewrite(RewriteId),
    ProfileDefault,
    ProtocolDefault,
    Compaction,
}

impl RequestLookupProvenance {
    /// What kind of record matched: the stored `lookup_kind`.
    pub fn kind(&self) -> LookupKind {
        match self {
            Self::ProfilePresentation(_) | Self::ProtocolPresentation(_) => {
                LookupKind::Presentation
            }
            Self::ProfileRewrite(_) | Self::ProtocolRewrite(_) => LookupKind::Rewrite,
            Self::ProfileDefault | Self::ProtocolDefault => LookupKind::Default,
            Self::Compaction => LookupKind::Compaction,
        }
    }

    /// The scope it matched in: the stored `lookup_scope`. A compaction's
    /// route is chosen by the compaction policy, which has no scope.
    pub fn scope(&self) -> Option<LookupScope> {
        match self {
            Self::ProfilePresentation(_) | Self::ProfileRewrite(_) | Self::ProfileDefault => {
                Some(LookupScope::Profile)
            }
            Self::ProtocolPresentation(_) | Self::ProtocolRewrite(_) | Self::ProtocolDefault => {
                Some(LookupScope::Protocol)
            }
            Self::Compaction => None,
        }
    }
}

/// What kind of record decided a request's route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupKind {
    Presentation,
    Rewrite,
    Default,
    Compaction,
}

impl LookupKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Presentation => "presentation",
            Self::Rewrite => "rewrite",
            Self::Default => "default",
            Self::Compaction => "compaction",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "presentation" => Self::Presentation,
            "rewrite" => Self::Rewrite,
            "default" => Self::Default,
            "compaction" => Self::Compaction,
            _ => return None,
        })
    }
}

/// Whether a record that matched belongs to the request's profile or to its
/// protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupScope {
    Profile,
    Protocol,
}

impl LookupScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Protocol => "protocol",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "profile" => Self::Profile,
            "protocol" => Self::Protocol,
            _ => return None,
        })
    }
}

impl From<&crate::policy::RouteProvenance> for RequestLookupProvenance {
    fn from(provenance: &crate::policy::RouteProvenance) -> Self {
        use crate::policy::RouteProvenance;
        match provenance {
            RouteProvenance::ProfilePresentation(id) => Self::ProfilePresentation(id.clone()),
            RouteProvenance::ProtocolPresentation(id) => Self::ProtocolPresentation(id.clone()),
            RouteProvenance::ProfileRewrite(id) => Self::ProfileRewrite(id.clone()),
            RouteProvenance::ProtocolRewrite(id) => Self::ProtocolRewrite(id.clone()),
            RouteProvenance::ProfileDefault => Self::ProfileDefault,
            RouteProvenance::ProtocolDefault => Self::ProtocolDefault,
            RouteProvenance::Compaction => Self::Compaction,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRouteProvenance {
    pub policy_revision_id: i64,
    /// The route the request resolved to. A request that matched no route, or
    /// whose lane was pinned to a revision the service cannot see yet, has
    /// none; only a route-unavailable row may lack it.
    pub route: Option<ResolvedRoute>,
    pub trace: StoredRoutingTrace,
    pub outcome: PolicyRoutingOutcome,
    /// The facts the resolver was given. Every row written now carries them;
    /// a row from before they were recorded has none, and reads as lacking
    /// them rather than as having been given nothing (spec: RPROV).
    pub facts: Option<RecordedFacts>,
}

/// How a request found its route: the lookup that matched, and the route's
/// identity at that revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoute {
    pub lookup: RequestLookupProvenance,
    pub route_id: RouteId,
    pub route_fingerprint: RouteFingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyRoutingOutcome {
    Attempt {
        candidate_id: CandidateId,
        baseline_model: String,
    },
    RouteUnavailable {
        attempt_group_id: AttemptGroupId,
    },
    QuotaBlocked {
        candidate_id: CandidateId,
        baseline_model: String,
    },
}

impl PolicyRouteProvenance {
    pub fn from_route_unavailable(
        policy_revision_id: i64,
        route_id: RouteId,
        route_fingerprint: RouteFingerprint,
        provenance: &crate::policy::RouteProvenance,
        trace: &[TraceEvent],
        attempt_group_id: AttemptGroupId,
        facts: RecordedFacts,
    ) -> Result<Self> {
        Ok(Self {
            policy_revision_id,
            route: Some(ResolvedRoute {
                lookup: provenance.into(),
                route_id,
                route_fingerprint,
            }),
            trace: StoredRoutingTrace::from_resolver(trace)?,
            outcome: PolicyRoutingOutcome::RouteUnavailable { attempt_group_id },
            facts: Some(facts),
        })
    }

    /// No route matched the request under this revision.
    pub fn from_no_route(
        policy_revision_id: i64,
        attempt_group_id: AttemptGroupId,
        facts: RecordedFacts,
    ) -> Result<Self> {
        let trace = StoredRoutingTrace {
            version: ROUTING_TRACE_VERSION,
            events: vec![StoredRoutingTraceEvent::NoRoute],
        };
        trace.validate()?;
        Ok(Self {
            policy_revision_id,
            route: None,
            trace,
            outcome: PolicyRoutingOutcome::RouteUnavailable { attempt_group_id },
            facts: Some(facts),
        })
    }

    /// The lane's pin refused the move. `route` is what the resolver chose
    /// before the refusal, which a stale revision never reaches.
    pub fn from_transition_denied(
        policy_revision_id: i64,
        route: Option<(
            RouteId,
            RouteFingerprint,
            &crate::policy::RouteProvenance,
            &[TraceEvent],
        )>,
        reason: crate::policy::TransitionDenied,
        attempt_group_id: AttemptGroupId,
        facts: RecordedFacts,
    ) -> Result<Self> {
        let denied = StoredRoutingTraceEvent::TransitionDenied {
            reason: reason.into(),
        };
        let (route, mut trace) = match route {
            Some((route_id, route_fingerprint, provenance, events)) => (
                Some(ResolvedRoute {
                    lookup: provenance.into(),
                    route_id,
                    route_fingerprint,
                }),
                StoredRoutingTrace::from_resolver(events)?,
            ),
            None => (
                None,
                StoredRoutingTrace {
                    version: ROUTING_TRACE_VERSION,
                    events: Vec::new(),
                },
            ),
        };
        trace.events.push(denied);
        trace.validate()?;
        Ok(Self {
            policy_revision_id,
            route,
            trace,
            outcome: PolicyRoutingOutcome::RouteUnavailable { attempt_group_id },
            facts: Some(facts),
        })
    }

    pub(crate) fn from_quota_stop(plan: &crate::policy::AttemptPlan) -> Result<Option<Self>> {
        let mut plan = plan.clone();
        crate::policy::resolve::mark_quota_stop(
            &mut plan.trace,
            plan.candidate_id.as_ref(),
            &plan.effective_model,
        );
        let Some(mut routing) = Self::from_attempt_plan(&plan)? else {
            return Ok(None);
        };
        if let PolicyRoutingOutcome::Attempt {
            candidate_id,
            baseline_model,
        } = routing.outcome
        {
            routing.outcome = PolicyRoutingOutcome::QuotaBlocked {
                candidate_id,
                baseline_model,
            };
        }
        Ok(Some(routing))
    }

    pub fn from_attempt_plan(plan: &crate::policy::AttemptPlan) -> Result<Option<Self>> {
        let Some(policy_revision_id) = plan.policy_revision else {
            return Ok(None);
        };
        let route_id = plan.route_id.clone().ok_or_else(|| {
            Error::InvalidRoutingState("policy attempt is missing its route id".into())
        })?;
        let route_fingerprint = plan.route_fingerprint.clone().ok_or_else(|| {
            Error::InvalidRoutingState("policy attempt is missing its route fingerprint".into())
        })?;
        let candidate_id = plan.candidate_id.clone().ok_or_else(|| {
            Error::InvalidRoutingState("policy attempt is missing its candidate id".into())
        })?;
        Ok(Some(Self {
            policy_revision_id,
            route: Some(ResolvedRoute {
                lookup: (&plan.provenance).into(),
                route_id,
                route_fingerprint,
            }),
            trace: StoredRoutingTrace::from_resolver(&plan.trace)?,
            outcome: PolicyRoutingOutcome::Attempt {
                candidate_id,
                baseline_model: plan.baseline_model.clone(),
            },
            facts: Some(plan.facts.clone()),
        }))
    }
}

/// The server safeguards columns of one row (spec: SLEDGR#fields-that-need-care).
/// `asked` is absent on a row that predates the columns and on a request
/// outside the Messages frontend; the rest are present only where it is true.
/// None of them holds the ask or a result, only whether each happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SafeguardsRow {
    pub asked: Option<bool>,
    /// The serving binding's effective support.
    pub support: Option<crate::routing::CapabilityEvidence>,
    /// A rejection mark was held against the serving binding.
    pub marked: Option<bool>,
    /// The response carried results.
    pub results_seen: Option<bool>,
    /// The results reached the client.
    pub results_replayed: Option<bool>,
    /// Honouring the ask skipped a candidate.
    pub skipped_candidate: Option<bool>,
    /// The route was walked again without the ask.
    pub walked_again: Option<bool>,
}

/// One `requests` row: the complete column list as a single struct. Field
/// names match their SQL columns one-to-one. Every field except `ts_ms` is
/// an `Option` — absence is stored and read back as NULL, never as zero or
/// `""` (spec: STORE#not-recorded-is-not-zero) — and no field carries prompt/completion/system/tool
/// text, only digests, counts, and lengths (spec: SEC#no-prompt-or-completion-content-is-recorded).
///
/// Where a kind carries a kind-specific payload, the common kinds get
/// explicit columns (gate provenance, `drift_digest`, the `error` triple)
/// so they are queryable; payloads whose shape is meter-source-dependent
/// go in the JSON `extra` column instead — e.g. a `blocked` row's meter
/// snapshot and context tokens, which mirror whatever source fed the gate.
/// `Default` is every field absent, which is what a row carrying no
/// observation is — including `ts_ms`, which defaults to the epoch and
/// so is one a caller always sets.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RequestRow {
    /// Row id, assigned by SQLite on insert; `None` while inserting.
    pub id: Option<i64>,
    /// Epoch milliseconds; the only required column — every row has a time.
    pub ts_ms: i64,
    /// Wall-clock request duration in milliseconds.
    pub duration_ms: Option<i64>,
    /// Proxy-written kind; `None` marks a real API measurement.
    pub kind: Option<RowKind>,
    /// Frontend protocol: 'anthropic' | 'openai_chat' | 'openai_responses'.
    pub frontend: Option<String>,
    /// Backend provider id.
    pub provider: Option<String>,
    /// Route, `frontend:backend`.
    pub route: Option<String>,
    /// Frontend-provided session identity, when known.
    pub session_id: Option<String>,
    /// Ping-lane marker; ping lanes never hold the sleep lock.
    pub ping: Option<bool>,
    /// Non-secret digest of the credential that reached the provider.
    pub credential_digest: Option<super::CredentialDigest>,
    /// Stable account number once the digest was resolved.
    pub account_number: Option<i64>,
    /// Model as reported back by the provider.
    pub model: Option<String>,
    /// Model string verbatim from the provider, pre-normalisation.
    pub raw_model: Option<String>,
    /// Model the frontend asked for, `provider/model` routing included.
    pub requested_model: Option<String>,
    /// Model that actually served the request, after middleware rewrites.
    pub effective_model: Option<String>,
    /// Input token bucket.
    pub input: Option<i64>,
    /// Cache-read token bucket.
    pub cache_read: Option<i64>,
    /// Total cache-write tokens, when only the total is known.
    pub cache_write_total: Option<i64>,
    /// 5-minute-TTL cache-write share.
    pub cache_write_5m: Option<i64>,
    /// 1-hour-TTL cache-write share.
    pub cache_write_1h: Option<i64>,
    /// Output token bucket.
    pub output: Option<i64>,
    /// Reasoning token bucket.
    pub reasoning: Option<i64>,
    /// Agentic iterations used.
    pub iterations: Option<i64>,
    /// Web search executions used.
    pub web_searches: Option<i64>,
    /// Code executions used.
    pub code_execs: Option<i64>,
    /// Whether the 5m/1h split above is a known split, not an apportioned guess.
    pub ttl_split_known: Option<bool>,
    /// Which usage metrics the provider's usage object actually contained,
    /// metric→bool; distinguishes "reported zero" from "absent".
    pub usage_presence: Option<Value>,
    /// Provider usage JSON verbatim, byte-exact — openrouter's
    /// `usage.cost`/`cost_details` live here. Deliberately a `String`, not a
    /// `Value`, so nothing ever re-serialises it (ledger parity).
    pub usage_raw: Option<String>,
    /// Cost in USD, in the kind below — one number, one meaning.
    pub cost_usd: Option<f64>,
    /// Which of the three cost semantics produced `cost_usd`.
    pub cost_kind: Option<CostKind>,
    /// Parsed meter snapshot as of the response; only kinds explicitly
    /// allowed to carry a stale copy ever set this.
    pub rate_limits: Option<Value>,
    /// Request body size in bytes.
    pub req_bytes: Option<i64>,
    /// Message count in the request.
    pub req_messages: Option<i64>,
    /// Tool definitions in the request.
    pub req_tools: Option<i64>,
    /// Digest of the tool list.
    pub tools_hash: Option<String>,
    /// System prompt length in characters (digest/length only — no content).
    pub system_chars: Option<i64>,
    /// Digest of the full system prompt.
    pub system_hash: Option<String>,
    /// Per-block system digests/lengths as JSON (no content).
    pub system_blocks: Option<Value>,
    /// Number of system messages after normalisation.
    pub system_messages: Option<i64>,
    /// Compaction generation count for the lane.
    pub compact_generations: Option<i64>,
    /// Request was a summarisation pass (compaction), 0/1.
    pub summarising: Option<bool>,
    /// Where the system prompt changed against the lane's previous row, as
    /// `{delta, where}` (counts and offsets, no content), computed at
    /// capture. NULL is not "unchanged": it is also every row before
    /// capture-time localisation existed, a lane's first row, and a change
    /// whose baseline ladders could not be found.
    pub system_change: Option<Value>,
    /// Cumulative system-text prefix digests (a JSON array as text). Kept
    /// only on a lane's first row and on rows whose system prompt changed;
    /// a row whose prompt matched its lane predecessor drops it, so the
    /// latest row in the lane carrying the same `system_hash` holds it.
    /// Earlier toker rows carry it on every row.
    pub system_ladder: Option<String>,
    /// System-text suffix digests (a JSON array as text), kept on the same
    /// rows as `system_ladder`.
    pub system_tail: Option<String>,
    /// Quota gate was on when this row was written.
    pub gate_on: Option<bool>,
    /// Cold gate was on when this row was written.
    pub cold_on: Option<bool>,
    /// Force-newest rewrite moved the model from here.
    pub forced_from: Option<String>,
    /// …to here.
    pub forced_to: Option<String>,
    /// Safety downgrade moved the model from here.
    pub downgraded_from: Option<String>,
    /// …to here.
    pub downgraded_to: Option<String>,
    /// Cache-control markers were stripped from the request, 0/1.
    pub cache_stripped: Option<bool>,
    /// System prompts were merged for this request, 0/1.
    pub system_merged: Option<bool>,
    /// Batch model routing provenance, JSON array of from→to mappings.
    pub model_mappings: Option<Value>,
    /// Re-serialisation divergence digest (kind='fidelity-drift').
    pub drift_digest: Option<String>,
    /// HTTP status (kind='error'; also gate-relevant statuses).
    pub status: Option<i64>,
    /// Error type string (kind='error').
    pub error_type: Option<String>,
    /// Retry-after in milliseconds (kind='error').
    pub retry_after_ms: Option<i64>,
    /// Kind-specific payload as JSON, for the kinds whose data is
    /// meter-source-dependent — see the struct docs for the split.
    pub extra: Option<Value>,
    /// Beta/modifier flags from the request.
    pub betas: Option<String>,
    /// Geographic serving edge, when the provider reports one.
    pub geo: Option<String>,
    /// Provider's fast/low-latency tier flag, when reported.
    pub fast: Option<bool>,
    /// Selected backend binding. Rows written before policy routing may carry
    /// it without policy provenance; a policy actual attempt must carry the
    /// selected binding while a preflight terminal must not.
    pub binding_id: Option<BindingId>,
    /// One actual upstream send's identity. Preflight-only terminals have no
    /// attempt.
    pub attempt: Option<AttemptProvenance>,
    /// Closed policy-routing provenance, absent on non-routing rows and on
    /// rows written before policy routing.
    pub policy_routing: Option<PolicyRouteProvenance>,
    /// What the request's ask for server safeguards came to, content-free.
    pub safeguards: SafeguardsRow,
    pub lineage: Option<SessionLineage>,
    /// Epoch milliseconds at which the server began handling the request,
    /// as against `ts_ms`, when the row was written. `None` on rows from
    /// before it was recorded.
    pub started_ms: Option<i64>,
}

struct FlatPolicyRouting<'a> {
    policy_revision_id: i64,
    presentation_id: Option<&'a PresentationId>,
    rewrite_id: Option<&'a RewriteId>,
    policy_route_id: Option<&'a RouteId>,
    route_fingerprint: Option<&'a RouteFingerprint>,
    candidate_id: Option<&'a CandidateId>,
    baseline_model: Option<&'a str>,
    terminal_group_id: Option<&'a AttemptGroupId>,
    trace: &'a StoredRoutingTrace,
    lookup_kind: Option<LookupKind>,
    lookup_scope: Option<LookupScope>,
    facts: Option<&'a RecordedFacts>,
}

impl<'a> From<&'a PolicyRouteProvenance> for FlatPolicyRouting<'a> {
    fn from(routing: &'a PolicyRouteProvenance) -> Self {
        let (presentation_id, rewrite_id) = match routing.route.as_ref().map(|route| &route.lookup)
        {
            Some(
                RequestLookupProvenance::ProfilePresentation(id)
                | RequestLookupProvenance::ProtocolPresentation(id),
            ) => (Some(id), None),
            Some(
                RequestLookupProvenance::ProfileRewrite(id)
                | RequestLookupProvenance::ProtocolRewrite(id),
            ) => (None, Some(id)),
            Some(
                RequestLookupProvenance::ProfileDefault
                | RequestLookupProvenance::ProtocolDefault
                | RequestLookupProvenance::Compaction,
            )
            | None => (None, None),
        };
        let (candidate_id, baseline_model, terminal_group_id) = match &routing.outcome {
            PolicyRoutingOutcome::Attempt {
                candidate_id,
                baseline_model,
            }
            | PolicyRoutingOutcome::QuotaBlocked {
                candidate_id,
                baseline_model,
            } => (Some(candidate_id), Some(baseline_model.as_str()), None),
            PolicyRoutingOutcome::RouteUnavailable { attempt_group_id } => {
                (None, None, Some(attempt_group_id))
            }
        };
        Self {
            policy_revision_id: routing.policy_revision_id,
            presentation_id,
            rewrite_id,
            policy_route_id: routing.route.as_ref().map(|route| &route.route_id),
            route_fingerprint: routing.route.as_ref().map(|route| &route.route_fingerprint),
            candidate_id,
            baseline_model,
            terminal_group_id,
            trace: &routing.trace,
            lookup_kind: routing.route.as_ref().map(|route| route.lookup.kind()),
            lookup_scope: routing
                .route
                .as_ref()
                .and_then(|route| route.lookup.scope()),
            facts: routing.facts.as_ref(),
        }
    }
}

impl PolicyRouteProvenance {
    /// The route, the lookup it came from, the trace and the outcome agree.
    /// The row-level checks (kind, binding, attempt) are the caller's.
    fn validate_shape(&self) -> Result<()> {
        self.trace.validate()?;
        let terminal = self.trace.events.last().filter(|event| event.is_terminal());
        match &self.route {
            Some(route) => {
                let expected_lookup = match &route.lookup {
                    RequestLookupProvenance::ProfilePresentation(id) => {
                        (StoredLookupSource::ProfilePresentation, Some(id), None)
                    }
                    RequestLookupProvenance::ProtocolPresentation(id) => {
                        (StoredLookupSource::ProtocolPresentation, Some(id), None)
                    }
                    RequestLookupProvenance::ProfileRewrite(id) => {
                        (StoredLookupSource::ProfileRewrite, None, Some(id))
                    }
                    RequestLookupProvenance::ProtocolRewrite(id) => {
                        (StoredLookupSource::ProtocolRewrite, None, Some(id))
                    }
                    RequestLookupProvenance::ProfileDefault => {
                        (StoredLookupSource::ProfileDefault, None, None)
                    }
                    RequestLookupProvenance::ProtocolDefault => {
                        (StoredLookupSource::ProtocolDefault, None, None)
                    }
                    RequestLookupProvenance::Compaction => {
                        (StoredLookupSource::Compaction, None, None)
                    }
                };
                let actual_lookup = self.trace.events.first().and_then(|event| match event {
                    StoredRoutingTraceEvent::Lookup {
                        source,
                        presentation_id,
                        rewrite_id,
                    } => Some((*source, presentation_id.as_ref(), rewrite_id.as_ref())),
                    _ => None,
                });
                if actual_lookup != Some(expected_lookup) {
                    return Err(Error::InvalidRoutingState(
                        "policy lookup disagrees with its trace".into(),
                    ));
                }
                if matches!(terminal, Some(StoredRoutingTraceEvent::NoRoute)) {
                    return Err(Error::InvalidRoutingState(
                        "a trace that found a route cannot say none matched".into(),
                    ));
                }
            }
            None => {
                // Nothing was looked up, so the trace is the one reason.
                if !matches!(self.trace.events.len(), 1) || terminal.is_none() {
                    return Err(Error::InvalidRoutingState(
                        "a routeless policy trace is exactly its terminal event".into(),
                    ));
                }
            }
        }
        match &self.outcome {
            PolicyRoutingOutcome::Attempt { .. } | PolicyRoutingOutcome::QuotaBlocked { .. } => {
                if self.route.is_none() || terminal.is_some() {
                    return Err(Error::InvalidRoutingState(
                        "an actual attempt has a route and no terminal trace event".into(),
                    ));
                }
            }
            PolicyRoutingOutcome::RouteUnavailable { .. } => {}
        }
        Ok(())
    }
}

fn validate_request_provenance(row: &RequestRow) -> Result<()> {
    if let Some(routing) = &row.policy_routing {
        routing.validate_shape()?;
        match &routing.outcome {
            PolicyRoutingOutcome::Attempt { baseline_model, .. } => {
                if baseline_model.is_empty() || row.binding_id.is_none() || row.attempt.is_none() {
                    return Err(Error::InvalidRoutingState(
                        "invalid policy routing attempt".into(),
                    ));
                }
                if row.kind == Some(RowKind::RouteUnavailable) {
                    return Err(Error::InvalidRoutingState(
                        "actual attempt cannot be route-unavailable".into(),
                    ));
                }
            }
            PolicyRoutingOutcome::QuotaBlocked { baseline_model, .. } => {
                if row.kind != Some(RowKind::Blocked)
                    || row.attempt.is_some()
                    || row.binding_id.is_none()
                    || baseline_model.is_empty()
                {
                    return Err(Error::InvalidRoutingState(
                        "invalid policy quota stop".into(),
                    ));
                }
            }
            PolicyRoutingOutcome::RouteUnavailable { .. } => {
                if row.kind != Some(RowKind::RouteUnavailable)
                    || row.binding_id.is_some()
                    || row.attempt.is_some()
                {
                    return Err(Error::InvalidRoutingState(
                        "invalid route-unavailable terminal".into(),
                    ));
                }
            }
        }
    } else if row.kind == Some(RowKind::RouteUnavailable) {
        return Err(Error::InvalidRoutingState(
            "route-unavailable requires policy routing provenance".into(),
        ));
    }
    if let Some(attempt) = &row.attempt {
        if row.binding_id.is_none() {
            return Err(Error::InvalidRoutingState(
                "actual attempt requires a selected binding".into(),
            ));
        }
        let index = attempt.attempt_index.get();
        if (index == 0) != (attempt.reason == AttemptReason::Initial) {
            return Err(Error::InvalidRoutingState(
                "attempt index disagrees with its reason".into(),
            ));
        }
    }
    if let Some(lineage) = &row.lineage {
        if row
            .session_id
            .as_deref()
            .is_none_or(|child| child == lineage.parent_session_id)
        {
            return Err(Error::InvalidRoutingState(
                "lineage requires a distinct child session id".into(),
            ));
        }
        if (lineage.child_role, lineage.relation_source)
            != (ChildRole::Guardian, RelationSource::CodexGuardian)
        {
            return Err(Error::InvalidRoutingState(
                "unsupported lineage evidence".into(),
            ));
        }
    }
    Ok(())
}

/// Insert one row. The only writer to `requests`; named parameters keep the
/// SQL columns and the bound fields aligned. The statement is cached on the
/// connection, so the batch path ([insert_batch]) parses it once.
pub(super) fn insert(conn: &Connection, row: &RequestRow) -> Result<()> {
    // JSON columns are serialised once up front; usage_raw is already text
    // and passes through verbatim.
    let usage_presence = super::opt_json_to_text(&row.usage_presence)?;
    let rate_limits = super::opt_json_to_text(&row.rate_limits)?;
    let system_blocks = super::opt_json_to_text(&row.system_blocks)?;
    let system_change = super::opt_json_to_text(&row.system_change)?;
    let model_mappings = super::opt_json_to_text(&row.model_mappings)?;
    let extra = super::opt_json_to_text(&row.extra)?;
    validate_request_provenance(row)?;
    let flattened = row.policy_routing.as_ref().map(FlatPolicyRouting::from);
    let routing_trace = flattened
        .as_ref()
        .map(|routing| serde_json::to_string(routing.trace))
        .transpose()?;
    let kind = row.kind.map(RowKind::as_str);
    let cost_kind = row.cost_kind.map(CostKind::as_str);
    let facts = flattened.as_ref().and_then(|routing| routing.facts);
    // The matched record is recorded with the facts and never without them: a
    // row from before they were recorded stays as it was, and reads as
    // lacking both.
    let lookup = flattened
        .as_ref()
        .filter(|routing| routing.facts.is_some())
        .and_then(|routing| routing.lookup_kind.map(|kind| (kind, routing.lookup_scope)));
    let facts_capabilities = facts
        .map(|facts| serde_json::to_string(&facts.required_capabilities))
        .transpose()?;
    let lane_state = facts.and_then(|facts| match &facts.lane {
        crate::policy::facts::RecordedLane::Read(lane) => Some(lane.as_ref()),
        _ => None,
    });
    let lane_pin = lane_state.and_then(|lane| lane.pin.as_ref());

    let mut stmt = conn.prepare_cached(
        "INSERT INTO requests (
            ts_ms, duration_ms, kind, frontend, provider, route, session_id, ping,
            credential_digest, account_number,
            model, raw_model, requested_model, effective_model,
            input, cache_read, cache_write_total, cache_write_5m, cache_write_1h,
            output, reasoning, iterations, web_searches, code_execs, ttl_split_known,
            usage_presence, usage_raw, cost_usd, cost_kind, rate_limits,
            req_bytes, req_messages, req_tools, tools_hash,
            system_chars, system_hash, system_blocks, system_messages,
            compact_generations, summarising, system_change, system_ladder, system_tail,
            gate_on, cold_on, forced_from, forced_to, downgraded_from, downgraded_to,
            cache_stripped, system_merged, model_mappings, drift_digest,
            status, error_type, retry_after_ms, extra, betas, geo, fast,
            policy_revision_id, presentation_id, rewrite_id, policy_route_id,
            route_fingerprint, candidate_id, binding_id, baseline_model,
            attempt_group_id, attempt_index, fallback_reason, routing_trace,
            parent_session_id, child_role, relation_source,
            safeguards_asked, safeguards_support, safeguards_marked,
            safeguards_results_seen, safeguards_results_replayed,
            safeguards_skipped_candidate, safeguards_walked_again,
            facts_recorded, facts_profile, facts_protocol, facts_requested_model,
            facts_prompt_bound, facts_message_count, facts_tool_count,
            facts_capabilities, facts_asks_safeguards, facts_binding_affinity,
            facts_class, lookup_kind, lookup_scope,
            facts_lane, facts_lane_route_fingerprint, facts_lane_candidate_id,
            facts_lane_binding_id, facts_lane_effective_model,
            facts_lane_forced_from, facts_lane_forced_to, started_ms
        ) VALUES (
            :ts_ms, :duration_ms, :kind, :frontend, :provider, :route, :session_id, :ping,
            :credential_digest, :account_number,
            :model, :raw_model, :requested_model, :effective_model,
            :input, :cache_read, :cache_write_total, :cache_write_5m, :cache_write_1h,
            :output, :reasoning, :iterations, :web_searches, :code_execs, :ttl_split_known,
            :usage_presence, :usage_raw, :cost_usd, :cost_kind, :rate_limits,
            :req_bytes, :req_messages, :req_tools, :tools_hash,
            :system_chars, :system_hash, :system_blocks, :system_messages,
            :compact_generations, :summarising, :system_change, :system_ladder, :system_tail,
            :gate_on, :cold_on, :forced_from, :forced_to, :downgraded_from, :downgraded_to,
            :cache_stripped, :system_merged, :model_mappings, :drift_digest,
            :status, :error_type, :retry_after_ms, :extra, :betas, :geo, :fast,
            :policy_revision_id, :presentation_id, :rewrite_id, :policy_route_id,
            :route_fingerprint, :candidate_id, :binding_id, :baseline_model,
            :attempt_group_id, :attempt_index, :fallback_reason, :routing_trace,
            :parent_session_id, :child_role, :relation_source,
            :safeguards_asked, :safeguards_support, :safeguards_marked,
            :safeguards_results_seen, :safeguards_results_replayed,
            :safeguards_skipped_candidate, :safeguards_walked_again,
            :facts_recorded, :facts_profile, :facts_protocol, :facts_requested_model,
            :facts_prompt_bound, :facts_message_count, :facts_tool_count,
            :facts_capabilities, :facts_asks_safeguards, :facts_binding_affinity,
            :facts_class, :lookup_kind, :lookup_scope,
            :facts_lane, :facts_lane_route_fingerprint, :facts_lane_candidate_id,
            :facts_lane_binding_id, :facts_lane_effective_model,
            :facts_lane_forced_from, :facts_lane_forced_to, :started_ms
        )",
    )?;
    stmt.execute(rusqlite::named_params! {
        ":ts_ms": row.ts_ms,
        ":duration_ms": row.duration_ms,
        ":kind": kind,
        ":frontend": row.frontend,
        ":provider": row.provider,
        ":route": row.route,
        ":session_id": row.session_id,
        ":ping": row.ping,
        ":credential_digest": row.credential_digest.as_ref().map(super::CredentialDigest::as_str),
        ":account_number": row.account_number,
        ":model": row.model,
        ":raw_model": row.raw_model,
        ":requested_model": row.requested_model,
        ":effective_model": row.effective_model,
        ":input": row.input,
        ":cache_read": row.cache_read,
        ":cache_write_total": row.cache_write_total,
        ":cache_write_5m": row.cache_write_5m,
        ":cache_write_1h": row.cache_write_1h,
        ":output": row.output,
        ":reasoning": row.reasoning,
        ":iterations": row.iterations,
        ":web_searches": row.web_searches,
        ":code_execs": row.code_execs,
        ":ttl_split_known": row.ttl_split_known,
        ":usage_presence": usage_presence,
        ":usage_raw": row.usage_raw,
        ":cost_usd": row.cost_usd,
        ":cost_kind": cost_kind,
        ":rate_limits": rate_limits,
        ":req_bytes": row.req_bytes,
        ":req_messages": row.req_messages,
        ":req_tools": row.req_tools,
        ":tools_hash": row.tools_hash,
        ":system_chars": row.system_chars,
        ":system_hash": row.system_hash,
        ":system_blocks": system_blocks,
        ":system_messages": row.system_messages,
        ":compact_generations": row.compact_generations,
        ":summarising": row.summarising,
        ":system_change": system_change,
        ":system_ladder": row.system_ladder,
        ":system_tail": row.system_tail,
        ":gate_on": row.gate_on,
        ":cold_on": row.cold_on,
        ":forced_from": row.forced_from,
        ":forced_to": row.forced_to,
        ":downgraded_from": row.downgraded_from,
        ":downgraded_to": row.downgraded_to,
        ":cache_stripped": row.cache_stripped,
        ":system_merged": row.system_merged,
        ":model_mappings": model_mappings,
        ":drift_digest": row.drift_digest,
        ":status": row.status,
        ":error_type": row.error_type,
        ":retry_after_ms": row.retry_after_ms,
        ":extra": extra,
        ":betas": row.betas,
        ":geo": row.geo,
        ":fast": row.fast,
        ":policy_revision_id": flattened.as_ref().map(|routing| routing.policy_revision_id),
        ":presentation_id": flattened.as_ref().and_then(|routing| routing.presentation_id).map(PresentationId::as_str),
        ":rewrite_id": flattened.as_ref().and_then(|routing| routing.rewrite_id).map(RewriteId::as_str),
        ":policy_route_id": flattened.as_ref().and_then(|routing| routing.policy_route_id).map(RouteId::as_str),
        ":route_fingerprint": flattened.as_ref().and_then(|routing| routing.route_fingerprint).map(ToString::to_string),
        ":candidate_id": flattened.as_ref().and_then(|routing| routing.candidate_id).map(CandidateId::as_str),
        ":binding_id": row.binding_id.as_ref().map(BindingId::as_str),
        ":baseline_model": flattened.as_ref().and_then(|routing| routing.baseline_model),
        ":attempt_group_id": row.attempt.as_ref().map(|attempt| attempt.attempt_group_id.as_str()).or_else(|| flattened.as_ref().and_then(|routing| routing.terminal_group_id).map(AttemptGroupId::as_str)),
        ":attempt_index": row.attempt.as_ref().map(|attempt| attempt.attempt_index.get()),
        ":fallback_reason": row.attempt.as_ref().map(|attempt| attempt.reason.as_str()),
        ":routing_trace": routing_trace,
        ":parent_session_id": row.lineage.as_ref().map(|value| value.parent_session_id.as_str()),
        ":child_role": row.lineage.as_ref().map(|value| value.child_role.as_str()),
        ":relation_source": row.lineage.as_ref().map(|value| value.relation_source.as_str()),
        ":safeguards_asked": row.safeguards.asked,
        ":safeguards_support": row.safeguards.support.map(crate::routing::CapabilityEvidence::as_str),
        ":safeguards_marked": row.safeguards.marked,
        ":safeguards_results_seen": row.safeguards.results_seen,
        ":safeguards_results_replayed": row.safeguards.results_replayed,
        ":safeguards_skipped_candidate": row.safeguards.skipped_candidate,
        ":safeguards_walked_again": row.safeguards.walked_again,
        ":facts_recorded": facts.map(|_| 1),
        ":facts_profile": facts.and_then(|facts| facts.profile.as_ref()).map(crate::policy::ProfileId::as_str),
        ":facts_protocol": facts.map(|facts| crate::policy::facts::protocol_name(facts.protocol)),
        ":facts_requested_model": facts.and_then(|facts| facts.requested_model.as_deref()),
        ":facts_prompt_bound": facts.map(|facts| i64::try_from(facts.prompt_bound).unwrap_or(i64::MAX)),
        ":facts_message_count": facts.and_then(|facts| facts.message_count).map(|count| i64::try_from(count).unwrap_or(i64::MAX)),
        ":facts_tool_count": facts.map(|facts| i64::try_from(facts.tool_count).unwrap_or(i64::MAX)),
        ":facts_capabilities": facts_capabilities,
        ":facts_asks_safeguards": facts.map(|facts| facts.asks_server_safeguards),
        ":facts_binding_affinity": facts.and_then(|facts| facts.binding_affinity.as_ref()).map(BindingId::as_str),
        ":facts_class": facts.map(|facts| crate::policy::facts::class_name(facts.class)),
        ":lookup_kind": lookup.map(|(kind, _)| kind.as_str()),
        ":lookup_scope": lookup.and_then(|(_, scope)| scope).map(LookupScope::as_str),
        ":facts_lane": facts.and_then(|facts| crate::policy::facts::lane_name(&facts.lane)),
        ":facts_lane_route_fingerprint": lane_pin.map(|pin| pin.route_fingerprint.to_string()),
        ":facts_lane_candidate_id": lane_pin.map(|pin| pin.candidate_id.to_string()),
        ":facts_lane_binding_id": lane_pin.map(|pin| pin.binding_id.to_string()),
        ":facts_lane_effective_model": lane_pin.map(|pin| pin.effective_model.as_str()),
        ":facts_lane_forced_from": lane_state.and_then(|lane| lane.forced_from.as_deref()),
        ":facts_lane_forced_to": lane_state.and_then(|lane| lane.forced_to.as_deref()),
        ":started_ms": row.started_ms,
    })?;
    Ok(())
}

/// Insert many rows in one transaction — the `toker import` batch path
/// . One transaction per batch keeps a 54 MB ingest from
/// holding one giant write transaction, while a failure can never expose
/// a partial batch: the transaction commits whole or not at all. Returns
/// the first and last assigned row ids (`(None, None)` for an empty
/// batch), so the importer can checkpoint the id range its rows occupy —
/// the undo path for export-style tooling; the insert-only convention
/// means the importer itself never deletes.
pub(super) fn insert_batch(
    conn: &mut Connection,
    rows: &[RequestRow],
) -> Result<(Option<i64>, Option<i64>)> {
    if rows.is_empty() {
        return Ok((None, None));
    }
    let tx = conn.transaction()?;
    let mut first_id = None;
    for row in rows {
        insert(&tx, row)?;
        first_id.get_or_insert_with(|| tx.last_insert_rowid());
    }
    let last_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok((first_id, Some(last_id)))
}

/// The narrow projection of a `requests` row for the quota panel's
/// meter lookback: the four columns the aggregation consumes, nothing
/// else. It exists so that read CANNOT regress into materialising full
/// rows — the full-row reader casts 59 columns and parses six JSON
/// values per row, while the meter read parses one, once, here — so
/// adding a field to this type must be justified against the
/// per-refresh cost of fetching and parsing it across up to the quota
/// lookback's 20 000-row cap (the read runs on the TUI's quota
/// cadence). If the aggregation needs another column, widen it
/// consciously and say why.
///
/// Absence stays absence (spec: STORE#not-recorded-is-not-zero): the gate-flag arm of the
/// filter fetches rows that carry no snapshot at all, so `rate_limits`
/// is `None` there — never an empty object — and the scalars round-trip
/// NULL as `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct MeterRow {
    /// Epoch milliseconds — the window column, from the shared index.
    pub ts_ms: i64,
    /// Proxy-written kind; `None` marks a real API measurement.
    pub kind: Option<RowKind>,
    /// Quota-gate state when the row was written.
    pub gate_on: Option<bool>,
    /// Parsed meter snapshot as of the response; `None` on rows the
    /// gate-flag arm of the filter fetches. Parsed once here and never
    /// re-serialised.
    pub rate_limits: Option<Value>,
    /// The account the row was served on. A reading belongs to the account
    /// that spent it, so the dashboard groups by this rather than pooling
    /// every login's windows into one set of bars. `None` on a row served
    /// before accounts were recorded, or on a credential not yet resolved.
    pub account_number: Option<i64>,
}

/// Rows with `ts_ms >= ts_ms`, oldest first. When the window holds more
/// than `limit` rows, the *newest* `limit` are kept — a caller refreshing a
/// recent window never wants its newest rows silently truncated away.
pub(super) fn requests_since(conn: &Connection, ts_ms: i64, limit: i64) -> Result<Vec<RequestRow>> {
    rows_of(
        conn,
        "SELECT * FROM (
            SELECT * FROM requests WHERE ts_ms >= ?1
            ORDER BY ts_ms DESC, id DESC LIMIT ?2
        ) ORDER BY ts_ms ASC, id ASC",
        [ts_ms, limit],
        read_row,
    )
}

/// The meter lookback's narrow read ([`MeterRow`]s): rows within the
/// window that carry a meter snapshot OR a gate flag, oldest first, cap
/// keeping the newest exactly like [`requests_since`].
///
/// The OR is load-bearing, and the aggregation's own rules fix it:
/// a meter-bearing row needs no other column to contribute (a reading
/// is the snapshot plus `ts_ms`, and `kind` only ever decides whether a
/// *snapshot-carrying* row may baseline a span total), while the
/// gate-seen rule reads `gate_on` from ANY row in the lookback — and
/// the rows that carry the flag without a snapshot are exactly the
/// proxy-written ones (cold notices, releases). A
/// `rate_limits IS NOT NULL` filter would flip an observed gate back
/// to the assumed default. Rows with neither field contribute nothing
/// the aggregation can read, so the filter skips them and the cap
/// keeps the newest rows of what the aggregation can actually consume.
pub(super) fn meter_rows_since(conn: &Connection, ts_ms: i64, limit: i64) -> Result<Vec<MeterRow>> {
    // The inner projection carries `id` only so the outer re-sort can
    // tie-break equal timestamps the same way `requests_since` does;
    // the row reader never reads it.
    rows_of(
        conn,
        "SELECT * FROM (
            SELECT id, ts_ms, kind, gate_on, rate_limits, account_number FROM requests
            WHERE ts_ms >= ?1 AND (rate_limits IS NOT NULL OR gate_on IS NOT NULL)
            ORDER BY ts_ms DESC, id DESC LIMIT ?2
        ) ORDER BY ts_ms ASC, id ASC",
        [ts_ms, limit],
        read_meter_row,
    )
}

/// The furthest 5-hour reset, in epoch seconds, that any API-measured
/// row from `provider` logged at or after `ts_ms` reports; with
/// `ping_only`, only rows the ping header tagged. `None` when no such row
/// carries a numeric `reset5h`.
///
/// The furthest, not the newest: requests finish out of order, each
/// response carrying the figure from when it was served, so any row
/// claiming a window runs until T is proof that it does. And only
/// `kind IS NULL` rows: a blocked or released row's `rate_limits` is the
/// proxy's own last-seen copy, so reading it would report the proxy's
/// staleness as the API's (both learned in the predecessor's log).
pub(super) fn furthest_reset5h(
    conn: &Connection,
    provider: &str,
    account: Option<i64>,
    ts_ms: i64,
    ping_only: bool,
) -> Result<Option<i64>> {
    // A window belongs to an account (spec: GPING#a-window-belongs-to-an-account),
    // so a named account reads only its own rows, and a row naming none feeds
    // no account's answer. `account` is None only where the provider has no
    // accounts Toker can tell apart, and then every row is the one answer.
    let furthest = conn.query_row(
        "SELECT MAX(CAST(json_extract(rate_limits, '$.reset5h') AS INTEGER)) FROM requests
         WHERE ts_ms >= ?1 AND kind IS NULL AND provider = ?2 AND rate_limits IS NOT NULL
           AND json_type(rate_limits, '$.reset5h') IN ('integer', 'real')
           AND (?3 = 0 OR ping = 1)
           AND (?4 IS NULL OR account_number = ?4)",
        (ts_ms, provider, ping_only, account),
        |row| row.get::<_, Option<i64>>(0),
    )?;
    Ok(furthest)
}

/// The account the newest ping-tagged row from `provider` at or after
/// `ts_ms` was served on, which is the account that ping opened a window
/// for. `None` when no such row names one.
pub(super) fn ping_account(conn: &Connection, provider: &str, ts_ms: i64) -> Result<Option<i64>> {
    let account = conn.query_row(
        "SELECT account_number FROM requests
         WHERE ts_ms >= ?1 AND kind IS NULL AND provider = ?2 AND ping = 1
           AND account_number IS NOT NULL
         ORDER BY ts_ms DESC, id DESC LIMIT 1",
        (ts_ms, provider),
        |row| row.get::<_, Option<i64>>("account_number"),
    );
    match account {
        Ok(account) => Ok(account),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether any API-measured row from `provider` logged at or after
/// `ts_ms` carries the ping tag — the readback's "did the ping land at
/// all", separate from whether it carried a reading.
pub(super) fn ping_landed(conn: &Connection, provider: &str, ts_ms: i64) -> Result<bool> {
    let landed = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM requests
         WHERE ts_ms >= ?1 AND kind IS NULL AND provider = ?2 AND ping = 1)",
        (ts_ms, provider),
        |row| row.get::<_, bool>(0),
    )?;
    Ok(landed)
}

/// Read one narrow meter row by column name. Unknown `kind` values are
/// an error, not a silent `None` — the kind column drives the span
/// total's proxy-row exclusion, and a corrupted value must never
/// reclassify a row as an API measurement (spec: STORE#not-recorded-is-not-zero), same as the
/// full-row read.
fn read_meter_row(row: &rusqlite::Row<'_>) -> Result<MeterRow> {
    Ok(MeterRow {
        ts_ms: row.get("ts_ms")?,
        kind: parse_stored(
            "kind",
            row.get::<_, Option<String>>("kind")?,
            RowKind::parse,
        )?,
        gate_on: row.get("gate_on")?,
        rate_limits: super::opt_json_from_text(row.get("rate_limits")?)?,
        account_number: row.get("account_number")?,
    })
}

/// The narrow projection of a `requests` row for the display tick (the
/// sessions/spend/rate/context/tokens refresh): the eighteen columns the
/// dashboard's aggregation consumes, nothing else. Like [`MeterRow`], it
/// exists so that read CANNOT regress into materialising full rows —
/// the full-row reader casts 59 columns and parses six JSON values per
/// row, while the display read parses none (no JSON column is among
/// the eighteen) — so adding a field to this type must be justified
/// against the per-refresh cost of fetching it across up to the
/// display window's 10 000-row cap, re-read on every ledger change
/// (at most once a second): a field added here is a per-read cost
/// decision, made in the open.
///
/// The field set is the display aggregation's ACTUAL reads: the
/// provider·model breakdown labels itself with the backend `provider`
/// column verbatim (the serving-provider → backend → `unknown`
/// fallback chain belongs to [`session_summary`]'s SQL and the
/// `/_toker/session` endpoint, not to the display aggregation), and
/// the token buckets it sums are input, cache_read and output alone —
/// `reasoning` and `cache_write_total` are other consumers' columns.
///
/// The phase-5 growth (display parity with the reference dashboard) adds
/// six columns, each a
/// scalar fetched for exactly one panel read:
///
/// - `req_messages`, `compact_generations` — the sessions table's
///   `msgs`/`cmpct` columns, the latest row's values.
///   Two INTEGERs.
/// - `forced_to` — the `↑` marker's evidence (bright on the latest row,
///   dim when only an earlier one was rewritten). A TEXT
///   column, but written only on the rare rewrite row and read as one
///   short string per row.
/// - `cache_write_5m`, `cache_write_1h` — the tokens panel's two
///   write tiers and the hit-rate denominator's second term.
///   Two more INTEGERs. The context-occupancy sums
///   read them too: anthropic's `input_tokens` excludes cache writes,
///   so a prompt without its write share understates the context.
///   `cache_write_total` alone would not do — the tokens panel
///   renders the TTL tiers separately.
/// - `tools_hash` — the lane key's second half (`session_id` +
///   `tools_hash`), so each session's row reads its MAIN lane: the one
///   whose latest row holds the largest prompt, passing over any a
///   compaction left behind. Without it the latest
///   row of any lane stood in for the session, and a subagent or a
///   utility call landing last moved ctx, model, prompt and idle to a
///   lane that is not the conversation — on the real log 95 of 129
///   multi-request sessions held more than one lane. A TEXT column,
///   but a short digest read as one string per row.
///
/// Absence stays absence (spec: STORE#not-recorded-is-not-zero): every field except `ts_ms`
/// round-trips NULL as `None`, never as zero or `""`. That includes
/// `cache_write_*` — an openai-chat backend has no cache-write metric,
/// and a NULL there is an explicit "not reported", which the
/// aggregation renders as unknown, never as a zero write.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayRow {
    /// Epoch milliseconds — the window column, from the shared index.
    pub ts_ms: i64,
    /// Proxy-written kind; `None` marks a real API measurement.
    pub kind: Option<RowKind>,
    /// Attempt identity for logical request counts. Historical rows have neither.
    pub attempt_group_id: Option<AttemptGroupId>,
    pub attempt_index: Option<AttemptIndex>,
    /// Frontend-provided raw session identity, when known. This remains the
    /// lane and cache key even when [`DisplayRow::lineage`] groups it under a
    /// display parent.
    pub session_id: Option<String>,
    /// Explicit display-only parent relation. Absence means the raw session
    /// stays separate; aggregation must never infer a relation from traffic.
    pub lineage: Option<SessionLineage>,
    /// The request's tool-set digest — with the session, the lane key.
    /// `None` rows share one lane, as the rebuild walk's do.
    pub tools_hash: Option<String>,
    /// Model as reported back by the provider.
    pub model: Option<String>,
    /// Backend provider id.
    pub provider: Option<String>,
    /// Input token bucket.
    pub input: Option<i64>,
    /// Cache-read token bucket.
    pub cache_read: Option<i64>,
    /// 5-minute-TTL cache-write share (the tokens panel's write tier).
    pub cache_write_5m: Option<i64>,
    /// 1-hour-TTL cache-write share (the tokens panel's write tier).
    pub cache_write_1h: Option<i64>,
    /// Output token bucket.
    pub output: Option<i64>,
    /// Reasoning token bucket — the tokens panel's reasoning row (an
    /// INTEGER; rendered when the provider reports
    /// thinking tokens).
    pub reasoning: Option<i64>,
    /// Cost in USD, in the kind below.
    pub cost_usd: Option<f64>,
    /// Which of the three cost semantics produced `cost_usd`.
    pub cost_kind: Option<CostKind>,
    /// The upstream endpoint the backend named (openrouter's
    /// `extra.serving_provider`) — the SPEND panel's per-provider
    /// label. Extracted in SQL (one json_extract per row), so the row
    /// never carries the whole `extra` object.
    pub serving_provider: Option<String>,
    /// Message count in the request (the sessions panel's `msgs`).
    pub req_messages: Option<i64>,
    /// Compaction generation count (the sessions panel's `cmpct`).
    pub compact_generations: Option<i64>,
    /// Force-newest rewrite target — the `↑` marker's evidence.
    pub forced_to: Option<String>,
    /// When the server began handling the request, absent on rows from
    /// before it was recorded.
    pub started_ms: Option<i64>,
    /// The model the request asked for.
    pub requested_model: Option<String>,
    /// The model the request was routed to.
    pub effective_model: Option<String>,
}

/// The display tick's window read ([`DisplayRow`]s): every row with
/// `ts_ms >= ts_ms`, oldest first, cap keeping the newest exactly like
/// [`requests_since`].
///
/// No kind filter, deliberately — unlike [`meter_rows_since`], whose
/// aggregation can consume only snapshot-or-flag rows. The display
/// aggregation consumes every row in the window: measurements for the
/// sessions/spend/rate panels, `error` rows for the error counter and
/// their minute's sparkline flag, `fidelity-drift` rows for the drift
/// counter — and the `window_empty` verdict (true iff the window holds
/// no row of ANY kind) needs the remaining proxy kinds fetched too: a
/// window holding only a cold notice is "rows that measured nothing",
/// not "no data", and filtering those kinds would flip that verdict.
/// So the WHERE is the window alone; the win over the full-row read is
/// the projection, not the filter.
pub(super) fn display_rows_since(
    conn: &Connection,
    ts_ms: i64,
    limit: i64,
) -> Result<Vec<DisplayRow>> {
    // The inner projection carries `id` only so the outer re-sort can
    // tie-break equal timestamps the same way `requests_since` does;
    // the row reader never reads it.
    rows_of(
        conn,
        "SELECT * FROM (
            SELECT id, ts_ms, kind, attempt_group_id, attempt_index,
                   session_id, parent_session_id, child_role, relation_source,
                   tools_hash, model, provider,
                   input, cache_read, cache_write_5m, cache_write_1h, output,
                   reasoning,
                   cost_usd, cost_kind, req_messages, compact_generations, forced_to,
                   started_ms, requested_model, effective_model,
                   json_extract(extra, '$.serving_provider') AS serving_provider
            FROM requests
            WHERE ts_ms >= ?1
            ORDER BY ts_ms DESC, id DESC LIMIT ?2
        ) ORDER BY ts_ms ASC, id ASC",
        [ts_ms, limit],
        read_display_row,
    )
}

/// Read one narrow display row by column name. Unknown `kind`/
/// `cost_kind` strings are an error, not a silent `None` — the kind
/// column decides whether a row is an API measurement at all, and the
/// cost kind decides billed vs priced-but-not-billed, so a corrupted
/// value must never silently reclassify a row (spec: STORE#not-recorded-is-not-zero); same rule
/// as the full-row and meter reads.
fn read_display_row(row: &rusqlite::Row<'_>) -> Result<DisplayRow> {
    Ok(DisplayRow {
        ts_ms: row.get("ts_ms")?,
        kind: parse_stored(
            "kind",
            row.get::<_, Option<String>>("kind")?,
            RowKind::parse,
        )?,
        attempt_group_id: parse_optional_id(
            "requests.attempt_group_id",
            row.get("attempt_group_id")?,
        )?,
        attempt_index: row
            .get::<_, Option<i64>>("attempt_index")?
            .map(AttemptIndex::try_from)
            .transpose()
            .map_err(Error::InvalidRoutingState)?,
        session_id: row.get("session_id")?,
        lineage: read_lineage(row)?,
        tools_hash: row.get("tools_hash")?,
        model: row.get("model")?,
        provider: row.get("provider")?,
        input: row.get("input")?,
        cache_read: row.get("cache_read")?,
        cache_write_5m: row.get("cache_write_5m")?,
        cache_write_1h: row.get("cache_write_1h")?,
        output: row.get("output")?,
        reasoning: row.get("reasoning")?,
        serving_provider: row.get("serving_provider")?,
        cost_usd: row.get("cost_usd")?,
        cost_kind: parse_stored(
            "cost_kind",
            row.get::<_, Option<String>>("cost_kind")?,
            CostKind::parse,
        )?,
        req_messages: row.get("req_messages")?,
        compact_generations: row.get("compact_generations")?,
        forced_to: row.get("forced_to")?,
        started_ms: row.get("started_ms")?,
        requested_model: row.get("requested_model")?,
        effective_model: row.get("effective_model")?,
    })
}

/// The narrow projection of a `requests` row for the cache-rebuilds
/// walk (the TUI's third narrow row, beside [`MeterRow`] and
/// [`DisplayRow`]): the classifier's actual reads, nothing else. The
/// walk runs on the TUI's QUOTA cadence (on new data at most every
/// 10 s, and every 60 s regardless), not the display read —
/// a lane walk needs the 24 h tail that provides each lane's
/// pre-window predecessor (the anti-phantom rule, as the lane
/// docs state it), and
/// that tail is an order of magnitude more rows than the display
/// window holds. Adding a field here is therefore a per-heavy-pass
/// cost decision across up to the rebuild tail's 20 000-row cap.
///
/// Field-by-field, against the classifier's reads:
///
/// - `id` — the row's identity: the lane predecessor reference for the
///   localisation pass, and the tie-break the walk's order relies on.
/// - `ts_ms` — windowing and the idle-gap measurement.
/// - `session_id`, `tools_hash` — the lane key (`session | tools_hash`;
///   `None` hashes share one lane, the shared `?` lane the predecessor's
///   walk used).
/// - `system_hash`, `system_chars`, `system_blocks` — the
///   system-prompt-change test and the "which block changed" half of
///   its localisation. `system_blocks` is the row's ONLY JSON column:
///   a handful of `{hash, chars}` objects, the lightest of the three
///   localisation columns, needed on every system-change rebuild.
///   The heavy ones — the ladders — stay behind the targeted second
///   query ([`localisation_rows`]).
/// - `req_messages` — the subagent-started collapse test
///   (at most ~8 messages after a much larger predecessor).
/// - `compact_generations` — the compaction test, a fact not an
///   inference (a compaction continues a session, so its first message
///   carries the continuation preamble).
/// - `cache_write_total` — the rewritten-token measure against the
///   panel's `REBUILD_MIN` cutoff (tui::rebuilds). The predecessor's
///   walk summed the
///   two TTL shares; the capture folds those shares
///   to this total and the import stores all three, so the one column
///   carries the same number the predecessor's walk computes.
/// - `cache_read`, `input` — the rebuild's prompt shape, for the
///   panel's detail lines.
/// - `model` — the lane's served model, for the detail lines.
///
/// `kind` is absent by construction: the read filters `kind IS NULL`,
/// because a lane's predecessor must be a request the API served — a
/// proxy-written row has no system hash, and read as a predecessor it
/// attributes the next rebuild to a changed system prompt
/// (a proxy-written row is not evidence about any prompt).
/// Absence stays absence on every other column
/// (spec: STORE#not-recorded-is-not-zero): a NULL `cache_write_total` is an unmeasurable
/// rewrite, counted as such, never a zero.
#[derive(Debug, Clone, PartialEq)]
pub struct RebuildRow {
    /// Row id — never NULL on a read (assigned at insert).
    pub id: i64,
    /// Epoch milliseconds — the window column, from the shared index.
    pub ts_ms: i64,
    /// Frontend-provided session identity, when known.
    pub session_id: Option<String>,
    /// Digest of the tool list — the lane key's second half.
    pub tools_hash: Option<String>,
    /// Digest of the full system prompt.
    pub system_hash: Option<String>,
    /// System prompt length in characters (digest/length only).
    pub system_chars: Option<i64>,
    /// Per-block system digests/lengths as JSON — the row's only JSON
    /// column; parsed once here, never re-serialised.
    pub system_blocks: Option<Value>,
    /// Message count in the request.
    pub req_messages: Option<i64>,
    /// Compaction generation count for the lane.
    pub compact_generations: Option<i64>,
    /// Cache-read token bucket (the rebuild's prompt shape).
    pub cache_read: Option<i64>,
    /// Total cache-write tokens — the rewritten-token measure.
    pub cache_write_total: Option<i64>,
    /// Input token bucket (the rebuild's prompt shape).
    pub input: Option<i64>,
    /// Model as reported back by the provider.
    pub model: Option<String>,
}

/// The rebuild walk's tail read ([`RebuildRow`]s): measurement rows
/// (`kind IS NULL`) with `ts_ms >= ts_ms`, oldest first, cap keeping
/// the newest exactly like [`requests_since`].
///
/// The kind filter is the only filter, and it is load-bearing (see
/// [`RebuildRow`]'s docs). The tail must reach back before the display
/// window so every lane whose predecessor predates the window gets
/// its real predecessor — the anti-phantom rule; the caller owns the
/// tail length (the TUI uses 24 h against a ≤ 24 h display window).
pub(super) fn rebuild_rows_since(
    conn: &Connection,
    ts_ms: i64,
    limit: i64,
) -> Result<Vec<RebuildRow>> {
    rows_of(
        conn,
        "SELECT * FROM (
            SELECT id, ts_ms, session_id, tools_hash, system_hash, system_chars,
                   system_blocks, req_messages, compact_generations,
                   cache_read, cache_write_total, input, model
            FROM requests
            WHERE ts_ms >= ?1 AND kind IS NULL
            ORDER BY ts_ms DESC, id DESC LIMIT ?2
        ) ORDER BY ts_ms ASC, id ASC",
        [ts_ms, limit],
        read_rebuild_row,
    )
}

/// Read one narrow rebuild row by column name. No enum columns to
/// guard (the kind filter fixed the only one); the JSON column parses
/// or errors — a corrupted `system_blocks` must fail the walk rather
/// than silently degrading every localisation.
fn read_rebuild_row(row: &rusqlite::Row<'_>) -> Result<RebuildRow> {
    Ok(RebuildRow {
        id: row.get("id")?,
        ts_ms: row.get("ts_ms")?,
        session_id: row.get("session_id")?,
        tools_hash: row.get("tools_hash")?,
        system_hash: row.get("system_hash")?,
        system_chars: row.get("system_chars")?,
        system_blocks: super::opt_json_from_text(row.get("system_blocks")?)?,
        req_messages: row.get("req_messages")?,
        compact_generations: row.get("compact_generations")?,
        cache_read: row.get("cache_read")?,
        cache_write_total: row.get("cache_write_total")?,
        input: row.get("input")?,
        model: row.get("model")?,
    })
}

/// One row of the targeted localisation fetch: the heavy text columns
/// the rebuild walk refuses to carry per row. Ladders and tails are
/// JSON arrays of digests kept at rung-per-8 KiB / rung-per-8-to-64
/// byte density — roughly 1.7 KB per row against a ~0.4 KB block map —
/// so they are fetched only for the rows a system-prompt change was
/// actually attributed to (typically none at all; the handful at most).
///
/// `system_change` rides the same query: the capture-time localisation,
/// which toker writes on a changed row and imported ctp rows carry too.
/// The walk prefers it and re-derives from the ladders only where it is
/// absent (older toker rows, and a change whose baseline capture could not
/// find).
#[derive(Debug, Clone, PartialEq)]
pub struct LocalisationRow {
    /// The row id the fetch was keyed on.
    pub id: i64,
    /// Cumulative system-text digests every 8 KiB, oldest first.
    pub system_ladder: Option<Vec<String>>,
    /// Digests of the system text's last 8…256 bytes in 8-byte steps,
    /// then 320…1024 in 64-byte steps.
    pub system_tail: Option<Vec<String>>,
    /// The capture-time localisation as JSON (`{delta, where}`), when
    /// the row carries one.
    pub system_change: Option<Value>,
}

/// Fetch the localisation columns for a specific set of row ids — the
/// rebuild panel's second, targeted query. Rows are returned in the
/// order SQLite visits them; the caller indexes by `id`. Ids that do
/// not exist (or whose columns are NULL) either read back with `None`
/// fields or are absent from the result; the caller treats both as "no
/// rungs", never as evidence of no change.
pub(super) fn localisation_rows(conn: &Connection, ids: &[i64]) -> Result<Vec<LocalisationRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // ids come from row ids the store itself assigned, so they are
    // integers by construction — interpolated as parameters, never
    // formatted into the SQL.
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT id, system_ladder, system_tail, system_change
         FROM requests WHERE id IN ({placeholders})"
    );
    let mut stmt = conn.prepare(&sql)?;
    let params = rusqlite::params_from_iter(ids.iter());
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let ladder = super::opt_json_from_text(row.get::<_, Option<String>>("system_ladder")?)?;
        let tail = super::opt_json_from_text(row.get::<_, Option<String>>("system_tail")?)?;
        let change = super::opt_json_from_text(row.get::<_, Option<String>>("system_change")?)?;
        out.push(LocalisationRow {
            id: row.get("id")?,
            // A rung list that is not an array of strings is a broken
            // ladder: it localises nothing, so it reads as absent — the
            // line then claims no position rather than a wrong one
            // (spec: STORE#not-recorded-is-not-zero). Invalid JSON already failed the read above.
            system_ladder: string_array(ladder).ok().flatten(),
            system_tail: string_array(tail).ok().flatten(),
            system_change: change,
        });
    }
    Ok(out)
}

/// A stored rung list: JSON `null` stays `None`; a JSON array of
/// strings reads as the rungs; anything else is an error (bad shape),
/// which the callers above deliberately degrade to absence.
fn string_array(
    value: Option<Value>,
) -> std::result::Result<Option<Vec<String>>, serde_json::Error> {
    match value {
        None => Ok(None),
        Some(value) => Ok(Some(serde_json::from_value(value)?)),
    }
}

/// The newest measurement row in a lane that carries a system prompt: the
/// baseline a new request's system prompt is compared with at capture.
/// The lane is `session_id` × `tools_hash` (the lane rule; a session is
/// not a cache entry).
#[derive(Debug, Clone, PartialEq)]
pub struct LaneSystemRow {
    /// Row id.
    pub id: i64,
    /// Epoch milliseconds.
    pub ts_ms: i64,
    /// Digest of the full system prompt; never NULL here (the read
    /// filters on it).
    pub system_hash: String,
    /// System prompt length in UTF-16 units.
    pub system_chars: Option<i64>,
    /// Per-block system digests/lengths as JSON.
    pub system_blocks: Option<Value>,
}

/// The lane's newest measurement row with a system hash ([`LaneSystemRow`]).
///
/// Read from the ledger rather than the lane table: the ledger is never
/// pruned, so a lane idle past the lane table's 30 days still has its
/// baseline, and a restart loses nothing. Proxy-written rows carry no
/// system hash and are excluded by kind as well, since a proxy row is not
/// evidence about any prompt. Ordered by time, not id: imported rows were
/// inserted after toker's own first rows.
pub(super) fn lane_system_predecessor(
    conn: &Connection,
    session_id: &str,
    tools_hash: &str,
) -> Result<Option<LaneSystemRow>> {
    super::row_of(
        conn,
        "SELECT id, ts_ms, system_hash, system_chars, system_blocks
         FROM requests
         WHERE session_id = ?1 AND tools_hash = ?2
           AND kind IS NULL AND system_hash IS NOT NULL
         ORDER BY ts_ms DESC, id DESC LIMIT 1",
        rusqlite::params![session_id, tools_hash],
        |row| {
            Ok(LaneSystemRow {
                id: row.get("id")?,
                ts_ms: row.get("ts_ms")?,
                system_hash: row.get("system_hash")?,
                system_chars: row.get("system_chars")?,
                system_blocks: super::opt_json_from_text(row.get("system_blocks")?)?,
            })
        },
    )
}

/// A system prompt's stored rungs: `(ladder, tail)`, each `None` where the
/// row stored none (an empty ladder is stored as NULL).
pub type StoredLadders = (Option<Vec<String>>, Option<Vec<String>>);

/// The rungs of the newest row in a lane, at or before `(ts_ms, id)`, that
/// carried the system prompt `system_hash` and kept its ladders.
///
/// Keyed on the hash, so the rungs found are always the rungs of that
/// exact prompt: whichever row kept them, it measured the same text. Rows
/// keep ladders only where the prompt changed or the lane began, so the
/// predecessor itself usually has none and this finds the row that
/// introduced its prompt. `None` when no such row exists, which says
/// nothing about where a change was.
pub(super) fn lane_system_ladders(
    conn: &Connection,
    session_id: &str,
    tools_hash: &str,
    system_hash: &str,
    at_or_before: (i64, i64),
) -> Result<Option<StoredLadders>> {
    let (ts_ms, id) = at_or_before;
    super::row_of(
        conn,
        "SELECT system_ladder, system_tail
         FROM requests
         WHERE session_id = ?1 AND tools_hash = ?2 AND system_hash = ?3
           AND kind IS NULL
           AND (system_ladder IS NOT NULL OR system_tail IS NOT NULL)
           AND (ts_ms < ?4 OR (ts_ms = ?4 AND id <= ?5))
         ORDER BY ts_ms DESC, id DESC LIMIT 1",
        rusqlite::params![session_id, tools_hash, system_hash, ts_ms, id],
        |row| {
            let ladder = super::opt_json_from_text(row.get("system_ladder")?)?;
            let tail = super::opt_json_from_text(row.get("system_tail")?)?;
            // A rung list of the wrong shape localises nothing: absent,
            // as in `localisation_rows`.
            Ok((
                string_array(ladder).ok().flatten(),
                string_array(tail).ok().flatten(),
            ))
        },
    )
}

/// Total row count — cheap enough for the TUI footer and `toker status`.
pub(super) fn count_requests(conn: &Connection) -> Result<i64> {
    let count = conn.query_row("SELECT COUNT(*) FROM requests", [], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(count)
}

/// Logical requests: one per explicit attempt group, while ungrouped historical
/// and proxy rows remain independent. Physical row counts stay available through
/// [`count_requests`] for import checkpoints and bounded tail reads.
pub(super) fn count_logical_requests(conn: &Connection) -> Result<i64> {
    let count = conn.query_row(
        "SELECT COUNT(DISTINCT attempt_group_id)
              + SUM(CASE WHEN attempt_group_id IS NULL THEN 1 ELSE 0 END)
         FROM requests",
        [],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    Ok(count.unwrap_or(0))
}

/// One session's newest API measurement row (kind NULL), whole: the
/// TUI's session detail reads the models a request asked for and was
/// served on from it. `None` when the session has no measurement. The
/// lane index leads with `session_id`, so the read is that session's
/// rows, not the ledger's.
pub(super) fn latest_session_row(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<RequestRow>> {
    super::row_of(
        conn,
        "SELECT * FROM requests
         WHERE session_id = ?1 AND kind IS NULL
         ORDER BY ts_ms DESC, id DESC LIMIT 1",
        [session_id],
        read_row,
    )
}

/// The newest measurement for one display session: its raw parent rows plus
/// rows that explicitly name it as their display parent. This is attribution
/// only; lane state and request identities remain raw in the returned row.
pub(super) fn latest_display_session_row(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<RequestRow>> {
    super::row_of(
        conn,
        "SELECT * FROM requests
         WHERE (session_id = ?1 OR parent_session_id = ?1) AND kind IS NULL
         ORDER BY ts_ms DESC, id DESC LIMIT 1",
        [session_id],
        read_row,
    )
}

/// When the newest request began being handled, in flight or recorded;
/// `None` when there is neither. A row from before `started_ms` was
/// recorded falls back to when it was written. Each half is answered from
/// an index, so this stays cheap however large the ledger grows — the TUI
/// asks it on every display read.
///
/// `started_ms` has no index, so the recorded half reads the newest rows by
/// `ts_ms`: a row is written after its request began, so an older row can
/// only lead on `started_ms` by outlasting the whole of that tail.
pub(super) fn latest_started_ms(conn: &Connection) -> Result<Option<i64>> {
    let recorded = conn.query_row(
        "SELECT MAX(COALESCE(started_ms, ts_ms)) FROM
            (SELECT ts_ms, started_ms FROM requests ORDER BY ts_ms DESC LIMIT 64)",
        [],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    let in_flight = conn.query_row("SELECT MAX(started_ms) FROM in_flight", [], |row| {
        row.get::<_, Option<i64>>(0)
    })?;
    Ok(recorded.max(in_flight))
}

/// One `per_provider`/`per_model` group of a session's billed cost: the
/// group's label, how many billed rows are in it, and their summed cost.
/// A group exists because at least one billed row is in it, so `None`
/// cost means every row in the group carried a NULL cost — not "no
/// rows".
#[derive(Debug, Clone, PartialEq)]
pub struct SessionCostGroup {
    /// The group's label: the serving provider (with the backend id as
    /// fallback) or the model.
    pub label: String,
    /// Billed rows in the group.
    pub requests: i64,
    /// Summed `cost_usd` over the group's billed rows.
    pub cost_usd: Option<f64>,
}

/// The `/_toker/session` aggregate: one session's ledger rows read in
/// one pass for the opencode sidebar/footer. Absence ≠ zero holds
/// throughout (spec: STORE#not-recorded-is-not-zero): every token sum is `None` when no
/// measurement row carried the metric, and the billed total is `None`
/// when no row was billed — a real zero sum reads back as `Some(0.0)`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    /// The session's logical API measurements: explicit attempt groups count
    /// once, while ungrouped historical measurement rows remain independent.
    pub requests: i64,
    /// Earliest/latest measurement timestamps; `None` when there are no
    /// rows.
    pub first_ts_ms: Option<i64>,
    pub last_ts_ms: Option<i64>,
    /// Token sums over the measurement rows; `None` when no row carried
    /// the bucket.
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub reasoning: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write_total: Option<i64>,
    /// Sum of `cost_usd` where `cost_kind = 'billed'` — the openrouter
    /// reported cost, never the plan-equivalent or estimated kinds.
    pub billed_total: Option<f64>,
    /// The billed cost broken down by who served it — the row's
    /// `extra.serving_provider` (the upstream endpoint openrouter names)
    /// with the backend id as fallback — cost-desc. Only rows with a
    /// billed cost appear, so the breakdown partitions `billed_total`
    /// exactly; a subscription backend's plan-equivalent rows are
    /// measured (in `requests`/`tokens`) but never billed.
    pub per_provider: Vec<SessionCostGroup>,
    /// The same billed rows by `model`, cost-desc.
    pub per_model: Vec<SessionCostGroup>,
}

/// The session's totals in one row: a logical request count, `MIN`/`MAX`,
/// and token/billed-cost sums over every physical measurement attempt. `SUM`
/// skips NULLs and
/// yields NULL when no row carried the metric — exactly the absence ≠
/// zero rule, so the sums need no post-processing.
const DISPLAY_SESSION_TOTALS_SQL: &str = concat!(
    "SELECT COALESCE(COUNT(DISTINCT attempt_group_id)",
    " + SUM(CASE WHEN attempt_group_id IS NULL THEN 1 ELSE 0 END), 0) AS requests,",
    " MIN(ts_ms) AS first_ts_ms, MAX(ts_ms) AS last_ts_ms,",
    " SUM(input) AS input, SUM(output) AS output,",
    " SUM(reasoning) AS reasoning, SUM(cache_read) AS cache_read,",
    " SUM(cache_write_total) AS cache_write_total,",
    " SUM(CASE WHEN cost_kind = 'billed' THEN cost_usd END) AS billed_total",
    " FROM requests",
    " WHERE (session_id = ?1 OR parent_session_id = ?1) AND kind IS NULL",
);

const SESSION_TOTALS_SQL: &str = concat!(
    "SELECT COALESCE(COUNT(DISTINCT attempt_group_id)",
    " + SUM(CASE WHEN attempt_group_id IS NULL THEN 1 ELSE 0 END), 0) AS requests,",
    " MIN(ts_ms) AS first_ts_ms, MAX(ts_ms) AS last_ts_ms,",
    " SUM(input) AS input, SUM(output) AS output,",
    " SUM(reasoning) AS reasoning, SUM(cache_read) AS cache_read,",
    " SUM(cache_write_total) AS cache_write_total,",
    " SUM(CASE WHEN cost_kind = 'billed' THEN cost_usd END) AS billed_total",
    " FROM requests WHERE session_id = ?1 AND kind IS NULL",
);

/// The billed cost by serving provider: `extra.serving_provider` first
/// (openrouter names the upstream endpoint there), the backend id as
/// fallback, `unknown` when a row carries neither. The GROUP BY/ORDER BY
/// repeat the label expression rather than aliasing it — `provider` is
/// also a column name, and resolution by alias is a rule not worth
/// leaning on. The name ASC tiebreaker keeps equal-cost groups in a
/// deterministic order.
const DISPLAY_SESSION_PROVIDER_SQL: &str = concat!(
    "SELECT COALESCE(json_extract(extra, '$.serving_provider'), provider, 'unknown') AS label,",
    " COUNT(*) AS requests, SUM(cost_usd) AS cost_usd",
    " FROM requests",
    " WHERE (session_id = ?1 OR parent_session_id = ?1)",
    " AND kind IS NULL AND cost_kind = 'billed'",
    " GROUP BY COALESCE(json_extract(extra, '$.serving_provider'), provider, 'unknown')",
    " ORDER BY SUM(cost_usd) DESC,",
    " COALESCE(json_extract(extra, '$.serving_provider'), provider, 'unknown') ASC",
);

const SESSION_PROVIDER_SQL: &str = concat!(
    "SELECT COALESCE(json_extract(extra, '$.serving_provider'), provider, 'unknown') AS label,",
    " COUNT(*) AS requests, SUM(cost_usd) AS cost_usd",
    " FROM requests",
    " WHERE session_id = ?1 AND kind IS NULL AND cost_kind = 'billed'",
    " GROUP BY COALESCE(json_extract(extra, '$.serving_provider'), provider, 'unknown')",
    " ORDER BY SUM(cost_usd) DESC,",
    " COALESCE(json_extract(extra, '$.serving_provider'), provider, 'unknown') ASC",
);

/// The billed cost by model, same shape and ordering as the provider
/// breakdown.
const DISPLAY_SESSION_MODEL_SQL: &str = concat!(
    "SELECT COALESCE(model, 'unknown') AS label,",
    " COUNT(*) AS requests, SUM(cost_usd) AS cost_usd",
    " FROM requests",
    " WHERE (session_id = ?1 OR parent_session_id = ?1)",
    " AND kind IS NULL AND cost_kind = 'billed'",
    " GROUP BY COALESCE(model, 'unknown')",
    " ORDER BY SUM(cost_usd) DESC, COALESCE(model, 'unknown') ASC",
);

const SESSION_MODEL_SQL: &str = concat!(
    "SELECT COALESCE(model, 'unknown') AS label,",
    " COUNT(*) AS requests, SUM(cost_usd) AS cost_usd",
    " FROM requests",
    " WHERE session_id = ?1 AND kind IS NULL AND cost_kind = 'billed'",
    " GROUP BY COALESCE(model, 'unknown')",
    " ORDER BY SUM(cost_usd) DESC, COALESCE(model, 'unknown') ASC",
);

/// Read one breakdown row, by column alias.
fn read_cost_group(row: &rusqlite::Row<'_>) -> Result<SessionCostGroup> {
    Ok(SessionCostGroup {
        label: row.get("label")?,
        requests: row.get("requests")?,
        cost_usd: row.get("cost_usd")?,
    })
}

/// The `/_toker/session` aggregate for one session id — three statements
/// under the caller's lock: the totals over its measurement rows, then
/// the billed-cost breakdowns. A session with no rows (or no session at
/// all — the endpoint cannot tell them apart, by design) answers
/// `requests: 0` with `None` everywhere else.
pub(super) fn session_summary(conn: &Connection, session_id: &str) -> Result<SessionSummary> {
    session_summary_with(
        conn,
        session_id,
        SESSION_TOTALS_SQL,
        SESSION_PROVIDER_SQL,
        SESSION_MODEL_SQL,
    )
}

/// The TUI detail aggregate for a display parent. It includes only rows that
/// explicitly name the parent relation, never guessed neighbours.
pub(super) fn display_session_summary(
    conn: &Connection,
    session_id: &str,
) -> Result<SessionSummary> {
    session_summary_with(
        conn,
        session_id,
        DISPLAY_SESSION_TOTALS_SQL,
        DISPLAY_SESSION_PROVIDER_SQL,
        DISPLAY_SESSION_MODEL_SQL,
    )
}

fn session_summary_with(
    conn: &Connection,
    session_id: &str,
    totals_sql: &str,
    provider_sql: &str,
    model_sql: &str,
) -> Result<SessionSummary> {
    // COUNT(*) always yields exactly one row, even over an empty set, so
    // the only failure mode here is a genuine SQLite error.
    let (
        requests,
        first_ts_ms,
        last_ts_ms,
        input,
        output,
        reasoning,
        cache_read,
        cache_write_total,
        billed_total,
    ) = conn.query_row(totals_sql, [session_id], |row| {
        Ok((
            row.get::<_, i64>("requests")?,
            row.get::<_, Option<i64>>("first_ts_ms")?,
            row.get::<_, Option<i64>>("last_ts_ms")?,
            row.get::<_, Option<i64>>("input")?,
            row.get::<_, Option<i64>>("output")?,
            row.get::<_, Option<i64>>("reasoning")?,
            row.get::<_, Option<i64>>("cache_read")?,
            row.get::<_, Option<i64>>("cache_write_total")?,
            row.get::<_, Option<f64>>("billed_total")?,
        ))
    })?;
    let per_provider = rows_of(conn, provider_sql, [session_id], read_cost_group)?;
    let per_model = rows_of(conn, model_sql, [session_id], read_cost_group)?;
    Ok(SessionSummary {
        requests,
        first_ts_ms,
        last_ts_ms,
        input,
        output,
        reasoning,
        cache_read,
        cache_write_total,
        billed_total,
        per_provider,
        per_model,
    })
}

/// Read one row by column name, so the SELECT order can never misalign a
/// field. Unknown `kind`/`cost_kind` strings are an error, not a silent
/// `None` — a corrupted enum value must never reclassify a row as an API
/// measurement (spec: STORE#not-recorded-is-not-zero).
fn read_row(row: &rusqlite::Row<'_>) -> Result<RequestRow> {
    let kind = parse_stored(
        "kind",
        row.get::<_, Option<String>>("kind")?,
        RowKind::parse,
    )?;
    let binding_id = parse_optional_id("requests.binding_id", row.get("binding_id")?)?;
    let attempt = read_attempt_provenance(row)?;
    let policy_routing = read_policy_routing(row, kind, binding_id.as_ref(), attempt.as_ref())?;
    Ok(RequestRow {
        id: row.get("id")?,
        ts_ms: row.get("ts_ms")?,
        duration_ms: row.get("duration_ms")?,
        kind,
        frontend: row.get("frontend")?,
        provider: row.get("provider")?,
        route: row.get("route")?,
        session_id: row.get("session_id")?,
        ping: row.get("ping")?,
        credential_digest: row
            .get::<_, Option<String>>("credential_digest")?
            .map(super::CredentialDigest::new)
            .transpose()
            .map_err(Error::InvalidAccountState)?,
        account_number: row.get("account_number")?,
        model: row.get("model")?,
        raw_model: row.get("raw_model")?,
        requested_model: row.get("requested_model")?,
        effective_model: row.get("effective_model")?,
        input: row.get("input")?,
        cache_read: row.get("cache_read")?,
        cache_write_total: row.get("cache_write_total")?,
        cache_write_5m: row.get("cache_write_5m")?,
        cache_write_1h: row.get("cache_write_1h")?,
        output: row.get("output")?,
        reasoning: row.get("reasoning")?,
        iterations: row.get("iterations")?,
        web_searches: row.get("web_searches")?,
        code_execs: row.get("code_execs")?,
        ttl_split_known: row.get("ttl_split_known")?,
        usage_presence: super::opt_json_from_text(row.get("usage_presence")?)?,
        usage_raw: row.get("usage_raw")?,
        cost_usd: row.get("cost_usd")?,
        cost_kind: parse_stored(
            "cost_kind",
            row.get::<_, Option<String>>("cost_kind")?,
            CostKind::parse,
        )?,
        rate_limits: super::opt_json_from_text(row.get("rate_limits")?)?,
        req_bytes: row.get("req_bytes")?,
        req_messages: row.get("req_messages")?,
        req_tools: row.get("req_tools")?,
        tools_hash: row.get("tools_hash")?,
        system_chars: row.get("system_chars")?,
        system_hash: row.get("system_hash")?,
        system_blocks: super::opt_json_from_text(row.get("system_blocks")?)?,
        system_messages: row.get("system_messages")?,
        compact_generations: row.get("compact_generations")?,
        summarising: row.get("summarising")?,
        system_change: super::opt_json_from_text(row.get("system_change")?)?,
        system_ladder: row.get("system_ladder")?,
        system_tail: row.get("system_tail")?,
        gate_on: row.get("gate_on")?,
        cold_on: row.get("cold_on")?,
        forced_from: row.get("forced_from")?,
        forced_to: row.get("forced_to")?,
        downgraded_from: row.get("downgraded_from")?,
        downgraded_to: row.get("downgraded_to")?,
        cache_stripped: row.get("cache_stripped")?,
        system_merged: row.get("system_merged")?,
        model_mappings: super::opt_json_from_text(row.get("model_mappings")?)?,
        drift_digest: row.get("drift_digest")?,
        status: row.get("status")?,
        error_type: row.get("error_type")?,
        retry_after_ms: row.get("retry_after_ms")?,
        extra: super::opt_json_from_text(row.get("extra")?)?,
        betas: row.get("betas")?,
        geo: row.get("geo")?,
        fast: row.get("fast")?,
        binding_id,
        attempt,
        policy_routing,
        safeguards: read_safeguards(row)?,
        lineage: read_lineage(row)?,
        started_ms: row.get("started_ms")?,
    })
}

fn read_safeguards(row: &rusqlite::Row<'_>) -> Result<SafeguardsRow> {
    Ok(SafeguardsRow {
        asked: row.get("safeguards_asked")?,
        support: parse_stored(
            "safeguards_support",
            row.get::<_, Option<String>>("safeguards_support")?,
            crate::routing::CapabilityEvidence::parse,
        )?,
        marked: row.get("safeguards_marked")?,
        results_seen: row.get("safeguards_results_seen")?,
        results_replayed: row.get("safeguards_results_replayed")?,
        skipped_candidate: row.get("safeguards_skipped_candidate")?,
        walked_again: row.get("safeguards_walked_again")?,
    })
}

fn read_attempt_provenance(row: &rusqlite::Row<'_>) -> Result<Option<AttemptProvenance>> {
    let group = parse_optional_id("requests.attempt_group_id", row.get("attempt_group_id")?)?;
    let index: Option<i64> = row.get("attempt_index")?;
    let reason = parse_stored(
        "requests.fallback_reason",
        row.get("fallback_reason")?,
        AttemptReason::parse,
    )?;
    match (group, index, reason) {
        (None, None, None) | (Some(_), None, None) => Ok(None),
        (Some(attempt_group_id), Some(index), Some(reason)) => {
            let attempt_index =
                AttemptIndex::try_from(index).map_err(Error::InvalidRoutingState)?;
            Ok(Some(AttemptProvenance {
                attempt_group_id,
                attempt_index,
                reason,
            }))
        }
        _ => Err(Error::InvalidRoutingState(
            "stored attempt provenance is partial".into(),
        )),
    }
}

fn read_policy_routing(
    row: &rusqlite::Row<'_>,
    kind: Option<RowKind>,
    binding_id: Option<&BindingId>,
    attempt: Option<&AttemptProvenance>,
) -> Result<Option<PolicyRouteProvenance>> {
    let revision: Option<i64> = row.get("policy_revision_id")?;
    let presentation: Option<PresentationId> =
        parse_optional_id("requests.presentation_id", row.get("presentation_id")?)?;
    let rewrite: Option<RewriteId> =
        parse_optional_id("requests.rewrite_id", row.get("rewrite_id")?)?;
    let route: Option<RouteId> =
        parse_optional_id("requests.policy_route_id", row.get("policy_route_id")?)?;
    let fingerprint: Option<RouteFingerprint> =
        parse_optional_id("requests.route_fingerprint", row.get("route_fingerprint")?)?;
    let candidate: Option<CandidateId> =
        parse_optional_id("requests.candidate_id", row.get("candidate_id")?)?;
    let baseline: Option<String> = row.get("baseline_model")?;
    let group: Option<AttemptGroupId> =
        parse_optional_id("requests.attempt_group_id", row.get("attempt_group_id")?)?;
    let trace = match row.get::<_, Option<String>>("routing_trace")? {
        Some(json) => {
            let trace: StoredRoutingTrace = serde_json::from_str(&json)?;
            trace.validate()?;
            Some(trace)
        }
        None => None,
    };
    let values_present = [
        revision.is_some(),
        presentation.is_some(),
        rewrite.is_some(),
        route.is_some(),
        fingerprint.is_some(),
        candidate.is_some(),
        baseline.is_some(),
        trace.is_some(),
    ];
    if values_present.iter().all(|present| !present) {
        return Ok(None);
    }
    let (Some(policy_revision_id), Some(trace)) = (revision, trace) else {
        return Err(Error::InvalidRoutingState(
            "stored policy routing provenance is partial".into(),
        ));
    };
    let route = match (route, fingerprint) {
        (Some(route_id), Some(route_fingerprint)) => {
            let trace_lookup = trace.events.first().and_then(|event| match event {
                StoredRoutingTraceEvent::Lookup {
                    source,
                    presentation_id,
                    rewrite_id,
                } => Some((*source, presentation_id.as_ref(), rewrite_id.as_ref())),
                _ => None,
            });
            let lookup = match (presentation, rewrite, trace_lookup) {
                (
                    Some(id),
                    None,
                    Some((StoredLookupSource::ProfilePresentation, Some(trace_id), None)),
                ) if id == *trace_id => RequestLookupProvenance::ProfilePresentation(id),
                (
                    Some(id),
                    None,
                    Some((StoredLookupSource::ProtocolPresentation, Some(trace_id), None)),
                ) if id == *trace_id => RequestLookupProvenance::ProtocolPresentation(id),
                (
                    None,
                    Some(id),
                    Some((StoredLookupSource::ProfileRewrite, None, Some(trace_id))),
                ) if id == *trace_id => RequestLookupProvenance::ProfileRewrite(id),
                (
                    None,
                    Some(id),
                    Some((StoredLookupSource::ProtocolRewrite, None, Some(trace_id))),
                ) if id == *trace_id => RequestLookupProvenance::ProtocolRewrite(id),
                (None, None, Some((StoredLookupSource::ProfileDefault, None, None))) => {
                    RequestLookupProvenance::ProfileDefault
                }
                (None, None, Some((StoredLookupSource::ProtocolDefault, None, None))) => {
                    RequestLookupProvenance::ProtocolDefault
                }
                (None, None, Some((StoredLookupSource::Compaction, None, None))) => {
                    RequestLookupProvenance::Compaction
                }
                _ => {
                    return Err(Error::InvalidRoutingState(
                        "stored policy lookup disagrees with its trace".into(),
                    ));
                }
            };
            Some(ResolvedRoute {
                lookup,
                route_id,
                route_fingerprint,
            })
        }
        // A routeless terminal names no lookup either.
        (None, None) if presentation.is_none() && rewrite.is_none() => None,
        _ => {
            return Err(Error::InvalidRoutingState(
                "stored policy routing provenance is partial".into(),
            ));
        }
    };
    let outcome = if kind == Some(RowKind::RouteUnavailable) {
        let Some(attempt_group_id) = group else {
            return Err(Error::InvalidRoutingState(
                "stored route-unavailable terminal has no group".into(),
            ));
        };
        if candidate.is_some() || baseline.is_some() || binding_id.is_some() || attempt.is_some() {
            return Err(Error::InvalidRoutingState(
                "stored route-unavailable terminal carries attempt fields".into(),
            ));
        }
        PolicyRoutingOutcome::RouteUnavailable { attempt_group_id }
    } else if kind == Some(RowKind::Blocked) {
        let (Some(candidate_id), Some(baseline_model), Some(_), None, None) =
            (candidate, baseline, binding_id, attempt, group)
        else {
            return Err(Error::InvalidRoutingState(
                "stored policy quota stop is partial".into(),
            ));
        };
        PolicyRoutingOutcome::QuotaBlocked {
            candidate_id,
            baseline_model,
        }
    } else {
        let (Some(candidate_id), Some(baseline_model), Some(_)) = (candidate, baseline, attempt)
        else {
            return Err(Error::InvalidRoutingState(
                "stored policy routing attempt is partial".into(),
            ));
        };
        if binding_id.is_none() {
            return Err(Error::InvalidRoutingState(
                "stored policy routing attempt is invalid".into(),
            ));
        }
        PolicyRoutingOutcome::Attempt {
            candidate_id,
            baseline_model,
        }
    };
    let provenance = PolicyRouteProvenance {
        policy_revision_id,
        route,
        trace,
        outcome,
        facts: read_recorded_facts(row)?,
    };
    provenance.validate_shape()?;
    Ok(Some(provenance))
}

/// The facts a row recorded, or none where it predates them (marker NULL).
/// A marked row missing a fact the resolver reads is corrupt, not old.
pub(super) fn read_recorded_facts(row: &rusqlite::Row<'_>) -> Result<Option<RecordedFacts>> {
    let marker: Option<i64> = row.get("facts_recorded")?;
    if marker.is_none() {
        return Ok(None);
    }
    let missing = |column: &str| {
        Error::InvalidRoutingState(format!("a row recording resolver facts lacks {column}"))
    };
    let protocol: String = row
        .get::<_, Option<String>>("facts_protocol")?
        .ok_or_else(|| missing("facts_protocol"))?;
    let class: String = row
        .get::<_, Option<String>>("facts_class")?
        .ok_or_else(|| missing("facts_class"))?;
    let capabilities: String = row
        .get::<_, Option<String>>("facts_capabilities")?
        .ok_or_else(|| missing("facts_capabilities"))?;
    let count = |column: &'static str| -> Result<Option<u64>> {
        row.get::<_, Option<i64>>(column)?
            .map(|value| {
                u64::try_from(value).map_err(|_| {
                    Error::InvalidRoutingState(format!("negative {column} in a stored row"))
                })
            })
            .transpose()
    };
    Ok(Some(RecordedFacts {
        profile: parse_optional_id("requests.facts_profile", row.get("facts_profile")?)?,
        protocol: parse_stored(
            "facts_protocol",
            Some(protocol),
            crate::policy::facts::parse_protocol,
        )?
        .ok_or_else(|| missing("facts_protocol"))?,
        requested_model: row.get("facts_requested_model")?,
        prompt_bound: count("facts_prompt_bound")?.ok_or_else(|| missing("facts_prompt_bound"))?,
        message_count: count("facts_message_count")?,
        tool_count: count("facts_tool_count")?.ok_or_else(|| missing("facts_tool_count"))?,
        required_capabilities: serde_json::from_str(&capabilities)?,
        asks_server_safeguards: row
            .get::<_, Option<bool>>("facts_asks_safeguards")?
            .ok_or_else(|| missing("facts_asks_safeguards"))?,
        binding_affinity: parse_optional_id(
            "requests.facts_binding_affinity",
            row.get("facts_binding_affinity")?,
        )?,
        class: parse_stored(
            "facts_class",
            Some(class),
            crate::policy::facts::parse_class,
        )?
        .ok_or_else(|| missing("facts_class"))?,
        lane: read_recorded_lane(row)?,
    }))
}

/// The lane a row recorded, or `NotRecorded` where it predates it.
fn read_recorded_lane(row: &rusqlite::Row<'_>) -> Result<crate::policy::facts::RecordedLane> {
    use crate::policy::facts::{RecordedLane, RecordedLaneState, RecordedPin};
    let Some(value) = row.get::<_, Option<String>>("facts_lane")? else {
        return Ok(RecordedLane::NotRecorded);
    };
    let Some(temperature) = crate::policy::facts::parse_lane_temperature(&value) else {
        return Err(Error::InvalidRoutingState(format!(
            "invalid requests.facts_lane {value:?}"
        )));
    };
    let Some(temperature) = temperature else {
        return Ok(RecordedLane::New);
    };
    let pin = match parse_optional_id::<RouteFingerprint>(
        "requests.facts_lane_route_fingerprint",
        row.get("facts_lane_route_fingerprint")?,
    )? {
        None => None,
        Some(route_fingerprint) => {
            let missing = |column: &str| {
                Error::InvalidRoutingState(format!("a row recording a lane pin lacks {column}"))
            };
            Some(RecordedPin {
                route_fingerprint,
                candidate_id: parse_optional_id(
                    "requests.facts_lane_candidate_id",
                    row.get("facts_lane_candidate_id")?,
                )?
                .ok_or_else(|| missing("facts_lane_candidate_id"))?,
                binding_id: parse_optional_id(
                    "requests.facts_lane_binding_id",
                    row.get("facts_lane_binding_id")?,
                )?
                .ok_or_else(|| missing("facts_lane_binding_id"))?,
                effective_model: row
                    .get::<_, Option<String>>("facts_lane_effective_model")?
                    .ok_or_else(|| missing("facts_lane_effective_model"))?,
            })
        }
    };
    Ok(RecordedLane::Read(Box::new(RecordedLaneState {
        temperature,
        pin,
        forced_from: row.get("facts_lane_forced_from")?,
        forced_to: row.get("facts_lane_forced_to")?,
    })))
}

pub(super) fn parse_optional_id<T>(column: &'static str, value: Option<String>) -> Result<Option<T>>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    value
        .map(|value| {
            value.parse().map_err(|error| {
                Error::InvalidRoutingState(format!("invalid {column} {value:?}: {error}"))
            })
        })
        .transpose()
}

fn read_lineage(row: &rusqlite::Row<'_>) -> Result<Option<SessionLineage>> {
    let parent: Option<String> = row.get("parent_session_id")?;
    let role: Option<String> = row.get("child_role")?;
    let source: Option<String> = row.get("relation_source")?;
    match (parent, role, source) {
        (None, None, None) => Ok(None),
        (Some(parent_session_id), Some(role), Some(source)) => {
            let child_role = ChildRole::parse(&role).ok_or(Error::UnknownDbValue {
                column: "requests.child_role",
                value: role,
            })?;
            let relation_source = RelationSource::parse(&source).ok_or(Error::UnknownDbValue {
                column: "requests.relation_source",
                value: source,
            })?;
            let child: Option<String> = row.get("session_id")?;
            if child
                .as_deref()
                .is_none_or(|child| child == parent_session_id)
            {
                return Err(Error::InvalidRoutingState(
                    "stored lineage has no distinct child".into(),
                ));
            }
            let lineage = SessionLineage::codex_guardian(&format!("guardian:{parent_session_id}"))
                .ok_or_else(|| {
                    Error::InvalidRoutingState("stored lineage has an empty parent".into())
                })?;
            if lineage.child_role != child_role || lineage.relation_source != relation_source {
                return Err(Error::InvalidRoutingState(
                    "stored lineage evidence is unsupported".into(),
                ));
            }
            Ok(Some(lineage))
        }
        _ => Err(Error::InvalidRoutingState(
            "lineage fields must be all NULL or all present".into(),
        )),
    }
}

/// Parse a stored enum column, rejecting unknown values instead of silently
/// widening their meaning.
fn parse_stored<T>(
    column: &'static str,
    text: Option<String>,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>> {
    match text {
        None => Ok(None),
        Some(text) => parse(&text).map(Some).ok_or(Error::UnknownDbValue {
            column,
            value: text,
        }),
    }
}

/// Which rows a full-ledger walk ([`for_each_export`], [`for_each_row`])
/// visits. Every bound is optional; the default visits every row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestFilter {
    /// Only rows with `ts_ms >= since_ms`.
    pub since_ms: Option<i64>,
    /// Only rows with `ts_ms < until_ms` (exclusive, so consecutive
    /// windows never share a row).
    pub until_ms: Option<i64>,
    /// Only rows whose `session_id` starts with this. A row with no
    /// session id never matches a prefix.
    pub session_prefix: Option<String>,
    /// Which row kinds.
    pub kind: KindFilter,
}

/// The kind half of a [`RequestFilter`]. Measurement and proxy rows are
/// split by the presence of a kind, never by listing kinds (the
/// [`is_api_measurement`] rule), so a kind added later lands on the
/// proxy side without anyone remembering to list it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KindFilter {
    /// Every row.
    #[default]
    All,
    /// API measurements only (`kind IS NULL`).
    Measurement,
    /// Proxy-written rows only (`kind IS NOT NULL`).
    Proxy,
    /// One proxy-written kind.
    Is(RowKind),
}

impl RequestFilter {
    /// The WHERE clause and its bound parameters. Values are always
    /// bound, never spliced, so a session prefix is data, not SQL.
    fn where_clause(&self) -> (String, Vec<rusqlite::types::Value>) {
        use rusqlite::types::Value as Sql;
        let mut terms = Vec::new();
        let mut params = Vec::new();
        if let Some(since) = self.since_ms {
            params.push(Sql::Integer(since));
            terms.push(format!("ts_ms >= ?{}", params.len()));
        }
        if let Some(until) = self.until_ms {
            params.push(Sql::Integer(until));
            terms.push(format!("ts_ms < ?{}", params.len()));
        }
        if let Some(prefix) = &self.session_prefix {
            // substr rather than LIKE: a prefix holding `%` or `_` must
            // match literally, and LIKE is case-insensitive for ASCII.
            params.push(Sql::Text(prefix.clone()));
            let n = params.len();
            terms.push(format!("substr(session_id, 1, length(?{n})) = ?{n}"));
        }
        match self.kind {
            KindFilter::All => {}
            KindFilter::Measurement => terms.push("kind IS NULL".to_owned()),
            KindFilter::Proxy => terms.push("kind IS NOT NULL".to_owned()),
            KindFilter::Is(kind) => {
                params.push(Sql::Text(kind.as_str().to_owned()));
                terms.push(format!("kind = ?{}", params.len()));
            }
        }
        let clause = if terms.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", terms.join(" AND "))
        };
        (clause, params)
    }
}

/// The columns that hold JSON as text. The export nests these as JSON
/// rather than as strings holding JSON, so `jq .rate_limits.util5h`
/// works without a `fromjson`. `usage_raw` is byte-verbatim in the
/// ledger; the export re-serialises it compactly (same values, same key
/// order, possibly different whitespace), because a pretty-printed
/// provider body would otherwise break the one-row-per-line contract.
/// How much of a credential digest an export carries, matching the width
/// of the ledger's other digests (`tools_hash`, `system_hash`).
const EXPORTED_DIGEST_CHARS: usize = 12;

pub const JSON_TEXT_COLUMNS: &[&str] = &[
    "facts_capabilities",
    "usage_presence",
    "usage_raw",
    "rate_limits",
    "system_blocks",
    "system_change",
    "system_ladder",
    "system_tail",
    "model_mappings",
    "extra",
    "routing_trace",
    "betas",
];

/// Walk the filtered rows oldest first (`ts_ms`, then `id`), handing each
/// to `emit` as a JSON object keyed by the ledger's own column names,
/// in column order. Driven by the columns the query returns rather than
/// by [`RequestRow`], so a column added by a later migration is
/// exported the day it exists, and a stored value this binary does not
/// understand (an unknown `kind`) is shown rather than refused.
///
/// NULL is omitted: a key that is absent means the ledger did not
/// record it, and no absent value is ever written as zero or `""`.
/// Values are as stored: integers (including the 0/1 boolean columns)
/// as integers, reals as numbers, text as strings, and the
/// [`JSON_TEXT_COLUMNS`] nested when they parse (kept as a string when
/// they do not, so a malformed value is visible rather than dropped).
/// `ts`, the RFC 3339 UTC rendering of `ts_ms`, leads each object: it is
/// the one key that is not a column, there so a date can be grepped.
///
/// The rows stream from the cursor; nothing but the current row is held.
pub(super) fn for_each_export(
    conn: &Connection,
    filter: &RequestFilter,
    mut emit: impl FnMut(&serde_json::Map<String, Value>) -> std::io::Result<()>,
) -> Result<()> {
    use rusqlite::types::ValueRef;
    let (clause, params) = filter.where_clause();
    let sql = format!("SELECT * FROM requests {clause} ORDER BY ts_ms ASC, id ASC");
    let mut stmt = conn.prepare(&sql)?;
    let names: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
    let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
    while let Some(row) = rows.next()? {
        let mut object = serde_json::Map::new();
        let ts_ms: i64 = row.get("ts_ms")?;
        if let Ok(ts) = jiff::Timestamp::from_millisecond(ts_ms) {
            object.insert("ts".to_owned(), Value::String(ts.to_string()));
        }
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => continue,
                ValueRef::Integer(n) => Value::from(n),
                // JSON has no infinity; SQLite can hold one (never NaN).
                ValueRef::Real(x) => serde_json::Number::from_f64(x)
                    .map(Value::Number)
                    .unwrap_or_else(|| Value::String(x.to_string())),
                ValueRef::Text(bytes) => {
                    let text = String::from_utf8_lossy(bytes);
                    if JSON_TEXT_COLUMNS.contains(&name.as_str()) {
                        serde_json::from_str(&text).unwrap_or(Value::String(text.into_owned()))
                    } else if name == "credential_digest" {
                        // A prefix, the width of the ledger's other digests.
                        // Whole, it verifies a guessed token against a live
                        // credential, and an export is the file most likely
                        // to leave the machine. A prefix still tells one
                        // credential from another, and still tells a row
                        // carrying a digest from one written before accounts
                        // were recorded (spec: ACCT#an-account-not-yet-known).
                        Value::String(text.chars().take(EXPORTED_DIGEST_CHARS).collect())
                    } else {
                        Value::String(text.into_owned())
                    }
                }
                // No column is a BLOB; one would be a value nothing in
                // toker wrote. Say so rather than dump its bytes.
                ValueRef::Blob(bytes) => Value::String(format!("<blob of {} bytes>", bytes.len())),
            };
            object.insert(name.clone(), value);
        }
        emit(&object)?;
    }
    Ok(())
}

/// Walk the filtered rows oldest first as typed [`RequestRow`]s, one at
/// a time from the cursor (the context-window watch's read).
pub(super) fn for_each_row(
    conn: &Connection,
    filter: &RequestFilter,
    mut visit: impl FnMut(RequestRow) -> Result<()>,
) -> Result<()> {
    let (clause, params) = filter.where_clause();
    let sql = format!("SELECT * FROM requests {clause} ORDER BY ts_ms ASC, id ASC");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
    while let Some(row) = rows.next()? {
        visit(read_row(row)?)?;
    }
    Ok(())
}
