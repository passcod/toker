//! Candidate-local Anthropic subscription quota decisions.

use axum::http::HeaderMap;
use serde_json::Value;

use crate::ir::Release;
use crate::middleware::lanes;
use crate::middleware::quota::{
    Blocking, GateDecision, Grant, Meter, Meters, decide, grant_for, plan_room,
};

use crate::providers::Provider;
use crate::routing::ProtocolId;
use crate::store::CredentialDigest;

use super::proxy::{outgoing_credential_digest, outgoing_headers};
use super::{Server, record::now_ms};

pub(crate) struct QuotaBlock {
    pub(crate) text: String,
    pub(crate) meter: Meter,
    pub(crate) resets_at: Option<i64>,
    pub(crate) context_tokens: Option<u64>,
    pub(crate) stale_meters: Option<Value>,
}

pub(crate) fn armed(server: &Server, backend_id: &str) -> bool {
    server.config().gates.quota_enabled && backend_id == crate::release::GATED_BACKEND
}

/// The credential a request will be served with, and the account it names.
#[derive(Debug, Clone, Default)]
pub(crate) struct RequestCredential {
    pub(crate) digest: Option<CredentialDigest>,
    pub(crate) account_number: Option<i64>,
}

/// The account a gate decision is about: the one named by the credential
/// the request is about to be sent with (spec: ACCT#routing-does-not-select-an-account).
///
/// The gate runs before the request is sent, but the credential it will carry
/// is already decided, so the account is read off that. Reading it off the
/// session's last row instead, or the provider's, followed a login switched
/// mid-session onto the old account's windows. Because a blocked request
/// sends nothing and writes no served row, that guess then repeated for every
/// request after it.
///
/// A credential that resolves to no account answers `None`, and the gate then
/// has no reading to stop the request on.
pub(crate) fn request_credential(
    server: &Server,
    provider: &dyn Provider,
    incoming: &HeaderMap,
    frontend: ProtocolId,
) -> RequestCredential {
    let headers = outgoing_headers(
        provider,
        incoming,
        &server.config().session_header_names,
        frontend,
    );
    let digest = outgoing_credential_digest(&headers);
    let account_number = digest
        .as_ref()
        .and_then(|digest| server.observe_credential(provider.id(), digest));
    RequestCredential {
        digest,
        account_number,
    }
}

/// One account's meters for the gate. With no account known there is no
/// reading: an unresolved credential's meters feed no account's fit, and
/// pooling every account's into one is the conflation this card exists to
/// end (spec: ACCT#what-is-attributed-to-an-account).
pub(crate) fn load_meters_for(
    server: &Server,
    backend_id: &str,
    account_number: Option<i64>,
) -> Option<Value> {
    if !armed(server, backend_id) {
        return None;
    }
    // Only the account's own reading. A gate with no account to read has no
    // evidence and does not fire: the provider's slot pools every account
    // that ever served through it, and gating one account's session on
    // another's spend is exactly what this card exists to stop. It would
    // also stop a session the release marker could not then free, because
    // an allowance is keyed by the account it was granted on
    // (spec: GQUOTA#an-allowance-belongs-to-an-account).
    server
        .store
        .load_account_meters(backend_id, account_number?)
        .map(|snapshot| snapshot.map(|snapshot| snapshot.snapshot))
        .unwrap_or_else(|error| {
            tracing::error!(%error, "meter snapshot load failed");
            None
        })
}

pub(crate) fn grant_release(
    server: &Server,
    session_id: Option<&str>,
    backend_id: &str,
    account_number: Option<i64>,
    protocol: ProtocolId,
    release: Option<Release>,
    stale_meters: Option<&Value>,
) -> Option<(Release, Grant)> {
    if !armed(server, backend_id) {
        return None;
    }
    let (session, release) = session_id.zip(release)?;
    let now = now_ms();
    let fresh = grant_for(stale_meters.map(Meters::over), now);
    // Messages has always recorded markers even before it knows the account.
    // Without an account, this is evidence of the marker, not an allowance.
    let Some(account_number) = account_number else {
        return (protocol == ProtocolId::AnthropicMessages).then_some((release, fresh));
    };
    if let Err(error) =
        crate::release::record_grant(&server.store, session, account_number, release, &fresh)
    {
        tracing::error!(%error, "allowance record failed");
    }
    Some((
        release,
        crate::release::merged(&server.store, session, account_number, &fresh, now),
    ))
}

pub(crate) fn decide_block(
    server: &Server,
    backend_id: &str,
    session_id: Option<&str>,
    account_number: Option<i64>,
    frontend: Option<&str>,
    stale_meters: Option<Value>,
) -> Option<QuotaBlock> {
    if !armed(server, backend_id) {
        return None;
    }
    let allowances = allowances_for_session(server, session_id, account_number);
    let GateDecision::Block { meter, resets_at } = decide(
        stale_meters.as_ref().map(Meters::over),
        &allowances,
        now_ms(),
    ) else {
        return None;
    };
    let context_tokens = session_id.and_then(|session| {
        server
            .store
            .load_lanes()
            .ok()
            .and_then(|lanes| lanes::session_prompt(&lanes, session))
    });
    let plan_left = stale_meters
        .as_ref()
        .is_some_and(|snapshot| plan_room(Meters::over(snapshot), meter));
    let text = Blocking::notice(
        meter,
        resets_at,
        plan_left,
        context_tokens,
        &jiff::tz::TimeZone::system(),
        server.config().notices.style_for(frontend),
    );
    Some(QuotaBlock {
        text,
        meter,
        resets_at,
        context_tokens,
        stale_meters,
    })
}

/// The frontend facts shared by initial selection and subsequent sends.
pub(crate) struct QuotaCheck<'a> {
    pub server: &'a Server,
    pub headers: &'a HeaderMap,
    pub protocol: ProtocolId,
    pub session: Option<&'a str>,
    pub frontend: Option<&'a str>,
    pub release: Option<Release>,
    pub started: std::time::Instant,
    pub stream: bool,
}

impl QuotaCheck<'_> {
    pub(crate) fn select(
        &self,
        mut target: crate::routing::ModelTarget,
        mut attempt: super::PolicyAttempt,
    ) -> Result<(crate::routing::ModelTarget, super::PolicyAttempt), Box<axum::response::Response>>
    {
        loop {
            let Some((credential, block)) = self.check(target.provider().as_ref()) else {
                return Ok((target, attempt));
            };
            if let Ok(Some(next)) = self.server.continue_selected_route(
                &attempt,
                crate::policy::resolve::ContinuationTrigger::LocalQuotaStop,
            ) && let Ok(destination) = self.server.registry().resolve_binding(
                self.protocol,
                &next.plan.binding_id,
                next.plan.requested_model.as_deref(),
                &next.plan.effective_model,
            ) {
                (target, attempt) = (destination, next);
                continue;
            }
            return Err(Box::new(self.response(
                target.provider().id(),
                &credential,
                block,
                attempt.plan.requested_model.as_deref(),
                Some(&attempt.plan),
            )));
        }
    }

    pub(crate) fn check(&self, provider: &dyn Provider) -> Option<(RequestCredential, QuotaBlock)> {
        let backend = provider.id();
        if !armed(self.server, backend) {
            return None;
        }
        let credential = request_credential(self.server, provider, self.headers, self.protocol);
        let meters = load_meters_for(self.server, backend, credential.account_number);
        if let Some((release, grant)) = grant_release(
            self.server,
            self.session,
            backend,
            credential.account_number,
            self.protocol,
            self.release,
            meters.as_ref(),
        ) {
            super::record_anthropic::record_anthropic_released(
                self.server,
                self.session.expect("a grant has a session"),
                backend,
                self.wire().0,
                release,
                &grant,
                meters.as_ref(),
                self.frontend,
            );
        }
        let block = decide_block(
            self.server,
            backend,
            self.session,
            credential.account_number,
            self.frontend,
            meters,
        )?;
        Some((credential, block))
    }

    fn wire(&self) -> (&'static str, &'static str) {
        match self.protocol {
            ProtocolId::AnthropicMessages => ("anthropic", "/v1/messages"),
            ProtocolId::OpenAiChat => ("openai_chat", "/v1/chat/completions"),
            ProtocolId::OpenAiResponses => unreachable!("Responses has no quota gate"),
        }
    }

    pub(crate) fn response(
        &self,
        backend: &str,
        credential: &RequestCredential,
        block: QuotaBlock,
        model: Option<&str>,
        plan: Option<&crate::policy::AttemptPlan>,
    ) -> axum::response::Response {
        let (frontend_protocol, path) = self.wire();
        super::record_anthropic::record_quota_blocked(
            super::record_anthropic::QuotaBlockedRecord {
                server: self.server,
                started: self.started,
                path,
                session_id: self.session,
                backend_id: backend,
                credential,
                frontend_protocol,
                meter: block.meter,
                resets_at: block.resets_at,
                context_tokens: block.context_tokens,
                stale_meters: block.stale_meters.as_ref(),
                frontend: self.frontend,
                requested_model: model,
                effective_model: plan.map(|plan| plan.effective_model.as_str()),
                plan,
            },
        );
        let body = match self.protocol {
            ProtocolId::AnthropicMessages => Blocking::blocked_turn(
                &block.text,
                model,
                if self.stream {
                    crate::middleware::quota::Rendering::Sse
                } else {
                    crate::middleware::quota::Rendering::Json
                },
            ),
            _ => crate::middleware::cold::ColdBlocking::openai_turn(
                &block.text,
                model,
                self.stream,
                now_ms(),
            ),
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            if self.stream {
                axum::http::HeaderValue::from_static("text/event-stream")
            } else {
                axum::http::HeaderValue::from_static("application/json")
            },
        );
        super::proxy::build_response(
            axum::http::StatusCode::OK,
            headers,
            axum::body::Body::from(body),
        )
    }
}

/// A session's allowances on one account. An allowance releases the window
/// it was granted against and no other, so one account's never un-gates
/// another's (spec: ACCT#what-is-attributed-to-an-account). With no account
/// known there is no window to have been released, so none apply.
fn allowances_for_session(
    server: &Server,
    session_id: Option<&str>,
    account_number: Option<i64>,
) -> Vec<crate::store::Allowance> {
    let Some((session, account_number)) = session_id.zip(account_number) else {
        return Vec::new();
    };
    server
        .store
        .load_session_allowances(session)
        .map(|allowances| {
            allowances
                .into_iter()
                .filter(|allowance| allowance.account_number == account_number)
                .collect()
        })
        .unwrap_or_else(|error| {
            tracing::error!(%error, "allowances load failed");
            Vec::new()
        })
}
