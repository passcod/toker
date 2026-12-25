//! The dashboard's aggregation model: display rows in, snapshot out.
//!
//! Pure over [`DisplayRow`]s — the store's narrow display-window
//! projection (spec: GQUOTA#fitting-a-weight), no terminal types, no clocks, no store —
//! so every panel number is testable against synthetic row sets. The
//! loop in the parent module owns time and I/O; [`aggregate`] receives
//! `now_ms`, the window length, the meter lookback (a superset of the
//! window — a burn rate needs a span a display window cannot hold)
//! and the local day's start as data, and the quota section is
//! [super::quota]'s aggregation of that lookback.
//!
//! spec: STORE#not-recorded-is-not-zero (absence ≠ zero) is the design rule here: a NULL column is
//! never read as zero. Sums that would need a missing operand stay `None`
//! (`input + cache_read` needs both present), a session's model stays
//! `None` until a row actually reports one, the billed total stays
//! `None` when no billed row exists, and the quota section stays `None`
//! when no row carries a meter snapshot — the view renders each of those
//! as an explicit "no data"-shaped string or no panel at all, so "no
//! rows" and "rows with zero" are visibly different states. The one
//! deliberate zero is the count of requests without cost data: a count
//! over known rows is a real number.

use std::collections::HashMap;

use super::labels::Label;
use super::quota::QuotaAgg;
use super::rebuilds::RebuildAgg;
use crate::catalog::fetched::FetchedCatalogs;
use crate::catalog::windows::{ContextWindow, resolve_context_window};
use crate::ir::Release;
use crate::store::{
    AttemptGroupId, ChildRole, CostKind, DisplayRow, InFlightRequest, RowKind, SessionLineage,
    is_api_measurement,
};

/// The sessions holding a live allowance for the running window, and
/// which release each holds (see [`SessionAgg::released`]).
pub(crate) type Released = HashMap<String, Release>;

/// The label for rows grouped without a session id (NULL `session_id`).
pub(crate) const NO_SESSION: &str = "-";

/// How long a lane must have been silent before a shorter, compacted
/// conversation on another lane counts as having replaced it. A lane
/// also goes silent while its side tasks run, and those can carry the
/// compaction marker too. Replayed over the real log, nearly half of
/// the lanes set aside without this wait went on to resume.
const SUPERSEDED_AFTER_MS: i64 = 5 * 60_000;

/// One child role's accounting within a display session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildRoleAgg {
    pub role: ChildRole,
    pub requests: usize,
}

/// Everything one dashboard frame needs, computed from one window of rows
/// plus the ledger's total row count.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Snapshot {
    /// The configured window, in minutes (`--window-mins`).
    pub window_mins: u64,
    /// The frame's reference time (epoch ms) — bucket and age math anchor here.
    pub now_ms: i64,
    /// Total rows in the ledger, from the count query.
    pub total_requests: i64,
    /// When the newest request began being handled, in flight or
    /// recorded — the header's freshness. `None` when the ledger is
    /// empty. It comes from its own read, never from the window rows: a
    /// dead proxy empties the window, and this age is how that gets
    /// noticed. [`aggregate_in_flight`] leaves it `None`; the display
    /// tick fills it.
    pub latest_started_ms: Option<i64>,
    /// API-measurement rows in the window (proxy-written kinds excluded).
    pub window_requests: usize,
    /// True when the window holds no rows at all — the explicit "no data"
    /// signal, distinct from a window of rows that measured nothing.
    pub window_empty: bool,
    /// Sessions, most-recent-first.
    pub sessions: Vec<SessionAgg>,
    /// Billed-cost aggregation over the window's measurements.
    pub spend: SpendAgg,
    /// Request-rate aggregation over the window's measurements.
    pub rate: RateAgg,
    /// Where the window's input tokens went (the TOKENS panel).
    pub tokens: TokensAgg,
    /// The cache-rebuild section, from the quota-cadence lane walk over
    /// the 24 h tail — `None` until that pass has run, never a
    /// zero-filled stand-in (the panel says so instead).
    pub rebuilds: Option<RebuildAgg>,
    /// `kind = error` rows in the window (any row kind counts, not just
    /// measurements — proxy-written rows are the only source).
    pub errors: usize,
    /// Logical requests in the window whose final outcome failed: the group's
    /// row of greatest attempt index (or its terminal row, when it has no
    /// attempt) is an `error` or a `route-unavailable`. A failure a fallback
    /// recovered from is in `errors` and not here.
    pub failed_requests: usize,
    /// `kind = fidelity-drift` rows in the window (spec: WCANON#rendering: drift is a
    /// visible metric, not a hoped-for absence).
    pub drift: usize,
    /// The rate & quota section, from the meter lookback (rows beyond
    /// the display window — a burn needs a span a display window cannot
    /// provide). `None` when no row carries a meter snapshot: the panel
    /// renders nothing, never zeros (spec: STORE#not-recorded-is-not-zero's per-backend rule).
    pub quota: Option<QuotaAgg>,
}

/// One session's aggregate over the window. All "latest" values are by
/// `ts_ms`, not input order — the ledger is insert-only and rows arrive
/// slightly out of order.
///
/// The conversation-shaped fields — model, ctx, prompt now and peak,
/// msgs, compactions, the bright `↑`, and the idle clock — read the
/// session's MAIN lane, as the predecessor's `mainLane` chose it: a
/// lane is `session_id` + `tools_hash` (one session interleaves the
/// main agent, its subagents, and small utility calls, each with its
/// own tool set and its own cache), and the main lane is the one whose
/// latest row holds the largest prompt, ties going to the more recent
/// lane. By size, not request count: a utility lane can match the main
/// agent's request count while holding a twentieth of its context.
/// A lane a compaction left behind is passed over (see
/// [`LaneAgg::superseded_by`]), however large it was.
/// Requests, output, and the dim `↑` stay session-wide.
///
/// Reading the session's latest row instead, of whatever lane, was the
/// earlier shape here, on the assumption that single-lane sessions
/// dominate. They do not: on the real log 95 of 129 multi-request
/// sessions held more than one lane, and at 12% of instants the latest
/// row's model differed from the main lane's — a haiku title call or a
/// subagent turn landing last swapped the row's model, ctx and prompt
/// to a lane that is not the conversation, and reset its idle clock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SessionAgg {
    /// The display session id: its own raw id, or an explicit child's parent.
    /// [`NO_SESSION`] groups rows with a NULL raw id.
    pub session: String,
    /// Explicitly linked child accounting by content-free role. Empty for
    /// unlinked sessions and rows of the parent.
    pub child_roles: Vec<ChildRoleAgg>,
    /// Measurement rows in this display session, including linked children.
    pub requests: usize,
    /// Measurement rows in the main lane — the CONTEXT panel's floor
    /// counts the conversation's turns, not a subagent's.
    pub lane_requests: usize,
    /// The main lane's latest non-NULL model; `None` when no row of
    /// that lane reported one.
    pub model: Option<String>,
    /// The provider of the row that most recently named
    /// [`SessionAgg::model`] — the per-provider key the
    /// fetched-catalogue ceiling lookup needs, moved on every
    /// model-naming row so the model·provider pairing stays true
    /// (a model-less row cannot move it). `None` when no
    /// model-naming row carried a provider.
    pub provider: Option<String>,
    /// The main lane's latest prompt — `input + cache_read + cache writes`,
    /// the measure the "prompt now" figure and the CONTEXT bars share.
    /// `None` unless every
    /// operand is known: anthropic's `input_tokens` excludes cache
    /// writes, so a row without its write share does not understate
    /// the context — it refuses to guess it (see [`prompt_of`]).
    pub input_now: Option<i64>,
    /// The high-water mark of [`SessionAgg::input_now`] over the main
    /// lane's rows where the whole prompt is known; `None` when none
    /// are.
    pub input_peak: Option<i64>,
    /// Sum of reported output tokens over every lane; `None` when no row
    /// reported output.
    pub output_total: Option<i64>,
    /// The main lane's latest message count — the `msgs` column; `None`
    /// when that row carried none (`?`, never zero).
    pub req_messages: Option<i64>,
    /// The main lane's latest compaction generation — the `cmpct` column.
    /// The lane's LATEST marker is read, not a count over
    /// the window, and zero/absent renders as `-`; `None` and zero
    /// stay distinct here and render the same.
    pub compact_generations: Option<i64>,
    /// The main lane's latest row was served on a rewritten (newer)
    /// model — the bright `↑`.
    pub forced_latest: bool,
    /// Some row in the window was, in any lane — the dim `↑` when not
    /// the latest.
    pub forced_any: bool,
    /// The session holds a live allowance for the quota window now
    /// running, and which: the `$` marker for an overage release (past
    /// the armed gate, spending overage where the others stop), the `%`
    /// for a plan release (past the gate until the plan is spent, never
    /// into overage). Decided by the caller from the allowances table
    /// against the current meter resets, and passed in as a map.
    pub released: Option<Release>,
    /// A gate notice is the last thing the session heard: its newest
    /// decision row (a measurement, a release, or a notice) is a quota
    /// block, a cold notice or a cold recap, so the frontend is sitting
    /// on the notice waiting for the operator. The `!` marker. A turn
    /// that went through afterwards, by whatever means, clears it.
    pub stopped: bool,
    /// The context ceiling of the main lane's model, resolved through the
    /// chain (see [`session_ctx`]): the hand-verified catalogue first
    /// ([`resolve_context_window`] of the model, as of that lane's latest row
    /// — it encodes the claude native-1M/fixed-200k identities, the
    /// beta phases, and the gpt-5.6-sol/luna 872k declarations), then
    /// the fetched catalogue of the provider that named it (a
    /// provider listing's `Declared` ceiling — the openrouter `?`
    /// becomes a real window), then unknown — `?` renders, never a
    /// guess.
    pub ctx: ContextWindow,
    /// The display session's name from its transcript (see [super::labels]).
    /// A linked child reads the explicit parent's label, never its own raw
    /// lane id; this is read-only at view time and never stored (spec: SEC#no-prompt-or-completion-content-is-recorded).
    /// `None` makes the view fall back to the display session id.
    pub label: Option<Label>,
    /// The main lane's newest row timestamp (epoch ms) — the idle clock
    /// and the table's order. A subagent's turn does not touch the
    /// cache worth keeping warm, so it does not reset idle either.
    pub latest_ts_ms: i64,
    /// The session's requests in flight, longest-running first, each
    /// from its own [in-flight record](crate::store::InFlightRequest).
    /// Empty when none is.
    pub in_flight: Vec<InFlightRequest>,
    /// The newest of the session's requests to reach a final outcome
    /// failed — the `✗` marker. A request still in flight neither sets
    /// nor clears it, and a failure a fallback recovered from is not a
    /// final outcome.
    pub failed: bool,
    /// [`SessionAgg::model`], [`SessionAgg::provider`] and
    /// [`SessionAgg::ctx`] come from the newest model the session was
    /// routed to, because no response of the session has named one yet.
    pub model_unserved: bool,
}

/// Billed-cost aggregation. Only `cost_kind = billed` is summed today;
/// rows with other cost kinds are counted ([`SpendAgg::other_cost_kinds`])
/// rather than folded in — never silently dropped, never conflated.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpendAgg {
    /// Sum of billed `cost_usd`; `None` when the window has no billed row.
    pub billed_total: Option<f64>,
    /// How many rows produced [`SpendAgg::billed_total`].
    pub billed_requests: usize,
    /// Per-provider·model billed breakdown, largest billed first.
    pub breakdown: Vec<ProviderModelSpend>,
    /// Measurement rows with NULL cost — rendered as "no cost data".
    pub no_cost_data: usize,
    /// Measurement rows carrying a non-billed cost kind (estimated,
    /// plan-equivalent): priced, so not "no cost data", but not billed
    /// either. Zero until phase 2+ introduces those kinds.
    pub other_cost_kinds: usize,
}

impl SpendAgg {
    /// Whether the window carries a dollar figure worth a panel: a
    /// billed total, or a breakdown line with its amount.
    ///
    /// The counts alone do not qualify. On a subscription backend no
    /// row is ever billed, so "no billed cost data", "no cost data: N
    /// reqs", and "N reqs with non-billed cost" are all the panel
    /// could ever say — a standing restatement of the plan's shape,
    /// not a reading, taking width the quota meters need. Once a cost
    /// exists the unpriced count is the invariant-3 counter beside it,
    /// so the panel and that line render together.
    pub(crate) fn carries_cost(&self) -> bool {
        self.billed_total.is_some() || !self.breakdown.is_empty()
    }
}

/// One per-provider·model billed line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProviderModelSpend {
    /// The `provider` column; `None` rendered as [`NO_SESSION`]-style dash.
    pub provider: Option<String>,
    /// The `model` column; `None` rendered the same way.
    pub model: Option<String>,
    /// Billed dollars in this provider·model group.
    pub billed: f64,
    /// Billed requests in this group.
    pub requests: usize,
}

/// Request-rate aggregation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RateAgg {
    /// Requests per minute over the whole window (count / minutes).
    pub per_minute: f64,
    /// One bucket per minute in the window, oldest first. Measurement rows
    /// fill `requests`; error rows fill `errors` so the sparkline can flag
    /// them.
    pub buckets: Vec<MinuteBucket>,
}

/// One sparkline bucket (one minute of the window).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct MinuteBucket {
    /// API-measurement rows in this minute.
    pub requests: usize,
    /// `kind = error` rows in this minute, for the flagged sparkline marks.
    pub errors: usize,
}

/// One TOKENS-panel bucket: a sum over
/// the rows that reported the metric, plus how many did not. A sum of
/// zero over rows that all reported is a real zero; the same sum with
/// `unavailable > 0` is a floor, and the panel renders it with the `≥`
/// that says so — never as a complete figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct BucketAgg {
    /// Sum of the reported values.
    pub value: i64,
    /// Measurement rows that did not report the metric.
    pub unavailable: usize,
}

impl BucketAgg {
    /// Add one row's reading: reported values sum, absent ones count.
    fn add(&mut self, value: Option<i64>) {
        match value {
            Some(value) => self.value += value,
            None => self.unavailable += 1,
        }
    }
}

/// Where the window's input tokens went (the TOKENS panel's shape):
/// the four input buckets, output, and the cache-metric
/// counters the hit-rate lines need. `requests` is the window's
/// measurement-row count — the per-request averages' denominator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TokensAgg {
    /// Fresh input: the new turn's content, never a cache hit.
    pub fresh_input: BucketAgg,
    /// Cache read: the reusable prefix, served from cache.
    pub cache_read: BucketAgg,
    /// Cache write, 1-hour TTL — the tier Claude Code uses.
    pub write_1h: BucketAgg,
    /// Cache write, 5-minute TTL.
    pub write_5m: BucketAgg,
    /// Output tokens (no shared denominator with the input buckets —
    /// a bar against them would be meaningless).
    pub output: BucketAgg,
    /// Reasoning/thinking tokens — the panel's reasoning row (an
    /// output-side bucket like output: no input-denominator bar).
    pub reasoning: BucketAgg,
    /// The window's measurement rows — the averages' denominator.
    pub requests: usize,
    /// Rows missing any cache metric (read, either write tier):
    /// hit-rate lines cannot be computed over them.
    pub cache_unknown: usize,
    /// Rows whose cache read was not above zero — "reused nothing".
    pub cold: usize,
}

impl TokensAgg {
    /// Total rewritten tokens: the two write tiers' known sums.
    pub(crate) fn written(&self) -> i64 {
        self.write_1h.value + self.write_5m.value
    }

    /// The input buckets' total — the shares' denominator. Sums the
    /// known values only; the panel renders shares only when nothing
    /// is missing, so this is never a guessed denominator.
    pub(crate) fn input_total(&self) -> i64 {
        self.fresh_input.value + self.cache_read.value + self.write_1h.value + self.write_5m.value
    }

    /// Hit rate over the reusable prefix: cache reads as a share of
    /// everything cache could have served — reads plus rewrites, not
    /// all input. Fresh input is the new turn's content, which was
    /// never going to be a hit, so including it would drag the rate
    /// down permanently and make an improving cache look static.
    ///
    /// Three states, all explicit: [`HitRate::Unknown`] when rows are
    /// missing cache metrics (rendered `?`, never a rate);
    /// [`HitRate::NothingReusable`] when nothing was read or rewritten
    /// (no line at all — no denominator, no claim);
    /// [`HitRate::Rate`] otherwise.
    pub(crate) fn hit_rate(&self) -> HitRate {
        // Over the KNOWN sums — a floor when some rows are unknown, and
        // the caveat rides the panel's "N req unknown" note instead of
        // blanking the rate. Marking every figure unknown because some
        // rows are missing data was the over-strict reading; the
        // knowns still answer the question.
        let reusable = self.cache_read.value + self.written();
        if reusable == 0 {
            if self.cache_unknown > 0 {
                return HitRate::Unknown;
            }
            return HitRate::NothingReusable;
        }
        HitRate::Rate(self.cache_read.value as f64 / reusable as f64)
    }
}

/// The hit rate's three explicit states (see [`TokensAgg::hit_rate`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum HitRate {
    /// Some row is missing a cache metric — `?`, never a rate.
    Unknown,
    /// Nothing was read or rewritten — no line, no claim.
    NothingReusable,
    /// `cache read / (cache read + written)`.
    Rate(f64),
}

/// The pre-refresh placeholder: an empty window of the right shape.
pub(crate) fn empty(window_mins: u64) -> Snapshot {
    aggregate_in_flight(
        &[],
        &[],
        None,
        &Released::new(),
        &HashMap::new(),
        &FetchedCatalogs::default(),
        None,
        window_mins,
        0,
        0,
    )
}

/// Aggregate one window of display rows (the narrow projection the
/// display tick reads) into a [`Snapshot`]. `now_ms` is
/// the frame's reference time (bucket edges anchor to it); `total_requests` is
/// the ledger's total row count, kept distinct from the window so the
/// header can show both. `quota` is the PRECOMPUTED quota section (the
/// meter lookback aggregation, [`super::quota::aggregate`] over the
/// 7-day read), `rebuilds` the precomputed cache-rebuild section (the
/// lane walk over the 24 h tail, [`super::rebuilds`]), `released`
/// the sessions holding a live allowance for the window now running
/// (read from the allowances table against the quota section's
/// current resets), `labels` the
/// transcript-derived session labels resolved by the display read
/// (one read per session per refresh, [`super::labels::Labels`]), and
/// `catalogs` the fetched models catalogues the TUI loaded read-only
/// from the daemon's cache files (the per-provider `Declared` ceilings
/// — [`crate::catalog::fetched`]) — all built on their own slower
/// cadences or the tick itself, passed in to keep this function pure
/// over cheap inputs. Nine positional parameters is the honest shape
/// of a frame's inputs: the rows plus the precomputed/resolved
/// sections, the catalogues, and the window anchors. Rows may arrive
/// in any order — "latest" is decided by `ts_ms` throughout.
/// [`aggregate_in_flight`] over a window with nothing in flight, which is
/// what most of the aggregation's own tests are about.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn aggregate(
    rows: &[DisplayRow],
    quota: Option<&QuotaAgg>,
    released: &Released,
    labels: &HashMap<String, Label>,
    catalogs: &FetchedCatalogs,
    rebuilds: Option<RebuildAgg>,
    window_mins: u64,
    now_ms: i64,
    total_requests: i64,
) -> Snapshot {
    aggregate_in_flight(
        rows,
        &[],
        quota,
        released,
        labels,
        catalogs,
        rebuilds,
        window_mins,
        now_ms,
        total_requests,
    )
}

/// [`aggregate`]'s real form, with the requests `in_flight` at the
/// moment of the read: each shows on its session's row, counts as a
/// request and as its session's latest activity from when the server
/// began handling it, and holds its attempt group in flight whatever
/// rows of the group are already written.
#[allow(clippy::too_many_arguments)]
pub(crate) fn aggregate_in_flight(
    rows: &[DisplayRow],
    in_flight: &[InFlightRequest],
    quota: Option<&QuotaAgg>,
    released: &Released,
    labels: &HashMap<String, Label>,
    catalogs: &FetchedCatalogs,
    rebuilds: Option<RebuildAgg>,
    window_mins: u64,
    now_ms: i64,
    total_requests: i64,
) -> Snapshot {
    let window_mins = window_mins.max(1) as usize;

    // Latest-by-timestamp needs ts order; sort a copy of references so the
    // caller's slice is untouched.
    let mut sorted: Vec<&DisplayRow> = rows.iter().collect();
    sorted.sort_by_key(|row| row.ts_ms);

    let mut sessions: Vec<SessionAgg> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    // Per display session (parallel to `sessions`), raw lanes by their raw
    // session and tool-set digest. A child is grouped only for accounting: it
    // must never compete with its parent for the parent's main lane.
    let mut lanes: Vec<HashMap<(String, Option<String>), LaneAgg>> = Vec::new();
    let mut spend = SpendAgg {
        billed_total: None,
        billed_requests: 0,
        breakdown: Vec::new(),
        no_cost_data: 0,
        other_cost_kinds: 0,
    };
    let mut breakdown_index: HashMap<(Option<String>, Option<String>), usize> = HashMap::new();
    let mut buckets = vec![MinuteBucket::default(); window_mins];
    let mut tokens = TokensAgg {
        requests: 0,
        ..TokensAgg::default()
    };
    let mut errors = 0;
    let mut drift = 0;
    let mut window_requests = 0;
    // Groups of measurement rows already counted into sessions and lanes.
    let mut measured_groups = std::collections::HashSet::new();
    // Every grouped row, of any kind, counts its group as one request, so a
    // group that only failed is still a request. Its final row decides
    // whether it failed: the greatest attempt index, or the terminal row of a
    // group that never made an attempt.
    let mut finals: HashMap<AttemptGroupId, Outcome> = HashMap::new();
    // Groups counted once into their session's request count.
    let mut counted_groups = std::collections::HashSet::new();
    // The newest model each session was routed to, by session slot, with
    // when and the provider, for a session no response has yet named one
    // for.
    let mut routed: HashMap<usize, Routed> = HashMap::new();
    // Each session's newest outcome, which the `✗` marker reads.
    let mut outcomes: HashMap<String, (i64, bool)> = HashMap::new();
    // A request's server-side start is not known until it has an id, so an
    // unidentified record (read between its arrival and its first update)
    // is left out: it names no session and no model yet.
    let in_flight: Vec<&InFlightRequest> = in_flight
        .iter()
        .filter(|request| request.session_id.is_some() || request.requested_model.is_some())
        .collect();
    let live_groups: HashMap<&AttemptGroupId, &InFlightRequest> = in_flight
        .iter()
        .filter_map(|request| Some((request.attempt_group_id.as_ref()?, *request)))
        .collect();

    // A quota notice stops applying as soon as this session is routed to
    // another backend. Keep its timestamp so an older request in flight
    // cannot erase a newer notice. Cold notices remain separate: another
    // backend does not establish that their cold-cache decision changed.
    #[derive(Clone, Copy)]
    enum StopState {
        Clear,
        Quota,
        Cold,
    }
    let mut stopped: HashMap<String, (i64, StopState)> = HashMap::new();

    for row in sorted {
        let named = display_key(row.lineage.as_ref(), row.session_id.as_deref());
        let key = named.clone().unwrap_or_else(|| NO_SESSION.to_owned());
        let decision = match row.kind {
            None | Some(RowKind::Released) => Some(StopState::Clear),
            Some(RowKind::Blocked) => Some(StopState::Quota),
            Some(RowKind::Cold | RowKind::ColdRecap) => Some(StopState::Cold),
            Some(_)
                if row
                    .provider
                    .as_deref()
                    .is_some_and(|provider| provider != crate::release::GATED_BACKEND)
                    && matches!(stopped.get(&key), Some((_, StopState::Quota))) =>
            {
                Some(StopState::Clear)
            }
            Some(_) => None,
        };
        if let Some(decision) = decision {
            stopped.insert(key, (row.ts_ms, decision));
        }
        // Error/drift metrics see every row kind — proxy-written rows are
        // their only source — and error rows mark their minute's bucket.
        match row.kind {
            Some(RowKind::Error) => {
                errors += 1;
                buckets[bucket_of(row.ts_ms, now_ms, window_mins)].errors += 1;
            }
            Some(RowKind::FidelityDrift) => drift += 1,
            _ => {}
        }
        let measurement = is_api_measurement(row.kind);
        let failed = matches!(row.kind, Some(RowKind::Error | RowKind::RouteUnavailable));
        // A request is placed in the minute the server began handling it,
        // which a row from before that was recorded cannot say: it falls
        // back to when the row was written. One still in flight is placed
        // by its record, whatever its first row says.
        let began = |group: Option<&AttemptGroupId>| {
            group
                .and_then(|group| live_groups.get(group))
                .map(|live| live.started_ms)
                .or(row.started_ms)
                .unwrap_or(row.ts_ms)
        };
        if let Some(group) = &row.attempt_group_id {
            let index = row.attempt_index.map(crate::store::AttemptIndex::get);
            let outcome = Outcome {
                index,
                failed,
                ts_ms: row.ts_ms,
                session: named
                    .clone()
                    .or_else(|| measurement.then(|| NO_SESSION.to_owned())),
            };
            match finals.entry(group.clone()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    window_requests += 1;
                    buckets[bucket_of(began(Some(group)), now_ms, window_mins)].requests += 1;
                    slot.insert(outcome);
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    if index >= slot.get().index {
                        slot.insert(outcome);
                    }
                }
            }
        } else if measurement {
            window_requests += 1;
            buckets[bucket_of(began(None), now_ms, window_mins)].requests += 1;
        }
        // A request outcome with no group is its own request: a
        // measurement, a failure, or a gate stopping it. Like a group's, it
        // marks the sessionless row only as a measurement, since that row
        // is the unattributed traffic and not a session that failed.
        if row.attempt_group_id.is_none()
            && (named.is_some() || measurement)
            && matches!(
                row.kind,
                None | Some(
                    RowKind::Error
                        | RowKind::RouteUnavailable
                        | RowKind::Blocked
                        | RowKind::Cold
                        | RowKind::ColdRecap
                )
            )
        {
            note_outcome(
                &mut outcomes,
                named.as_deref().unwrap_or(NO_SESSION),
                row.ts_ms,
                failed,
            );
        }

        // Every row naming a session gives it a row, whatever its kind
        // (spec: UTUI#sessions): a
        // session only a gate has stopped is the one most in need of a
        // release. Rows naming none give a row only as measurements, as
        // they always have.
        let slot = (named.is_some() || measurement).then(|| {
            let key = named.clone().unwrap_or_else(|| NO_SESSION.to_owned());
            let slot = session_slot(&mut sessions, &mut index, &mut lanes, key, released, labels);
            sessions[slot].latest_ts_ms = sessions[slot].latest_ts_ms.max(row.ts_ms);
            slot
        });
        if let Some(slot) = slot {
            let first = match &row.attempt_group_id {
                Some(group) => counted_groups.insert(group.clone()),
                None => measurement,
            };
            if first {
                let session = &mut sessions[slot];
                session.requests += 1;
                if let Some(lineage) = &row.lineage {
                    let role = lineage.child_role();
                    if let Some(aggregate) = session
                        .child_roles
                        .iter_mut()
                        .find(|aggregate| aggregate.role == role)
                    {
                        aggregate.requests += 1;
                    } else {
                        session.child_roles.push(ChildRoleAgg { role, requests: 1 });
                    }
                }
            }
            if let Some(model) = &row.effective_model {
                routed.insert(
                    slot,
                    Routed {
                        at_ms: row.started_ms.unwrap_or(row.ts_ms),
                        model: model.clone(),
                        provider: row.provider.clone(),
                    },
                );
            }
        }
        if !measurement {
            continue; // every panel below is measurements-only
        }
        let counts_as_request = row
            .attempt_group_id
            .as_ref()
            .is_none_or(|group| measured_groups.insert(group.clone()));

        // TOKENS: every measurement row reports into the buckets it
        // carries and counts against the ones it does not.
        tokens.requests += 1;
        tokens.fresh_input.add(row.input);
        tokens.cache_read.add(row.cache_read);
        tokens.write_1h.add(row.cache_write_1h);
        tokens.write_5m.add(row.cache_write_5m);
        tokens.output.add(row.output);
        tokens.reasoning.add(row.reasoning);
        // The structural rule matches `prompt_of`'s: (None, Some) is a
        // KNOWN whole-write total (the apportioned 1-hour charge), and
        // (None, None) on the openai family is structural — the metric
        // does not exist there. Only an anthropic-shaped row with no
        // write share at all is unknown here.
        let writes_known = row.cache_write_5m.is_some()
            || row.cache_write_1h.is_some()
            || !anthropic_shaped(row.provider.as_deref());
        if row.cache_read.is_none() || !writes_known {
            tokens.cache_unknown += 1;
        }
        if !row.cache_read.is_some_and(|read| read > 0) {
            tokens.cold += 1;
        }

        // Sessions group only under explicit, validated lineage. The raw
        // session stays in the lane key, so a linked child contributes usage
        // to its parent without becoming the parent's conversation lane.
        // Unlinked ids, including UUID-looking ones, remain independent.
        let raw_session = row
            .session_id
            .clone()
            .unwrap_or_else(|| NO_SESSION.to_owned());
        let slot = slot.expect("a measurement row has a session slot");
        let session = &mut sessions[slot];
        if let Some(output) = row.output {
            session.output_total = Some(session.output_total.unwrap_or(0) + output);
        }
        session.forced_any |= row.forced_to.is_some();
        if raw_session != NO_SESSION {
            for ((session, tools), lane) in &mut lanes[slot] {
                if *session == raw_session && *tools != row.tools_hash {
                    lane.superseded |= lane.superseded_by(row);
                }
            }
        }
        lanes[slot]
            .entry((raw_session, row.tools_hash.clone()))
            .or_default()
            .add(row, counts_as_request);

        // Cost: billed sums, everything else stays explicit (above).
        match (row.cost_usd, row.cost_kind) {
            (Some(cost), Some(CostKind::Billed)) => {
                spend.billed_total = Some(spend.billed_total.unwrap_or(0.0) + cost);
                spend.billed_requests += 1;
                // The label is the upstream endpoint the backend NAMED
                // (openrouter's serving provider), falling back to the
                // backend id — the provider info the panel exists to
                // show; the model rides beside it.
                let key = (
                    row.serving_provider
                        .clone()
                        .or_else(|| row.provider.clone()),
                    row.model.clone(),
                );
                let slot = *breakdown_index.entry(key.clone()).or_insert_with(|| {
                    spend.breakdown.push(ProviderModelSpend {
                        provider: key.0.clone(),
                        model: key.1.clone(),
                        billed: 0.0,
                        requests: 0,
                    });
                    spend.breakdown.len() - 1
                });
                let entry = &mut spend.breakdown[slot];
                entry.billed += cost;
                entry.requests += 1;
            }
            (Some(_), _) => spend.other_cost_kinds += 1,
            (None, _) => spend.no_cost_data += 1,
        }
    }

    // Requests in flight, oldest first (spec: UTUI#requests-in-flight). Each is a request of its session
    // from when the server began handling it, unless rows of its group
    // already counted it; and each is its session's latest activity.
    for request in &in_flight {
        let key = display_key(request.lineage.as_ref(), request.session_id.as_deref())
            .unwrap_or_else(|| NO_SESSION.to_owned());
        if request
            .provider
            .as_deref()
            .is_some_and(|provider| provider != crate::release::GATED_BACKEND)
            && matches!(stopped.get(&key), Some((at, StopState::Quota)) if request.started_ms > *at)
        {
            stopped.insert(key.clone(), (request.started_ms, StopState::Clear));
        }
        let slot = session_slot(&mut sessions, &mut index, &mut lanes, key, released, labels);
        let session = &mut sessions[slot];
        session.latest_ts_ms = session.latest_ts_ms.max(request.started_ms);
        session.in_flight.push((*request).clone());
        let seen = request
            .attempt_group_id
            .as_ref()
            .is_some_and(|group| finals.contains_key(group));
        if !seen {
            window_requests += 1;
            buckets[bucket_of(request.started_ms, now_ms, window_mins)].requests += 1;
        }
        let counted = request
            .attempt_group_id
            .as_ref()
            .is_some_and(|group| counted_groups.contains(group));
        if !counted {
            session.requests += 1;
            if let Some(lineage) = &request.lineage {
                let role = lineage.child_role();
                if let Some(aggregate) = session
                    .child_roles
                    .iter_mut()
                    .find(|aggregate| aggregate.role == role)
                {
                    aggregate.requests += 1;
                } else {
                    session.child_roles.push(ChildRoleAgg { role, requests: 1 });
                }
            }
        }
        if let Some(model) = &request.effective_model
            && routed
                .get(&slot)
                .is_none_or(|routed| request.started_ms > routed.at_ms)
        {
            routed.insert(
                slot,
                Routed {
                    at_ms: request.started_ms,
                    model: model.clone(),
                    provider: request.provider.clone(),
                },
            );
        }
    }
    // A group's outcome is its final row's, and a group still in flight has
    // none yet: its rows so far may hold a failure the client will never
    // see.
    for (group, outcome) in &finals {
        if !live_groups.contains_key(group)
            && let Some(session) = &outcome.session
        {
            note_outcome(&mut outcomes, session, outcome.ts_ms, outcome.failed);
        }
    }

    // Each display session reads a main lane from its own raw session when
    // present; only a parent absent from this window falls back to a child
    // lane. Children never displace an observed parent conversation lane.
    // The context ceiling is then a catalogue lookup off that lane's model.
    // catalogue first, then the fetched catalogue of the provider that
    // named it — resolved as of the lane's latest row, so a phased
    // capability resolves to the phase that applied, never to today's
    // against historical rows.
    for (slot, (session, lanes)) in sessions.iter_mut().zip(lanes).enumerate() {
        session.stopped = stopped
            .get(&session.session)
            .is_some_and(|(_, state)| !matches!(state, StopState::Clear));
        session.failed = outcomes
            .get(&session.session)
            .is_some_and(|(_, failed)| *failed);
        let has_parent_lane = lanes
            .keys()
            .any(|(raw_session, _)| raw_session == &session.session);
        if let Some((_, main)) = lanes
            .into_iter()
            .filter(|((raw_session, _), _)| !has_parent_lane || raw_session == &session.session)
            .max_by(|(a_key, a), (b_key, b)| {
                // spec: UTUI#sessions
                b.superseded
                    .cmp(&a.superseded)
                    .then_with(|| a.held.cmp(&b.held))
                    .then_with(|| a.latest_ts_ms.cmp(&b.latest_ts_ms))
                    // Last resort, so the pick never rests on hash order.
                    .then_with(|| b_key.cmp(a_key))
            })
        {
            session.lane_requests = main.requests;
            session.model = main.model;
            session.provider = main.provider;
            session.input_now = main.input_now;
            session.input_peak = main.input_peak;
            session.req_messages = main.req_messages;
            session.compact_generations = main.compact_generations;
            session.forced_latest = main.forced_latest;
            session.latest_ts_ms = main.latest_ts_ms;
        }
        // A request in flight is its session's latest activity, and one on
        // the session's own conversation, rather than a child's, is the
        // newest word on how long it is. Everything only a response
        // reports keeps the latest completed request's value.
        if let Some(newest) = session.in_flight.iter().map(|req| req.started_ms).max() {
            session.latest_ts_ms = session.latest_ts_ms.max(newest);
        }
        if let Some(messages) = session
            .in_flight
            .iter()
            .rev()
            .filter(|request| request.lineage.is_none())
            .find_map(|request| request.req_messages)
        {
            session.req_messages = Some(messages);
        }
        // No response of the session has named a model: the one it was
        // routed to is the nearest thing, marked as not yet served.
        if session.model.is_none()
            && let Some(routed) = routed.get(&slot)
        {
            session.model = Some(routed.model.clone());
            session.provider = routed.provider.clone();
            session.model_unserved = true;
        }
        session.ctx = session_ctx(
            session.model.as_deref(),
            session.provider.as_deref(),
            session.latest_ts_ms,
            catalogs,
        );
    }

    // Most-recent-first; session name breaks ties for a stable order.
    sessions.sort_by(|a, b| {
        b.latest_ts_ms
            .cmp(&a.latest_ts_ms)
            .then_with(|| a.session.cmp(&b.session))
    });
    spend.breakdown.sort_by(|a, b| {
        b.billed
            .partial_cmp(&a.billed)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.provider
                    .cmp(&b.provider)
                    .then_with(|| a.model.cmp(&b.model))
            })
    });

    Snapshot {
        window_mins: window_mins as u64,
        now_ms,
        total_requests,
        // Not a window figure: the display tick reads it separately
        // (see the field) and sets it on the returned snapshot.
        latest_started_ms: None,
        window_requests,
        window_empty: rows.is_empty() && in_flight.is_empty(),
        sessions,
        spend,
        rate: RateAgg {
            per_minute: window_requests as f64 / window_mins as f64,
            buckets,
        },
        tokens,
        // Precomputed by the caller on the QUOTA cadence — the lane
        // walk's 24 h read is far too heavy for the display tick.
        rebuilds,
        errors,
        failed_requests: finals
            .iter()
            .filter(|(group, outcome)| outcome.failed && !live_groups.contains_key(group))
            .count(),
        drift,
        // Precomputed by the caller on the QUOTA cadence — the meter
        // lookback's 20k-row read and its aggregation are far too heavy
        // for the display tick (the spin this split fixed).
        quota: quota.cloned(),
    }
}

/// A group's final outcome so far, as the ts-ordered pass reads it.
struct Outcome {
    /// The attempt index of the row that decides it.
    index: Option<i64>,
    failed: bool,
    /// When that row was written.
    ts_ms: i64,
    /// The display session the group belongs to, where its rows say one.
    session: Option<String>,
}

/// The newest model a session was routed to, from a row or a request in
/// flight.
struct Routed {
    at_ms: i64,
    model: String,
    provider: Option<String>,
}

/// The display session a row or request belongs to: the explicit parent
/// where lineage links one, else its own session; `None` for neither.
fn display_key(lineage: Option<&SessionLineage>, session_id: Option<&str>) -> Option<String> {
    lineage
        .map(|lineage| lineage.parent_session_id().to_owned())
        .or_else(|| session_id.map(str::to_owned))
}

/// Keep a session's newest outcome, ties going to the later write.
fn note_outcome(
    outcomes: &mut HashMap<String, (i64, bool)>,
    session: &str,
    ts_ms: i64,
    failed: bool,
) {
    match outcomes.get_mut(session) {
        Some(entry) if entry.0 > ts_ms => {}
        Some(entry) => *entry = (ts_ms, failed),
        None => {
            outcomes.insert(session.to_owned(), (ts_ms, failed));
        }
    }
}

/// The slot of a display session, creating it on first sight.
fn session_slot(
    sessions: &mut Vec<SessionAgg>,
    index: &mut HashMap<String, usize>,
    lanes: &mut Vec<HashMap<(String, Option<String>), LaneAgg>>,
    key: String,
    released: &Released,
    labels: &HashMap<String, Label>,
) -> usize {
    *index.entry(key.clone()).or_insert_with(|| {
        sessions.push(SessionAgg {
            session: key.clone(),
            child_roles: Vec::new(),
            requests: 0,
            lane_requests: 0,
            model: None,
            provider: None,
            input_now: None,
            input_peak: None,
            output_total: None,
            req_messages: None,
            compact_generations: None,
            forced_latest: false,
            forced_any: false,
            released: released.get(&key).copied(),
            stopped: false,
            ctx: ContextWindow::Unknown,
            label: labels.get(&key).cloned(),
            latest_ts_ms: i64::MIN,
            in_flight: Vec::new(),
            failed: false,
            model_unserved: false,
        });
        lanes.push(HashMap::new());
        sessions.len() - 1
    })
}

/// One lane's running state over the ts-ordered pass: what the session
/// row reads if this lane turns out to be the main one.
#[derive(Debug, Default)]
struct LaneAgg {
    /// Measurement rows in the lane.
    requests: usize,
    /// The latest row's prompt with unknown operands as zero — the
    /// main-lane selector only, never displayed. The predecessor's
    /// `held` summed what it had the same way: a missing write share
    /// should not take a 400k conversation out of the running against
    /// a utility lane.
    held: i64,
    /// The latest row's timestamp.
    latest_ts_ms: i64,
    /// The latest non-NULL model and the provider of the row naming it.
    model: Option<String>,
    provider: Option<String>,
    /// The latest row's whole prompt ([`prompt_of`]) and the lane's
    /// high-water mark of it.
    input_now: Option<i64>,
    input_peak: Option<i64>,
    /// The latest row's message count and compaction generation.
    req_messages: Option<i64>,
    compact_generations: Option<i64>,
    /// The latest row was served on a rewritten model.
    forced_latest: bool,
    /// The conversation was compacted and carried on in another lane
    /// since this one last spoke ([`LaneAgg::superseded_by`]).
    superseded: bool,
}

impl LaneAgg {
    /// Whether `row`, from another lane of the same session, shows that
    /// the conversation was compacted and moved off this lane.
    ///
    /// Compacting can change the tool set, and so the lane. The old lane
    /// then keeps its pre-compaction prompt as its latest, and being the
    /// largest it stood in for the session until it left the window: a
    /// session compacted from 968k to 92k still read 968k.
    ///
    /// The marker alone does not tell, because a fork copies the whole
    /// conversation, first message included. A fork is at least as long
    /// as what it copied, though, and a compacted conversation is
    /// shorter. A row without a message count proves nothing.
    fn superseded_by(&self, row: &DisplayRow) -> bool {
        row.compact_generations.is_some_and(|marks| marks > 0)
            && row.ts_ms - self.latest_ts_ms >= SUPERSEDED_AFTER_MS
            && matches!(
                (row.req_messages, self.req_messages),
                (Some(now), Some(before)) if now < before
            )
    }

    /// Fold the next row in ts order: the last write is the latest
    /// row's value.
    fn add(&mut self, row: &DisplayRow, counts_as_request: bool) {
        self.requests += usize::from(counts_as_request);
        self.latest_ts_ms = row.ts_ms;
        self.held = [
            row.input,
            row.cache_read,
            row.cache_write_5m,
            row.cache_write_1h,
        ]
        .into_iter()
        .map(|value| value.unwrap_or(0))
        .sum();
        if row.model.is_some() {
            self.model = row.model.clone();
            // The provider of the row that named the model — moved on
            // every model-naming row (the latest namer wins), so the
            // pairing the fetched-catalogue lookup needs stays true
            // even when the same model string repeats across
            // providers.
            self.provider = row.provider.clone();
        }
        // The prompt needs every operand; a missing one is unknown.
        self.input_now = prompt_of(row);
        if let Some(now) = self.input_now
            && self.input_peak.is_none_or(|peak| now > peak)
        {
            self.input_peak = Some(now);
        }
        self.req_messages = row.req_messages;
        self.compact_generations = row.compact_generations;
        self.forced_latest = row.forced_to.is_some();
        // Speaking again is proof the lane was not left behind.
        self.superseded = false;
    }
}

/// The session's prompt size from one row: the fresh input, the cache
/// read, and the cache writes, summed — `None` when any operand is
/// unknown, because a prompt figure built on a missing operand is a
/// guess, not a number.
///
/// The write term's arity is protocol arithmetic, but the total is what
/// matters: a row whose split is unknown charges the whole write to the
/// 1-hour tier (the conservative apportionment, `ttl_split_known =
/// false`), so `(None, Some(one))` is a KNOWN total — the prompt is
/// `input + read + one`. Only a 5-minute write with no 1-hour share
/// alongside it is uninterpretable (the fold never produces it; if it
/// ever appears, unknown beats a guess).
///
/// The `(None, None)` case is protocol-keyed: anthropic's
/// `input_tokens` EXCLUDES the cache buckets, so an anthropic-shaped
/// row reporting no write has an unknown prompt — a write may have gone
/// unreported. The openai-chat family has no cache-write metric at all
/// (`input + cache_read` already is the whole `prompt_tokens`), so a
/// NULL write there is structural, and the prompt is complete without
/// it. Anything not identifiable as an anthropic backend gets the
/// openai-chat arithmetic; a future anthropic-shaped backend must carry
/// the `anthropic` prefix to keep its prompts honest here.
fn prompt_of(row: &DisplayRow) -> Option<i64> {
    let input = row.input?;
    let cache_read = row.cache_read?;
    let writes = match (row.cache_write_5m, row.cache_write_1h) {
        (Some(five), Some(one)) => five + one,
        (None, Some(one)) => one, // the apportioned whole-write total
        (None, None) if anthropic_shaped(row.provider.as_deref()) => return None,
        (None, None) => 0,              // openai-shaped: structural, not unknown
        (Some(_), None) => return None, // uninterpretable; never produced
    };
    Some(input + cache_read + writes)
}

/// Whether a provider speaks the anthropic usage shape, whose
/// `input_tokens` excludes the cache buckets (see [`prompt_of`]).
fn anthropic_shaped(provider: Option<&str>) -> bool {
    provider.is_some_and(|provider| provider.starts_with("anthropic"))
}

/// The session's context ceiling: the catalogue chain of its latest
/// model — the hand-verified catalogue first
/// ([`resolve_context_window`]), then the fetched catalogue of the
/// provider that named the model (a provider listing's `Declared`
/// ceiling, exact id match), resolved as of the latest row's
/// timestamp (its own served-at). No betas and no learned declaration:
/// the hand-verified catalogue carries the exact identities that
/// matter (claude native-1M/fixed-200k, the gpt-5.6-sol/luna 872k
/// declarations), a beta-selectable phase without captured betas stays
/// `Unknown` exactly as the catalogue leaves it, and a model outside
/// both catalogues renders `?` rather than inheriting a family's
/// ceiling.
fn session_ctx(
    model: Option<&str>,
    provider: Option<&str>,
    latest_ts_ms: i64,
    catalogs: &FetchedCatalogs,
) -> ContextWindow {
    let Some(model) = model else {
        return ContextWindow::Unknown;
    };
    let fetched = provider.and_then(|provider| catalogs.context_window_of(provider, model));
    let at = jiff::Timestamp::from_millisecond(latest_ts_ms)
        .ok()
        .map(|ts| ts.strftime("%Y-%m-%d").to_string());
    resolve_context_window(model, None, fetched, None, at.as_deref())
}

/// The minute bucket a timestamp falls into: index `window_mins - 1` is the
/// minute ending at `now_ms`, index 0 the oldest. Rows exactly on the
/// oldest edge belong to bucket 0; rows from a clock skewed into the
/// future clamp into the newest bucket rather than panicking.
fn bucket_of(ts_ms: i64, now_ms: i64, window_mins: usize) -> usize {
    let mins_ago = now_ms
        .saturating_sub(ts_ms)
        .div_euclid(60_000)
        .clamp(0, window_mins as i64 - 1);
    window_mins - 1 - mins_ago as usize
}

#[cfg(test)]
mod tests {
    use super::{NO_SESSION, Snapshot};
    use crate::store::{CostKind, DisplayRow, RowKind, SessionLineage};
    use crate::tui::testrows::{
        as_display_rows, as_meter_rows, bare, billed, display_bare, display_billed,
        display_kind_row, kind_row, metered_full,
    };
    use serde_json::json;

    /// A fixed frame time: 2026-01-21T22:13:20Z-ish, arbitrary but stable.
    const NOW: i64 = 1_769_000_000_000;
    const WINDOW: u64 = 30;

    /// The tests' shared "no precomputed sections" inputs: no quota
    /// section, no rebuild section, no released sessions — absence, not
    /// zeros, exactly what the loop passes before the quota cadence's
    /// first pass.
    fn no_sections() -> super::Released {
        super::Released::new()
    }

    /// The tests' shared "no transcript labels" input — the absent
    /// state, never a fabricated one.
    fn no_labels() -> std::collections::HashMap<String, super::Label> {
        std::collections::HashMap::new()
    }

    /// The tests' shared "no fetched catalogues" input — the absent
    /// state the loop passes before its first cache read: hand-verified
    /// lookups still resolve, fetched ones do not.
    fn no_catalogs() -> super::FetchedCatalogs {
        super::FetchedCatalogs::default()
    }

    fn agg(rows: &[DisplayRow], total: i64) -> Snapshot {
        // The tests' display rows carry no meter snapshots (the narrow
        // display shape has none to carry), so the loop's quota
        // section over this window is None — absence, not zeros. The
        // precomputed-section wiring has its own test below.
        super::aggregate(
            rows,
            None,
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            total,
        )
    }

    /// A measurement row a given number of minutes before `NOW`.
    fn mins_ago(mins: i64) -> i64 {
        NOW - mins * 60_000
    }

    #[test]
    fn explicit_children_group_only_for_display_and_keep_raw_lanes() {
        let mut parent = display_bare(mins_ago(3));
        parent.session_id = Some("parent-session".to_owned());
        parent.tools_hash = Some("parent-tools".to_owned());
        parent.input = Some(100_000);
        parent.cache_read = Some(1);
        parent.cache_write_1h = Some(0);
        parent.model = Some("parent-model".to_owned());

        let mut child = display_bare(mins_ago(1));
        child.session_id = Some("guardian:parent-session".to_owned());
        child.lineage = SessionLineage::codex_guardian("guardian:parent-session");
        child.tools_hash = Some("child-tools".to_owned());
        child.input = Some(500_000);
        child.cache_read = Some(1);
        child.cache_write_1h = Some(0);
        child.model = Some("child-model".to_owned());
        child.output = Some(7);

        let mut unlinked = display_bare(mins_ago(2));
        unlinked.session_id = Some("nearby-uuid".to_owned());
        unlinked.input = Some(2);
        unlinked.cache_read = Some(1);
        unlinked.cache_write_1h = Some(0);

        let snapshot = agg(&[parent, child, unlinked], 3);
        assert_eq!(snapshot.sessions.len(), 2);
        let parent = snapshot
            .sessions
            .iter()
            .find(|session| session.session == "parent-session")
            .expect("display parent");
        assert_eq!(parent.requests, 2, "linked child contributes accounting");
        assert_eq!(parent.output_total, Some(7));
        assert_eq!(parent.child_roles.len(), 1);
        assert_eq!(parent.child_roles[0].role.as_str(), "guardian");
        assert_eq!(parent.child_roles[0].requests, 1);
        assert_eq!(parent.model.as_deref(), Some("parent-model"));
        assert_eq!(parent.lane_requests, 1, "child lane stays separate");
        assert!(
            snapshot
                .sessions
                .iter()
                .any(|session| session.session == "nearby-uuid")
        );
    }

    #[test]
    fn linked_child_without_parent_uses_its_raw_lane_for_context() {
        let mut child = display_bare(mins_ago(1));
        child.session_id = Some("guardian:missing-parent".to_owned());
        child.lineage = SessionLineage::codex_guardian("guardian:missing-parent");
        child.tools_hash = Some("child-tools".to_owned());
        child.input = Some(50);
        child.cache_read = Some(1);
        child.cache_write_1h = Some(0);
        child.model = Some("child-model".to_owned());

        let snapshot = agg(&[child], 1);
        assert_eq!(snapshot.sessions.len(), 1);
        let display = &snapshot.sessions[0];
        assert_eq!(display.session, "missing-parent");
        assert_eq!(display.model.as_deref(), Some("child-model"));
        assert_eq!(display.lane_requests, 1);
    }

    #[test]
    fn grouped_measurements_count_once_but_keep_attempt_usage() {
        let group = crate::store::AttemptGroupId::new("feedfeedfeedfeedfeedfeedfeedfeed").unwrap();
        let mut first = display_bare(mins_ago(2));
        first.session_id = Some("ses-group".to_owned());
        first.attempt_group_id = Some(group.clone());
        first.attempt_index = Some(crate::store::AttemptIndex::zero());
        first.input = Some(3);
        let mut second = display_bare(mins_ago(1));
        second.session_id = Some("ses-group".to_owned());
        second.attempt_group_id = Some(group);
        second.attempt_index = Some(crate::store::AttemptIndex::try_from(1).unwrap());
        second.input = Some(5);

        let snap = agg(&[first, second], 1);
        assert_eq!(snap.window_requests, 1);
        assert_eq!(snap.sessions[0].requests, 1);
        assert_eq!(snap.tokens.fresh_input.value, 8);
    }

    fn grouped(kind: Option<RowKind>, group: &str, index: Option<i64>, mins: i64) -> DisplayRow {
        let mut row = match kind {
            None => display_bare(mins_ago(mins)),
            Some(kind) => display_kind_row(mins_ago(mins), kind),
        };
        row.attempt_group_id = Some(crate::store::AttemptGroupId::new(group).unwrap());
        row.attempt_index = index.map(|index| crate::store::AttemptIndex::try_from(index).unwrap());
        row
    }

    #[test]
    fn a_request_a_fallback_recovered_has_attempt_errors_and_no_failure() {
        let group = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let snap = agg(
            &[
                grouped(Some(RowKind::Error), group, Some(0), 3),
                grouped(None, group, Some(1), 2),
            ],
            1,
        );
        assert_eq!(snap.window_requests, 1);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.failed_requests, 0);
    }

    #[test]
    fn a_group_that_only_failed_is_still_a_request_and_a_failure() {
        let failed_attempts = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let unroutable = "cccccccccccccccccccccccccccccccc";
        let snap = agg(
            &[
                grouped(Some(RowKind::Error), failed_attempts, Some(0), 4),
                grouped(Some(RowKind::Error), failed_attempts, Some(1), 3),
                grouped(Some(RowKind::RouteUnavailable), unroutable, None, 2),
            ],
            1,
        );
        assert_eq!(snap.window_requests, 2);
        assert_eq!(snap.errors, 2, "attempt errors are counted per row");
        assert_eq!(snap.failed_requests, 2);
        assert_eq!(snap.sessions.len(), 0, "failures are not measurements");
    }

    #[test]
    fn the_final_row_decides_whatever_order_the_ledger_returned_it() {
        let group = "dddddddddddddddddddddddddddddddd";
        // The success is attempt 1 but older by timestamp than the error of
        // attempt 0 after a clock step: the greatest index wins.
        let snap = agg(
            &[
                grouped(None, group, Some(1), 5),
                grouped(Some(RowKind::Error), group, Some(0), 2),
            ],
            1,
        );
        assert_eq!(snap.failed_requests, 0);
    }

    #[test]
    fn sessions_group_order_and_latest_values() {
        let rows = vec![
            display_billed(
                mins_ago(5),
                Some("ses-a"),
                "model-a",
                "openrouter",
                100,
                900,
                50,
                0.001,
            ),
            display_billed(
                mins_ago(2),
                Some("ses-a"),
                "model-b",
                "openrouter",
                200,
                800,
                60,
                0.002,
            ),
            display_billed(mins_ago(1), None, "model-c", "openrouter", 30, 0, 10, 0.003),
            display_billed(
                mins_ago(10),
                Some("ses-b"),
                "model-b",
                "openrouter",
                5,
                5,
                5,
                0.004,
            ),
        ];
        let snap = agg(&rows, 4);

        // Most-recent-first; the NULL-session group rides under a dash.
        let names: Vec<&str> = snap.sessions.iter().map(|s| s.session.as_str()).collect();
        assert_eq!(names, vec![NO_SESSION, "ses-a", "ses-b"]);

        let ses_a = &snap.sessions[1];
        assert_eq!(ses_a.requests, 2);
        assert_eq!(ses_a.model.as_deref(), Some("model-b"), "latest model wins");
        assert_eq!(ses_a.input_now, Some(1_000));
        assert_eq!(ses_a.input_peak, Some(1_000));
        assert_eq!(ses_a.output_total, Some(110));
        assert_eq!(ses_a.latest_ts_ms, mins_ago(2));

        let null_session = &snap.sessions[0];
        assert_eq!(null_session.session, NO_SESSION);
        assert_eq!(null_session.requests, 1);
        assert_eq!(
            null_session.input_now,
            Some(30),
            "zero cache_read is a real zero"
        );
    }

    #[test]
    fn absent_operands_stay_unknown_not_zero() {
        // One row with input but no cache_read, one with both, one with
        // neither — in a single session.
        let mut no_cache = display_bare(mins_ago(3));
        no_cache.session_id = Some("ses-x".into());
        no_cache.input = Some(500);
        let mut both = display_bare(mins_ago(2));
        both.session_id = Some("ses-x".into());
        both.input = Some(100);
        both.cache_read = Some(50);
        both.output = Some(7);
        let mut neither = display_bare(mins_ago(1)); // latest row: no tokens at all
        neither.session_id = Some("ses-x".into());

        let snap = agg(&[no_cache, both, neither], 3);
        assert_eq!(snap.sessions.len(), 1);
        let s = &snap.sessions[0];
        assert_eq!(s.requests, 3);
        assert_eq!(
            s.input_now, None,
            "latest row's missing operand makes the sum unknown, not zero"
        );
        assert_eq!(
            s.input_peak,
            Some(150),
            "peak is the max over rows where the sum is known"
        );
        assert_eq!(
            s.output_total,
            Some(7),
            "unknown output rows contribute nothing"
        );
        assert_eq!(s.model, None, "no row ever reported a model");
    }

    #[test]
    fn spend_bills_only_billed_and_counts_the_rest() {
        let rows = vec![
            display_billed(
                mins_ago(9),
                Some("ses-a"),
                "glm",
                "openrouter",
                1,
                1,
                1,
                1.5,
            ),
            display_billed(
                mins_ago(8),
                Some("ses-a"),
                "glm",
                "openrouter",
                1,
                1,
                1,
                2.5,
            ),
            display_billed(
                mins_ago(7),
                Some("ses-b"),
                "gpt",
                "example_router",
                1,
                1,
                1,
                1.0,
            ),
            display_billed(mins_ago(6), None, "glm", "openrouter", 1, 1, 1, 0.25),
            display_bare(mins_ago(5)), // measurement without cost: no cost data
            display_bare(mins_ago(4)), // …and another
        ];
        let mut priced_unkinded = display_bare(mins_ago(3));
        priced_unkinded.cost_usd = Some(0.75); // cost present, kind NULL: priced, not billed
        let rows = [rows, vec![priced_unkinded]].concat();

        let snap = agg(&rows, 7);
        let spend = &snap.spend;
        assert_eq!(spend.billed_total, Some(5.25));
        assert_eq!(spend.billed_requests, 4);
        assert_eq!(spend.no_cost_data, 2, "NULL cost is counted, never dropped");
        assert_eq!(
            spend.other_cost_kinds, 1,
            "priced-but-unkinded is not silently folded"
        );

        // Grouped by provider·model, not by session: the NULL-session row
        // joins the openrouter·glm line.
        assert_eq!(spend.breakdown.len(), 2);
        assert_eq!(
            (
                spend.breakdown[0].provider.as_deref(),
                spend.breakdown[0].billed
            ),
            (Some("openrouter"), 4.25),
            "largest billed first"
        );
        assert_eq!(spend.breakdown[0].requests, 3);
        assert_eq!(spend.breakdown[0].model.as_deref(), Some("glm"));
        assert_eq!(
            (
                spend.breakdown[1].provider.as_deref(),
                spend.breakdown[1].billed
            ),
            (Some("example_router"), 1.0)
        );

        // NULL provider/model group under the dash, not under a fake name.
        let mut no_provider = display_bare(mins_ago(2));
        no_provider.cost_usd = Some(9.0);
        no_provider.cost_kind = Some(CostKind::Billed);
        let snap = agg(&[no_provider], 1);
        let entry = &snap.spend.breakdown[0];
        assert_eq!(entry.provider, None);
        assert_eq!(entry.model, None);
        assert_eq!(entry.billed, 9.0);
    }

    #[test]
    fn counts_alone_carry_no_cost() {
        // The subscription shape: unpriced and non-billed rows only.
        // Every count is non-zero and there is still no dollar figure.
        let mut priced_unkinded = display_bare(mins_ago(2));
        priced_unkinded.cost_usd = Some(0.75);
        let snap = agg(&[display_bare(mins_ago(3)), priced_unkinded], 2);
        assert_eq!(snap.spend.no_cost_data, 1);
        assert_eq!(snap.spend.other_cost_kinds, 1);
        assert!(!snap.spend.carries_cost());
        assert!(!agg(&[], 0).spend.carries_cost(), "an empty window");

        // One billed row is a cost, even a zero one: a billed $0 is a
        // reading, not absence.
        let mut billed = display_bare(mins_ago(1));
        billed.cost_usd = Some(0.0);
        billed.cost_kind = Some(CostKind::Billed);
        assert!(agg(&[billed], 1).spend.carries_cost());
    }

    #[test]
    fn billed_zero_is_a_real_zero_not_absence() {
        let mut row = display_bare(mins_ago(1));
        row.cost_usd = Some(0.0);
        row.cost_kind = Some(CostKind::Billed);
        let snap = agg(&[row], 1);
        assert_eq!(snap.spend.billed_total, Some(0.0));
        assert_eq!(snap.spend.billed_requests, 1);
        assert_eq!(snap.spend.no_cost_data, 0);
    }

    #[test]
    fn rate_buckets_per_minute_and_error_flags() {
        // 10 measurement rows in three different minutes, plus one error
        // and one drift row (which must not count as requests).
        let mut rows = Vec::new();
        for _ in 0..6 {
            rows.push(display_bare(mins_ago(3)));
        }
        for _ in 0..3 {
            rows.push(display_bare(mins_ago(2)));
        }
        rows.push(display_bare(mins_ago(0)));
        rows.push(display_kind_row(mins_ago(2), RowKind::Error));
        rows.push(display_kind_row(mins_ago(1), RowKind::FidelityDrift));

        let snap = agg(&rows, 12);
        assert_eq!(snap.window_requests, 10);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.drift, 1);
        assert!((snap.rate.per_minute - 10.0 / 30.0).abs() < 1e-12);

        // 30 one-minute buckets, oldest first: index = 29 − minutes-ago.
        let requests: Vec<usize> = snap.rate.buckets.iter().map(|b| b.requests).collect();
        assert_eq!(snap.rate.buckets.len(), 30);
        assert_eq!(requests[26], 6);
        assert_eq!(requests[27], 3);
        assert_eq!(requests[29], 1);
        assert_eq!(
            snap.rate.buckets.iter().map(|b| b.requests).sum::<usize>(),
            10
        );

        // The error row flags its own minute's bucket but adds no request.
        assert_eq!(snap.rate.buckets[27].errors, 1);
        assert_eq!(snap.rate.buckets[27].requests, 3);

        // Boundary: a row exactly on the window's oldest edge lands in
        // bucket 0.
        let snap = agg(&[display_bare(NOW - 30 * 60_000)], 1);
        assert_eq!(snap.rate.buckets[0].requests, 1);

        // Clock-skewed future row clamps into the newest bucket.
        let snap = agg(&[display_bare(NOW + 5_000)], 1);
        assert_eq!(snap.rate.buckets[29].requests, 1);
    }

    #[test]
    fn proxy_kinds_are_excluded_from_sessions_spend_and_rate() {
        let rows = vec![
            display_billed(
                mins_ago(1),
                Some("ses-a"),
                "glm",
                "openrouter",
                1,
                1,
                1,
                0.5,
            ),
            display_kind_row(mins_ago(1), RowKind::Blocked),
            display_kind_row(mins_ago(1), RowKind::Released),
            display_kind_row(mins_ago(1), RowKind::Cold),
            display_kind_row(mins_ago(1), RowKind::ColdQuiet),
            display_kind_row(mins_ago(1), RowKind::Awake),
            display_kind_row(mins_ago(1), RowKind::Error),
            display_kind_row(mins_ago(1), RowKind::FidelityDrift),
        ];
        let snap = agg(&rows, 8);

        assert_eq!(snap.window_requests, 1);
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].requests, 1);
        assert_eq!(snap.spend.billed_total, Some(0.5));
        assert_eq!(snap.spend.no_cost_data, 0);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.drift, 1);
        assert_eq!(
            snap.rate.buckets.iter().map(|b| b.requests).sum::<usize>(),
            1
        );
    }

    #[test]
    fn empty_window_is_no_data_not_zero_data() {
        let snap = agg(&[], 42);
        assert!(snap.window_empty, "no rows at all");
        assert_eq!(snap.total_requests, 42, "the ledger count is still known");
        assert_eq!(snap.window_requests, 0);
        assert!(snap.sessions.is_empty());
        assert_eq!(snap.spend.billed_total, None, "no billed data, not $0");
        assert_eq!(snap.spend.billed_requests, 0);
        assert_eq!(
            snap.spend.no_cost_data, 0,
            "zero rows lacking cost: a real zero"
        );
        assert_eq!(snap.errors, 0);
        assert_eq!(snap.drift, 0);
        assert_eq!(snap.rate.per_minute, 0.0);
        assert_eq!(snap.rate.buckets.len(), 30);

        // The distinction that matters: a window with rows but no cost
        // data is NOT an empty window — absence of billing is visible as
        // a count, and the window is not "no data".
        let snap = agg(&[display_bare(mins_ago(1))], 1);
        assert!(!snap.window_empty);
        assert_eq!(snap.window_requests, 1);
        assert_eq!(snap.spend.billed_total, None, "still no billed data");
        assert_eq!(
            snap.spend.no_cost_data, 1,
            "but explicitly one row without cost"
        );
    }

    #[test]
    fn zero_window_mins_clamps_to_one() {
        let snap = super::aggregate(
            &[display_bare(NOW)],
            None,
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            0,
            NOW,
            1,
        );
        assert_eq!(snap.window_mins, 1);
        assert_eq!(snap.rate.buckets.len(), 1);
        assert_eq!(snap.rate.buckets[0].requests, 1);
        assert_eq!(snap.rate.per_minute, 1.0);
    }

    #[test]
    fn the_quota_section_comes_from_the_lookback_not_the_window() {
        // The wiring this panel rides: the section is aggregated from
        // the meter lookback, which holds rows the display window does
        // not — a burn needs a span a window cannot provide — and rows
        // without meter snapshots leave it absent, never zero-filled.
        let mut in_window = bare(mins_ago(2));
        in_window.rate_limits = Some(json!({"util5h": 0.42, "reset5h": 123, "claim": "five_hour"}));
        let mut older_reading = bare(mins_ago(60));
        older_reading.rate_limits = Some(json!({"util5h": 0.30, "reset5h": 123}));

        let lookback = [older_reading, in_window];
        let quota_section = super::super::quota::aggregate(
            &as_meter_rows(&lookback),
            NOW,
            NOW - 12 * 60 * 60_000,
            NOW.saturating_sub(WINDOW as i64 * 60_000),
        );
        let snap = super::aggregate(
            &as_display_rows(&[lookback[1].clone()]),
            quota_section.as_ref(),
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            2,
        );
        let quota = snap.quota.expect("the lookback carries meter snapshots");
        assert_eq!(one(&quota).meters.len(), 1, "only the 5h meter is carried");
        // Every figure is from the NEWEST reading, which lives in the
        // window here — and the claim from the same reading.
        assert!((one(&quota).meters[0].util - 0.42).abs() < 1e-9);
        assert_eq!(one(&quota).binding.as_deref(), Some("five_hour"));

        // A lookback of rows without meters: no section at all.
        let meterless = [bare(mins_ago(90))];
        let quota_section = super::super::quota::aggregate(
            &as_meter_rows(&meterless),
            NOW,
            NOW,
            NOW.saturating_sub(WINDOW as i64 * 60_000),
        );
        let snap = super::aggregate(
            &[display_bare(mins_ago(1))],
            quota_section.as_ref(),
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            2,
        );
        assert_eq!(snap.quota, None);
    }

    #[test]
    fn out_of_order_input_still_picks_latest_by_ts() {
        // Rows deliberately out of ts order: the newer one must win as
        // "latest" for model and input_now.
        let rows = vec![
            display_billed(
                mins_ago(1),
                Some("ses-a"),
                "newer-model",
                "openrouter",
                10,
                20,
                1,
                0.1,
            ),
            display_billed(
                mins_ago(4),
                Some("ses-a"),
                "older-model",
                "openrouter",
                100,
                200,
                2,
                0.2,
            ),
        ];
        let snap = agg(&rows, 2);
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].model.as_deref(), Some("newer-model"));
        assert_eq!(snap.sessions[0].input_now, Some(30));
        assert_eq!(snap.sessions[0].input_peak, Some(300));
        assert_eq!(snap.sessions[0].latest_ts_ms, mins_ago(1));
    }

    // ── the narrow read vs the full-row read (the refactor's proof) ────

    #[test]
    fn the_narrow_read_aggregates_identically_to_the_full_row_read() {
        use crate::store::Store;

        let store = Store::open(":memory:").expect("scratch store");
        // A mixed ledger, every rule the aggregation has:
        // - billed rows across providers and models, several carrying
        //   `extra.serving_provider` (the production openrouter shape):
        //   the full-row read parses that JSON, the narrow read never
        //   fetches it, and the breakdown must not care either way —
        //   its label is the backend `provider` column, never the
        //   serving provider;
        // - a plan-equivalent row (priced, never billed), NULL-cost
        //   rows, and a real 0.0 billed cost;
        // - error and fidelity-drift rows (the error counter, the drift
        //   counter, the sparkline flag — never requests);
        // - NULL sessions (the dash group) and a NULL-provider·model
        //   billed row (the breakdown's dash group);
        // - two rows sharing one timestamp (the id tie-break decides
        //   the session's latest model; both reads must preserve it);
        // - meter snapshots on two measurements, for the precomputed
        //   quota section the loop passes in — columns the display
        //   read does not even fetch.
        //
        // Insertion order is deliberately not ts order, so the reads'
        // (ts, id) ordering is exercised, not the seed's.
        let relace = |row: crate::store::RequestRow| {
            let mut row = row;
            row.extra = Some(json!({"serving_provider": "Relace"}));
            row
        };
        let rows = vec![
            billed(
                mins_ago(12),
                Some("ses-a"),
                "z-ai/glm-5.3",
                "openrouter",
                12_000,
                6_000,
                800,
                2.5,
            ), // id 1
            {
                let mut row = kind_row(mins_ago(7), RowKind::Error);
                row.status = Some(500);
                row.error_type = Some("upstream".to_owned());
                row // id 2
            },
            relace(billed(
                mins_ago(25),
                Some("ses-a"),
                "z-ai/glm-5.3",
                "openrouter",
                10_000,
                5_000,
                700,
                1.5,
            )), // id 3
            {
                let mut row = metered_full(
                    mins_ago(30),
                    json!({"util5h": 0.20, "reset5h": (NOW + 3 * 60 * 60_000) / 1000}),
                );
                row.session_id = Some("ses-d".to_owned());
                row.model = Some("claude-opus-5".to_owned());
                row.provider = Some("anthropic_sub".to_owned());
                row.input = Some(4_000);
                row.cache_read = Some(1_000);
                row.output = Some(200);
                row.cost_usd = Some(1.5);
                row.cost_kind = Some(CostKind::PlanEquivalent);
                row // id 4
            },
            {
                let mut row = billed(
                    mins_ago(15),
                    None,
                    "z-ai/glm-5.3",
                    "example_router",
                    200,
                    50,
                    20,
                    1.0,
                );
                row.extra = Some(json!({"serving_provider": "Elsewhere"}));
                row // id 5
            },
            {
                let mut row = bare(mins_ago(10));
                row.session_id = Some("ses-c".to_owned());
                row.model = Some("m-first".to_owned());
                row.req_messages = Some(3);
                row.compact_generations = Some(1);
                row // id 6 — same ts as the next row
            },
            {
                let mut row = bare(mins_ago(10));
                row.session_id = Some("ses-c".to_owned());
                row.model = Some("m-second".to_owned());
                row.req_messages = Some(4);
                row.compact_generations = Some(1);
                row.forced_to = Some("z-ai/glm-5.3".to_owned());
                row // id 7 — the id tie-break makes this the later row
            },
            {
                let mut row = billed(
                    mins_ago(20),
                    None,
                    "z-ai/glm-5.3",
                    "openrouter",
                    1_000,
                    0,
                    100,
                    0.5,
                );
                row.extra = Some(json!({"serving_provider": "Kimi"}));
                row // id 8
            },
            {
                let mut row = bare(mins_ago(8));
                row.session_id = Some("ses-a".to_owned());
                row.model = Some("claude-opus-5".to_owned());
                row.provider = Some("anthropic_sub".to_owned());
                row.input = Some(5_000);
                row.cache_read = Some(2_000);
                row.cache_write_5m = Some(100);
                row.cache_write_1h = Some(200);
                row.output = Some(300);
                row.req_messages = Some(31);
                row.compact_generations = Some(2);
                row.cost_usd = Some(9.0);
                row.cost_kind = Some(CostKind::PlanEquivalent);
                row // id 9
            },
            {
                let mut row = metered_full(
                    mins_ago(4),
                    json!({
                        "util5h": 0.42, "reset5h": (NOW + 3 * 60 * 60_000) / 1000,
                        "status5h": "allowed", "claim": "five_hour",
                    }),
                );
                row.session_id = Some("ses-d".to_owned());
                row.model = Some("claude-opus-5".to_owned());
                row.provider = Some("anthropic_sub".to_owned());
                row.input = Some(6_000);
                row.cache_read = Some(3_000);
                row.cache_write_5m = Some(0);
                row.cache_write_1h = Some(400);
                row.output = Some(400);
                row.req_messages = Some(67);
                row.compact_generations = Some(1);
                row.cost_usd = Some(1.7);
                row.cost_kind = Some(CostKind::PlanEquivalent);
                row.gate_on = Some(true);
                row // id 10
            },
            billed(
                mins_ago(18),
                Some("ses-b"),
                "openai/gpt-5.2",
                "openrouter",
                500,
                100,
                50,
                1.0,
            ), // id 11 — billed, no `extra` at all
            {
                let mut row = kind_row(mins_ago(13), RowKind::FidelityDrift);
                row.drift_digest = Some("sha256:drift1".to_owned());
                row // id 12
            },
            {
                let mut row = bare(mins_ago(6));
                row.input = Some(50); // no cache_read: the sum is unknown
                row // id 13
            },
            relace(billed(
                mins_ago(11),
                Some("ses-a"),
                "z-ai/glm-5.3",
                "openrouter",
                300,
                300,
                0,
                0.0,
            )), // id 14 — a real zero billed cost
            {
                let mut row = bare(mins_ago(9));
                row.session_id = Some("ses-c".to_owned());
                row.input = Some(10);
                row.cache_read = Some(10);
                row.output = Some(5);
                row.req_messages = Some(5);
                row.compact_generations = Some(0);
                row.cost_usd = Some(3.5);
                row.cost_kind = Some(CostKind::Billed);
                row // id 15 — NULL provider AND model: the dash group
            },
            bare(mins_ago(5)), // id 16
        ];
        let total = rows.len() as i64;
        store
            .record_requests(&rows)
            .expect("seed the scratch ledger");

        // OLD shape: the full-row materialisation the display refresh
        // used to pay — 59 columns, six JSON parses per row —
        // projected onto the ten fields the aggregation reads. The
        // projection is test scaffolding the real old path never ran
        // (it read the fields off the full rows directly), so the old
        // totals below are UPPER bounds.
        let full = store.requests_since(0, 10_000).expect("full-row read");
        assert_eq!(full.len(), rows.len(), "the fixture is under the cap");
        let quota = quota_of(&store);
        let via_old = super::aggregate(
            &as_display_rows(&full),
            quota.as_ref(),
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            total,
        );

        // NEW path: the narrow read the display cadence now uses —
        // ten columns, no JSON parse.
        let narrow = store.display_rows_since(0, 10_000).expect("narrow read");
        assert_eq!(
            narrow.len(),
            full.len(),
            "no filter: the display read keeps every row kind"
        );
        let via_new = super::aggregate(
            &narrow,
            quota.as_ref(),
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            total,
        );

        assert_eq!(
            via_old, via_new,
            "the narrow read must aggregate identically to the full-row read"
        );

        // Spot figures pinning WHICH rules had to survive the switch —
        // equal-but-wrong would still fail here.
        let snap = via_new;
        assert!(!snap.window_empty);
        assert_eq!(
            snap.window_requests, 14,
            "measurements only — proxy kinds never count"
        );
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.drift, 1);
        assert_eq!(snap.spend.billed_total, Some(10.0)); // 1.5+0.5+1+1+2.5+0+3.5, exact in f64
        assert_eq!(snap.spend.billed_requests, 7);
        assert_eq!(
            snap.spend.no_cost_data, 4,
            "NULL cost is counted, never dropped"
        );
        assert_eq!(
            snap.spend.other_cost_kinds, 3,
            "plan-equivalent rows are priced but never billed"
        );
        // Breakdown: largest billed first, the equal-cost pair
        // tie-broken by provider then model, the NULL-provider row
        // grouped under the dash — and every label is the backend
        // `provider` column, never `extra.serving_provider` (no
        // "Relace"/"Elsewhere"/"Kimi" anywhere).
        let breakdown = &snap.spend.breakdown;
        assert_eq!(breakdown.len(), 6);
        // The label is the serving provider the backend named, not the
        // backend id — "Kimi"/"Relace"/"Elsewhere" are openrouter's
        // upstream endpoints, and that grouping is the panel's point.
        assert_eq!(
            (
                breakdown[0].provider.as_deref(),
                breakdown[0].model.as_deref(),
                breakdown[0].billed,
                breakdown[0].requests,
            ),
            (None, None, 3.5, 1),
            "the NULL-provider·model row groups under the dash, largest first"
        );
        assert_eq!(
            (
                breakdown[1].provider.as_deref(),
                breakdown[1].model.as_deref(),
                breakdown[1].billed,
                breakdown[1].requests,
            ),
            (Some("openrouter"), Some("z-ai/glm-5.3"), 2.5, 1),
            "a billed row with no serving label falls back to the backend id"
        );
        assert_eq!(
            (
                breakdown[2].provider.as_deref(),
                breakdown[2].billed,
                breakdown[2].requests
            ),
            (Some("Relace"), 1.5, 2),
            "both Relace-served rows group under their endpoint, the zero-cost one included"
        );
        assert_eq!(
            breakdown[3].provider.as_deref(),
            Some("Elsewhere"),
            "equal-cost tie-break is label-asc"
        );
        assert_eq!(
            breakdown[4].provider.as_deref(),
            Some("openrouter"),
            "…then model-asc within the label"
        );
        assert_eq!(
            breakdown[5].provider.as_deref(),
            Some("Kimi"),
            "…and the smallest billed group last"
        );
        // Sessions, most-recent-first, the NULL-session group under
        // the dash; ses-c's model comes from the LATER id of the
        // equal-ts pair — the narrow read preserved the (ts, id)
        // ordering that decides it.
        let names: Vec<&str> = snap.sessions.iter().map(|s| s.session.as_str()).collect();
        assert_eq!(names, vec!["ses-d", NO_SESSION, "ses-a", "ses-c", "ses-b"]);
        assert_eq!(snap.sessions[3].model.as_deref(), Some("m-second"));
        assert_eq!(
            snap.sessions[1].input_peak,
            Some(1_000),
            "a zero cache_read is a real zero"
        );
        // The phase-5 columns survived the narrow read too: the
        // latest row decides `msgs`/`cmpct`/the bright `↑` (id 7 wins
        // the equal-ts pair for the model; id 15 is later still, so
        // ses-c's `msgs` is ITS value and the `↑` goes dim — an
        // earlier rewrite, not the latest turn), the prompt sums the
        // anthropic write share (id 9: 5 000 + 2 000 + 100 + 200),
        // and the context ceiling is the catalogue's native-1M for
        // claude-opus-5.
        assert_eq!(snap.sessions[3].req_messages, Some(5));
        assert_eq!(snap.sessions[3].compact_generations, Some(0));
        assert!(!snap.sessions[3].forced_latest);
        assert!(snap.sessions[3].forced_any);
        assert_eq!(snap.sessions[2].input_now, Some(7_300));
        assert_eq!(snap.sessions[2].req_messages, Some(31));
        assert_eq!(snap.sessions[2].compact_generations, Some(2));
        assert_eq!(snap.sessions[0].input_now, Some(9_400));
        assert_eq!(
            snap.sessions[0].ctx,
            crate::catalog::windows::ContextWindow::Exact { tokens: 1_000_000 }
        );
        assert_eq!(
            snap.sessions[3].ctx,
            crate::catalog::windows::ContextWindow::Unknown
        );
        // Where the TOKENS panel's numbers come from: every
        // measurement row's buckets, absence counted not zeroed.
        let tokens = &snap.tokens;
        assert_eq!(tokens.requests, 14);
        assert_eq!(tokens.fresh_input.value, 39_060);
        assert_eq!(tokens.cache_read.value, 17_460);
        assert_eq!(tokens.write_1h.value, 600);
        assert_eq!(tokens.write_5m.value, 100);
        assert_eq!(tokens.fresh_input.unavailable, 3);
        assert_eq!(tokens.cache_read.unavailable, 4);
        assert_eq!(
            tokens.cache_unknown, 5,
            "genuinely unknown cache metrics only: an absent read, or an \
             anthropic-shaped row with no write share — the openai family's \
             structural absence is not unknown"
        );
        // The error row flagged its own minute's bucket and added no
        // request there.
        assert_eq!(
            snap.rate.buckets[22],
            super::MinuteBucket {
                requests: 0,
                errors: 1
            }
        );
        // The meter-carrying measurements still fed the precomputed
        // quota section — through the meter read, not the display one.
        let quota = snap
            .quota
            .as_ref()
            .expect("the seeded meters make a section");
        assert_eq!(one(quota).meters.len(), 1, "only the 5h meter is carried");
        assert_eq!(one(quota).binding.as_deref(), Some("five_hour"));
        assert!(quota.gate_on && !quota.gate_assumed);

        // The absent case is parity too: a window past every row reads
        // empty on both paths — "no data", not "rows that measured
        // nothing".
        let via_old = super::aggregate(
            &as_display_rows(&store.requests_since(NOW, 10).expect("old read")),
            None,
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            total,
        );
        let via_new = super::aggregate(
            &store.display_rows_since(NOW, 10).expect("narrow read"),
            None,
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            total,
        );
        assert_eq!(via_old, via_new);
        assert!(via_new.window_empty);
    }

    /// The precomputed quota section over the scratch ledger, the way
    /// the loop's quota cadence builds it (the meter read, the 12 h
    /// lookback, the 30 m window anchor).
    /// The lookback's single account. Every fixture here serves one, so a
    /// test reading more than the first entry would be asserting about a
    /// fixture it did not write.
    fn one(agg: &super::super::quota::QuotaAgg) -> &super::super::quota::AccountQuota {
        assert_eq!(agg.accounts.len(), 1, "the fixture serves one account");
        &agg.accounts[0]
    }

    fn quota_of(store: &crate::store::Store) -> Option<super::super::quota::QuotaAgg> {
        super::super::quota::aggregate(
            &store.meter_rows_since(0, 10_000).expect("meter lookback"),
            NOW,
            NOW - 12 * 60 * 60_000,
            NOW.saturating_sub(WINDOW as i64 * 60_000),
        )
    }

    // ── the read's cost, measured ─────────────────────────────────────

    #[test]
    #[ignore = "a timing probe, not a correctness gate: seeds a scratch \
                ledger at display scale (10 000 window rows — the cap, a \
                pathologically hot 30-minute ledger) and times 100 \
                refreshes of both display-tick paths in the debug build; \
                run deliberately with --ignored"]
    fn display_window_timing_narrow_read_vs_full_row_read() {
        use crate::store::{RequestRow, Store};
        use std::time::{Duration, Instant};

        const ITERATIONS: u32 = 100;
        const SEED: i64 = 10_000; // the display window's ROW_CAP
        const WINDOW_MS: i64 = 30 * 60_000;
        const CAP: u64 = 10_000;

        // A scratch ledger under /tmp/opencode — a file DB, WAL on disk,
        // the shape the loop actually reads. Never the live one.
        let dir = crate::test_support::tempdir("toker-display-bench-");
        let store = Store::open(dir.join("bench.db")).expect("open the scratch ledger");

        // Production shape: billed openrouter rows carrying
        // `extra.serving_provider` and a `usage_raw` blob (the JSON and
        // text the old read fetched and parsed), anthropic-sub
        // plan-equivalent rows carrying full meter snapshots, NULL-cost
        // measurements, and error/drift rows — across sessions, models,
        // and the whole 30-minute window. Plus pre-window rows the
        // window itself must exclude.
        let now_ms = 2_000_000_000_000;
        let since_ms = now_ms - WINDOW_MS;
        let reset_5h = (now_ms + 3 * 60 * 60_000) / 1000;
        let sessions: [Option<&str>; 4] =
            [Some("ses-alpha"), Some("ses-beta"), Some("ses-gamma"), None];
        let models = ["z-ai/glm-5.3", "openai/gpt-5.2", "anthropic/claude-haiku"];
        let mut batch: Vec<RequestRow> = Vec::new();
        for i in 0..SEED {
            let ts_ms = since_ms + (i * WINDOW_MS) / SEED;
            let row = match i % 20 {
                0..=8 => {
                    // Billed openrouter, serving-provider label attached.
                    let serving = ["Relace", "Kimi", "Elsewhere"][(i % 3) as usize];
                    let mut row = billed(
                        ts_ms,
                        sessions[(i / 20) as usize % sessions.len()],
                        models[(i / 7) as usize % models.len()],
                        "openrouter",
                        1_000 + i % 900,
                        40_000 + i % 5_000,
                        i % 800,
                        0.001 + (i % 50) as f64 / 10_000.0,
                    );
                    row.extra = Some(json!({"serving_provider": serving}));
                    row.usage_raw = Some(
                        r#"{"prompt_tokens":1234,"cost":0.0021,"cost_details":{"upstream":"0.0019"}}"#
                            .to_owned(),
                    );
                    row
                }
                9..=15 => {
                    // Anthropic-sub plan-equivalent, full meter snapshot.
                    let q = |util: f64| (util * 100.0).round() / 100.0;
                    let mut row = metered_full(
                        ts_ms,
                        json!({
                            "util5h": q((i % 900) as f64 / 900.0 * 0.95),
                            "reset5h": reset_5h,
                            "util7d": q(0.10 + i as f64 / SEED as f64 * 0.60),
                            "status5h": "allowed", "claim": "five_hour",
                        }),
                    );
                    row.session_id = Some("ses-anthropic".to_owned());
                    row.model = Some("claude-opus-5".to_owned());
                    row.provider = Some("anthropic_sub".to_owned());
                    row.input = Some(30_000 + i % 4_000);
                    row.cache_read = Some(80_000);
                    row.output = Some(1_000 + i % 300);
                    row.cost_usd = Some(1.5);
                    row.cost_kind = Some(CostKind::PlanEquivalent);
                    row
                }
                16..=17 => {
                    // A NULL-cost measurement.
                    let mut row = bare(ts_ms);
                    row.session_id =
                        sessions[(i / 11) as usize % sessions.len()].map(str::to_owned);
                    row.input = Some(500);
                    row
                }
                18 => {
                    let mut row = kind_row(ts_ms, RowKind::Error);
                    row.status = Some(500);
                    row.error_type = Some("upstream".to_owned());
                    row
                }
                _ => {
                    let mut row = kind_row(ts_ms, RowKind::FidelityDrift);
                    row.drift_digest = Some("sha256:drift".to_owned());
                    row
                }
            };
            batch.push(row);
            if batch.len() == 2_500 {
                store.record_requests(&batch).expect("seed a batch");
                batch.clear();
            }
        }
        // Pre-window rows: the WHERE must exclude them from both reads.
        for i in 0..100 {
            batch.push(bare(since_ms - 1_000 - i));
        }
        store.record_requests(&batch).expect("seed the tail batch");
        let total = store.count_requests().expect("count");
        assert_eq!(total, SEED + 100, "the seed is complete");

        // Warm both paths once — page cache and statement cache — so
        // the timed iterations measure the steady state.
        std::hint::black_box(store.requests_since(since_ms, CAP).expect("warm old"));
        std::hint::black_box(store.display_rows_since(since_ms, CAP).expect("warm new"));
        let narrow_len = store
            .display_rows_since(since_ms, CAP)
            .expect("narrow")
            .len();
        assert_eq!(
            narrow_len, SEED as usize,
            "the window holds the in-window rows only"
        );

        // OLD: the full-row materialisation the display refresh used
        // to pay — 59 columns, six JSON parses per row — plus the
        // aggregation over its projection. The projection is test
        // scaffolding the real path never ran, so this total is an
        // UPPER bound on the old refresh. The quota section and the
        // count query are the same constant work on both paths and
        // are left out of both.
        let mut old_read = Duration::ZERO;
        let mut old_refresh = Duration::ZERO;
        for _ in 0..ITERATIONS {
            let t = Instant::now();
            let full = store.requests_since(since_ms, CAP).expect("full read");
            old_read += t.elapsed();
            let t = Instant::now();
            let snap = super::aggregate(
                &as_display_rows(&full),
                None,
                &no_sections(),
                &no_labels(),
                &no_catalogs(),
                None,
                30,
                now_ms,
                total,
            );
            old_refresh += t.elapsed();
            std::hint::black_box(&snap);
        }

        // NEW: the narrow read the display cadence now pays — ten
        // columns, no JSON parse — plus the same aggregation.
        let mut new_read = Duration::ZERO;
        let mut new_refresh = Duration::ZERO;
        for _ in 0..ITERATIONS {
            let t = Instant::now();
            let narrow = store
                .display_rows_since(since_ms, CAP)
                .expect("narrow read");
            new_read += t.elapsed();
            let t = Instant::now();
            let snap = super::aggregate(
                &narrow,
                None,
                &no_sections(),
                &no_labels(),
                &no_catalogs(),
                None,
                30,
                now_ms,
                total,
            );
            new_refresh += t.elapsed();
            std::hint::black_box(&snap);
        }

        // The timed path must have been doing real work.
        let snap = super::aggregate(
            &store
                .display_rows_since(since_ms, CAP)
                .expect("narrow read"),
            None,
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            30,
            now_ms,
            total,
        );
        assert!(snap.window_requests > 0 && !snap.spend.breakdown.is_empty() && snap.errors > 0);

        let ms = |total: Duration| total.as_secs_f64() * 1000.0 / ITERATIONS as f64;
        eprintln!(
            "display window over {SEED} rows, {ITERATIONS} iterations, debug build:\n  \
             old read (requests_since)                 {:8.3} ms/refresh\n  \
             old read + aggregation (upper bound)      {:8.3} ms/refresh\n  \
             new read (display_rows_since)             {:8.3} ms/refresh\n  \
             new read + aggregation (the refresh)      {:8.3} ms/refresh\n  \
             → {:.2}% of a core at one refresh per 2 s (new), {:.2}% (old upper bound)",
            ms(old_read),
            ms(old_read + old_refresh),
            ms(new_read),
            ms(new_read + new_refresh),
            ms(new_read + new_refresh) / 2000.0 * 100.0,
            ms(old_read + old_refresh) / 2000.0 * 100.0,
        );
        assert!(
            new_read + new_refresh < old_read + old_refresh,
            "the narrow refresh must beat the full-row refresh: \
             {:.3} vs {:.3} ms",
            ms(new_read + new_refresh),
            ms(old_read + old_refresh),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── the phase-5 panels' aggregation rules ─────────────────────

    /// The prompt's write share is protocol arithmetic: an anthropic
    /// backend's `input_tokens` excludes the cache buckets, so a row
    /// without its write share refuses to guess the prompt; an
    /// openai-chat backend has no cache-write metric at all, so the
    /// NULL there is structural and `input + cache_read` is already
    /// the whole prompt.
    #[test]
    fn the_prompt_sums_writes_only_where_the_protocol_has_them() {
        // anthropic: writes known → summed in; unknown → the prompt is
        // unknown, never understated.
        let mut writes = display_bare(mins_ago(3));
        writes.session_id = Some("ses-anthropic".into());
        writes.provider = Some("anthropic_sub".into());
        writes.input = Some(5_000);
        writes.cache_read = Some(2_000);
        writes.cache_write_5m = Some(100);
        writes.cache_write_1h = Some(200);
        let mut no_writes = display_bare(mins_ago(2));
        no_writes.session_id = Some("ses-anthropic".into());
        no_writes.provider = Some("anthropic_sub".into());
        no_writes.input = Some(5_000);
        no_writes.cache_read = Some(2_000);
        // openai-chat: NULL writes are the metric not existing.
        let mut openai = display_bare(mins_ago(1));
        openai.session_id = Some("ses-openai".into());
        openai.provider = Some("openrouter".into());
        openai.input = Some(1_000);
        openai.cache_read = Some(3_000);

        let snap = agg(&[writes, no_writes, openai], 3);
        let by_session = |name: &str| {
            snap.sessions
                .iter()
                .find(|s| s.session == name)
                .unwrap_or_else(|| panic!("no session {name}"))
        };
        assert_eq!(by_session("ses-anthropic").input_peak, Some(7_300));
        assert_eq!(
            by_session("ses-anthropic").input_now,
            None,
            "the latest row's unreported write makes the prompt unknown"
        );
        assert_eq!(
            by_session("ses-openai").input_now,
            Some(4_000),
            "input + cache_read is the whole openai-chat prompt"
        );
    }

    /// The context ceiling is a catalogue lookup of the latest model —
    /// exact, declared, or explicitly unknown — resolved as of the
    /// latest row, and never a family guess.
    #[test]
    fn ctx_ceilings_resolve_exact_declared_and_unknown() {
        use crate::catalog::windows::ContextWindow;
        let mut opus = display_bare(mins_ago(4));
        opus.session_id = Some("ses-opus".into());
        opus.model = Some("claude-opus-5".into());
        let mut sol = display_bare(mins_ago(3));
        sol.session_id = Some("ses-sol".into());
        sol.model = Some("gpt-5.6-sol".into());
        let mut unknown = display_bare(mins_ago(2));
        unknown.session_id = Some("ses-unknown".into());
        unknown.model = Some("gpt-5.6-terra".into());
        let mut modelless = display_bare(mins_ago(1));
        modelless.session_id = Some("ses-modelless".into());

        let snap = agg(&[opus, sol, unknown, modelless], 4);
        let ctx_of = |name: &str| {
            snap.sessions
                .iter()
                .find(|s| s.session == name)
                .unwrap_or_else(|| panic!("no session {name}"))
                .ctx
        };
        assert_eq!(
            ctx_of("ses-opus"),
            ContextWindow::Exact { tokens: 1_000_000 }
        );
        assert_eq!(
            ctx_of("ses-sol"),
            ContextWindow::Declared { tokens: 872_000 }
        );
        assert_eq!(ctx_of("ses-unknown"), ContextWindow::Unknown);
        assert_eq!(ctx_of("ses-modelless"), ContextWindow::Unknown);
    }

    /// The fetched-catalogue source in the aggregation: a session on an
    /// uncatalogued model gains a `Declared` ceiling from its
    /// provider's listing (exact id match); the hand-verified verdict
    /// survives a listing that claims otherwise; the provider of the
    /// row that NAMED the model is the pairing that decides — and a
    /// provider with no catalogue, or no provider at all, stays
    /// unknown.
    #[test]
    fn ctx_ceilings_gain_fetched_windows_per_provider() {
        use crate::catalog::fetched::{FetchedCatalog, FetchedModel};
        use crate::catalog::windows::ContextWindow;
        use serde_json::json;

        let mut catalogs = no_catalogs();
        catalogs.set(
            "openrouter",
            FetchedCatalog {
                fetched_at_ms: NOW,
                models: vec![
                    // The openrouter `?` fix: a model the hand-verified
                    // catalogue does not carry, listed with a real window.
                    FetchedModel {
                        id: "z-ai/glm-5.3".to_owned(),
                        context_window: Some(200_000),
                        chronology: None,
                        raw: json!({"id": "z-ai/glm-5.3", "context_length": 200_000}),
                    },
                    // A claude-named entry claiming a WRONG window: the
                    // hand-verified catalogue's 1M must survive it.
                    FetchedModel {
                        id: "claude-opus-5".to_owned(),
                        context_window: Some(123_456),
                        chronology: None,
                        raw: json!({"id": "claude-opus-5"}),
                    },
                ],
            },
        );
        catalogs.set(
            "codex_sub",
            FetchedCatalog {
                fetched_at_ms: NOW,
                models: vec![FetchedModel {
                    id: "gpt-6-terra".to_owned(),
                    context_window: Some(400_000),
                    chronology: None,
                    raw: json!({"slug": "gpt-6-terra", "max_context_window": 400_000}),
                }],
            },
        );
        catalogs.set(
            "anthropic",
            FetchedCatalog {
                fetched_at_ms: NOW,
                models: vec![FetchedModel {
                    id: "claude-opus-6".to_owned(),
                    context_window: Some(1_000_000),
                    chronology: None,
                    raw: json!({"id": "claude-opus-6", "max_input_tokens": 1_000_000}),
                }],
            },
        );

        // Six sessions, one per rule:
        // - openrouter row on the uncatalogued glm → the listing's ceiling;
        // - openrouter row on a catalogued claude id → hand-verified wins;
        // - codex_sub row on an uncatalogued codex slug → its listing;
        // - the same slug on openrouter (not listed there) → unknown;
        // - anthropic row on an uncatalogued claude id → the anthropic
        //   listing's window;
        // - an openrouter row whose model survived but whose naming
        //   row carried no provider → no catalogue consulted.
        let mut glm = display_bare(mins_ago(6));
        glm.session_id = Some("ses-glm".into());
        glm.model = Some("z-ai/glm-5.3".into());
        glm.provider = Some("openrouter".into());
        let mut hostile = display_bare(mins_ago(5));
        hostile.session_id = Some("ses-hostile".into());
        hostile.model = Some("claude-opus-5".into());
        hostile.provider = Some("openrouter".into());
        let mut terra = display_bare(mins_ago(4));
        terra.session_id = Some("ses-terra".into());
        terra.model = Some("gpt-6-terra".into());
        terra.provider = Some("codex_sub".into());
        let mut terra_openai = display_bare(mins_ago(3));
        terra_openai.session_id = Some("ses-terra-openai".into());
        terra_openai.model = Some("gpt-6-terra".into());
        terra_openai.provider = Some("openrouter".into());
        let mut uncatalogued_claude = display_bare(mins_ago(2));
        uncatalogued_claude.session_id = Some("ses-future-claude".into());
        uncatalogued_claude.model = Some("claude-opus-6".into());
        uncatalogued_claude.provider = Some("anthropic_sub".into());
        let mut providerless = display_bare(mins_ago(1));
        providerless.session_id = Some("ses-providerless".into());
        providerless.model = Some("z-ai/glm-5.3".into());

        let snap = super::aggregate(
            &[
                glm,
                hostile,
                terra,
                terra_openai,
                uncatalogued_claude,
                providerless,
            ],
            None,
            &no_sections(),
            &no_labels(),
            &catalogs,
            None,
            WINDOW,
            NOW,
            6,
        );
        let ctx_of = |name: &str| {
            snap.sessions
                .iter()
                .find(|s| s.session == name)
                .unwrap_or_else(|| panic!("no session {name}"))
                .ctx
        };
        assert_eq!(
            ctx_of("ses-glm"),
            ContextWindow::Declared { tokens: 200_000 },
            "the openrouter listing turns the `?` into a real ceiling"
        );
        assert_eq!(
            ctx_of("ses-hostile"),
            ContextWindow::Exact { tokens: 1_000_000 },
            "a listing claiming a different window for a claude-named model never overrides the hand-verified catalogue"
        );
        assert_eq!(
            ctx_of("ses-terra"),
            ContextWindow::Declared { tokens: 400_000 },
            "the codex listing answers for its own backend's rows"
        );
        assert_eq!(
            ctx_of("ses-terra-openai"),
            ContextWindow::Unknown,
            "per-provider: an openrouter row does not consult the codex listing"
        );
        assert_eq!(
            ctx_of("ses-future-claude"),
            ContextWindow::Declared { tokens: 1_000_000 },
            "a claude model the hand-verified catalogue does not know takes the anthropic listing's window"
        );
        assert_eq!(
            ctx_of("ses-providerless"),
            ContextWindow::Unknown,
            "a model-naming row without a provider consults no fetched catalogue"
        );

        // The provider tracked is the naming row's, and it moves with
        // the model: a session that switches models picks up the new
        // naming row's provider.
        let mut switched = display_bare(mins_ago(3));
        switched.session_id = Some("ses-switch".into());
        switched.model = Some("z-ai/glm-5.3".into());
        switched.provider = Some("openrouter".into());
        let mut later = display_bare(mins_ago(2));
        later.session_id = Some("ses-switch".into());
        later.model = Some("gpt-6-terra".into());
        later.provider = Some("codex_sub".into());
        let snap = super::aggregate(
            &[switched, later],
            None,
            &no_sections(),
            &no_labels(),
            &catalogs,
            None,
            WINDOW,
            NOW,
            2,
        );
        assert_eq!(
            snap.sessions[0].provider.as_deref(),
            Some("codex_sub"),
            "the naming row's provider, moved in step with the model"
        );
        assert_eq!(
            snap.sessions[0].ctx,
            ContextWindow::Declared { tokens: 400_000 },
            "so the ceiling follows the model that is actually served"
        );

        // The same model string re-named by a DIFFERENT provider: the
        // latest namer's provider is the pairing that counts — and a
        // model-less row after it moves nothing.
        let mut glm_openai = display_bare(mins_ago(3));
        glm_openai.session_id = Some("ses-drift".into());
        glm_openai.model = Some("z-ai/glm-5.3".into());
        glm_openai.provider = Some("openrouter".into());
        let mut glm_elsewhere = display_bare(mins_ago(2));
        glm_elsewhere.session_id = Some("ses-drift".into());
        glm_elsewhere.model = Some("z-ai/glm-5.3".into());
        glm_elsewhere.provider = Some("example_router".into());
        let mut modelless = display_bare(mins_ago(1));
        modelless.session_id = Some("ses-drift".into());
        let snap = super::aggregate(
            &[glm_openai, glm_elsewhere, modelless],
            None,
            &no_sections(),
            &no_labels(),
            &catalogs,
            None,
            WINDOW,
            NOW,
            3,
        );
        assert_eq!(
            snap.sessions[0].provider.as_deref(),
            Some("example_router"),
            "the latest row that named the model names its provider"
        );
        assert_eq!(
            snap.sessions[0].ctx,
            ContextWindow::Unknown,
            "a provider with no fetched catalogue answers nothing, even though an earlier namer had one"
        );
    }

    /// The `↑` marks rewrites (bright on the latest row, dim when only
    /// an earlier one) and the `$` marks a released session — both
    /// from inputs the loop owns, passed in as data.
    #[test]
    fn markers_follow_the_latest_row_and_the_allowance_set() {
        let mut latest = display_bare(mins_ago(2));
        latest.session_id = Some("ses-live".into());
        latest.forced_to = Some("z-ai/glm-5.3".into());
        let mut earlier_only = display_bare(mins_ago(5));
        earlier_only.session_id = Some("ses-dim".into());
        earlier_only.forced_to = Some("z-ai/glm-5.3".into());
        let mut after = display_bare(mins_ago(1));
        after.session_id = Some("ses-dim".into());
        let mut released_row = display_bare(mins_ago(3));
        released_row.session_id = Some("ses-free".into());

        let mut released = super::Released::new();
        released.insert("ses-free".to_owned(), crate::ir::Release::Overage);
        let snap = super::aggregate(
            &[latest, earlier_only, after, released_row],
            None,
            &released,
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            4,
        );
        let session = |name: &str| {
            snap.sessions
                .iter()
                .find(|s| s.session == name)
                .unwrap_or_else(|| panic!("no session {name}"))
        };
        assert!(session("ses-live").forced_latest && session("ses-live").forced_any);
        assert!(
            !session("ses-dim").forced_latest && session("ses-dim").forced_any,
            "an earlier rewrite, not the latest turn"
        );
        assert_eq!(
            session("ses-free").released,
            Some(crate::ir::Release::Overage)
        );
        assert_eq!(session("ses-live").released, None);
    }

    /// A session is `stopped` while a gate notice is the newest thing
    /// it heard, and any turn that follows (a measurement or a release)
    /// clears it. Errors, sleep-lock transitions and a withheld cold
    /// notice do not decide either way.
    #[test]
    fn a_session_is_stopped_while_a_notice_is_its_newest_decision() {
        let row = |ts, session: &str, kind: Option<RowKind>| {
            let mut row = display_bare(ts);
            row.kind = kind;
            row.session_id = Some(session.into());
            row
        };
        let rows = [
            // Blocked after its last turn: stopped.
            row(mins_ago(9), "ses-block", None),
            row(mins_ago(5), "ses-block", Some(RowKind::Blocked)),
            // A cold notice, then a turn that went through: cleared.
            row(mins_ago(9), "ses-cold", None),
            row(mins_ago(6), "ses-cold", Some(RowKind::Cold)),
            row(mins_ago(4), "ses-cold", None),
            // A cold recap answered by the gate: stopped.
            row(mins_ago(9), "ses-recap", None),
            row(mins_ago(3), "ses-recap", Some(RowKind::ColdRecap)),
            // Blocked, then released: cleared.
            row(mins_ago(9), "ses-free", None),
            row(mins_ago(6), "ses-free", Some(RowKind::Blocked)),
            row(mins_ago(5), "ses-free", Some(RowKind::Released)),
            // Noise after a turn does not stop it, and noise after a
            // notice does not clear it.
            row(mins_ago(9), "ses-quiet", None),
            row(mins_ago(4), "ses-quiet", Some(RowKind::ColdQuiet)),
            row(mins_ago(3), "ses-quiet", Some(RowKind::Error)),
            row(mins_ago(9), "ses-still", None),
            row(mins_ago(6), "ses-still", Some(RowKind::Blocked)),
            row(mins_ago(2), "ses-still", Some(RowKind::Error)),
            row(mins_ago(1), "ses-still", Some(RowKind::Awake)),
        ];
        let snap = super::aggregate(
            &rows,
            None,
            &super::Released::new(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            rows.len() as i64,
        );
        let stopped = |name: &str| {
            snap.sessions
                .iter()
                .find(|s| s.session == name)
                .unwrap_or_else(|| panic!("no session {name}"))
                .stopped
        };
        assert!(stopped("ses-block"));
        assert!(!stopped("ses-cold"), "a turn after the notice clears it");
        assert!(stopped("ses-recap"));
        assert!(!stopped("ses-free"), "a release after the block clears it");
        assert!(!stopped("ses-quiet"));
        assert!(stopped("ses-still"), "noise does not clear a stop");
    }

    /// A session row reads its main lane — the lane (`tools_hash`)
    /// whose latest row holds the largest prompt — not the latest row
    /// of any lane: a subagent on haiku writing last must not move the
    /// model, ctx, prompt, msgs, compactions, bright `↑`, or idle clock
    /// off the conversation. Requests, output, and the dim `↑` stay
    /// session-wide.
    #[test]
    fn session_rows_follow_the_main_lane_not_the_latest_row() {
        use crate::catalog::windows::ContextWindow;
        let lane_row = |at: i64, tools: &str, model: &str, read: i64, msgs: i64| {
            let mut row = display_bare(mins_ago(at));
            row.session_id = Some("ses-multi".into());
            row.tools_hash = Some(tools.into());
            row.model = Some(model.into());
            row.provider = Some("anthropic".into());
            row.input = Some(10);
            row.cache_read = Some(read);
            row.cache_write_5m = Some(0);
            row.cache_write_1h = Some(1_000);
            row.output = Some(100);
            row.req_messages = Some(msgs);
            row.compact_generations = Some(if tools == "main" { 2 } else { 0 });
            row
        };
        let mut rows = vec![
            lane_row(10, "main", "claude-opus-5", 150_000, 40),
            lane_row(8, "main", "claude-opus-5", 170_000, 42),
            lane_row(6, "main", "claude-opus-5", 160_000, 44),
            lane_row(5, "sub", "claude-haiku-4-5", 20_000, 3),
            lane_row(1, "sub", "claude-haiku-4-5", 22_000, 5),
        ];
        // An earlier main-lane rewrite and the subagent's latest one:
        // the dim mark is lit, the bright one follows the main lane.
        rows[0].forced_to = Some("claude-opus-5".into());
        rows[4].forced_to = Some("claude-haiku-4-5".into());
        // Reversed input: the pick is by timestamp and size, not order.
        rows.reverse();

        let snap = agg(&rows, 5);
        assert_eq!(snap.sessions.len(), 1);
        let session = &snap.sessions[0];
        assert_eq!(session.requests, 5, "requests stay session-wide");
        assert_eq!(session.lane_requests, 3);
        assert_eq!(session.output_total, Some(500), "output stays session-wide");
        assert_eq!(session.model.as_deref(), Some("claude-opus-5"));
        assert_eq!(session.ctx, ContextWindow::Exact { tokens: 1_000_000 });
        assert_eq!(session.input_now, Some(161_010));
        assert_eq!(session.input_peak, Some(171_010), "peak over the main lane");
        assert_eq!(session.req_messages, Some(44));
        assert_eq!(session.compact_generations, Some(2));
        assert!(
            !session.forced_latest,
            "the subagent's rewrite lit the bright mark"
        );
        assert!(session.forced_any);
        assert_eq!(
            session.latest_ts_ms,
            mins_ago(6),
            "the subagent's turn reset the idle clock"
        );
    }

    /// The main lane is picked by size, not request count, and a size
    /// tie goes to the more recent lane whatever order the rows came
    /// in. A busy utility lane must never stand in for the conversation
    /// (the predecessor's CONTEXT panel once swapped between two lanes
    /// tied at four requests each as its window slid).
    #[test]
    fn the_main_lane_is_the_largest_and_ties_go_to_the_more_recent() {
        let lane_row = |at: i64, tools: Option<&str>, read: i64| {
            let mut row = display_bare(mins_ago(at));
            row.session_id = Some("ses-lanes".into());
            row.tools_hash = tools.map(str::to_owned);
            row.provider = Some("anthropic".into());
            row.input = Some(1);
            row.cache_read = Some(read);
            row.cache_write_1h = Some(0);
            row
        };
        // Four utility calls against two conversation turns; the
        // NULL-hash rows share one lane of their own.
        let mut rows = vec![
            lane_row(9, Some("big"), 150_000),
            lane_row(4, Some("big"), 159_532),
        ];
        for at in [8, 6, 3, 2] {
            rows.push(lane_row(at, Some("util"), 7_537));
        }
        rows.push(lane_row(1, None, 7_000));
        for order in [false, true] {
            if order {
                rows.reverse();
            }
            let session = &agg(&rows, 7).sessions[0];
            assert_eq!(session.input_now, Some(159_533));
            assert_eq!(session.lane_requests, 2);
        }

        // Equal holds: the lane that spoke last wins, in either order.
        let mut tied = vec![
            lane_row(5, Some("older"), 50_000),
            lane_row(3, Some("newer"), 50_000),
            lane_row(4, Some("newer"), 1),
        ];
        tied.sort_by_key(|row| row.ts_ms);
        for order in [false, true] {
            if order {
                tied.reverse();
            }
            let session = &agg(&tied, 3).sessions[0];
            assert_eq!(session.latest_ts_ms, mins_ago(3));
            assert_eq!(session.lane_requests, 2);
        }
    }

    /// A compaction that changes the tool set moves the conversation to a
    /// new lane, and the row follows it there although the old lane's
    /// prompt was far larger. Seen on a session compacted from 968k to
    /// 92k whose row still read 968k.
    ///
    /// The other cases are the ones that must stay on the large lane.
    #[test]
    fn a_compaction_onto_a_new_lane_leaves_the_old_one_behind() {
        let lane_row = |at: i64, tools: &str, read: i64, msgs: Option<i64>, marks: i64| {
            let mut row = display_bare(mins_ago(at));
            row.session_id = Some("ses-compacted".into());
            row.tools_hash = Some(tools.into());
            row.provider = Some("anthropic".into());
            row.input = Some(0);
            row.cache_read = Some(read);
            row.cache_write_1h = Some(0);
            row.req_messages = msgs;
            row.compact_generations = (marks > 0).then_some(marks);
            row
        };
        let old = |at: i64| lane_row(at, "old", 968_000, Some(377), 1);
        let new = |at: i64| lane_row(at, "new", 92_000, Some(8), 1);
        let now = |rows: &[DisplayRow]| {
            let mut reversed = rows.to_vec();
            reversed.reverse();
            let read = agg(rows, rows.len() as i64).sessions[0].input_now;
            let same = agg(&reversed, rows.len() as i64).sessions[0].input_now;
            assert_eq!(read, same, "the pick rests on input order");
            read
        };

        assert_eq!(now(&[old(30), new(28), new(20)]), Some(92_000));
        // The first compaction: the old lane never carried the marker.
        let unmarked = lane_row(30, "old", 968_000, Some(377), 0);
        assert_eq!(now(&[unmarked, new(20)]), Some(92_000));

        // Too soon to tell a compaction from a side task.
        assert_eq!(now(&[old(30), new(28)]), Some(968_000));
        // The old lane spoke again, so it was not left behind.
        assert_eq!(now(&[old(30), new(20), old(19)]), Some(968_000));
        // A fork carries the marker, and is longer than what it copied.
        let fork = lane_row(20, "new", 92_000, Some(379), 1);
        assert_eq!(now(&[old(30), fork]), Some(968_000));
        // A subagent starts short, and without the marker.
        let subagent = lane_row(20, "new", 92_000, Some(3), 0);
        assert_eq!(now(&[old(30), subagent]), Some(968_000));
        // An unrecorded message count is not a short conversation.
        let unknown = lane_row(20, "new", 92_000, None, 1);
        assert_eq!(now(&[old(30), unknown]), Some(968_000));
    }

    /// Session labels arrive as data, keyed by session id exactly like
    /// the released set: a label names its session, an id with no label
    /// stays label-less (absence, never a fabricated name), and the
    /// NULL-session group never gets one — it is not a session, and the
    /// id the view would fall back to is the dash.
    #[test]
    fn labels_attach_by_session_id_and_absence_stays_absent() {
        let mut rows = Vec::new();
        for at in [3, 2] {
            let mut row = display_bare(mins_ago(at));
            row.session_id = Some("ses-named".into());
            row.model = Some("claude-opus-5".into());
            rows.push(row);
        }
        let mut bare = display_bare(mins_ago(1));
        bare.session_id = Some("ses-plain".into());
        rows.push(bare);
        rows.push(display_bare(mins_ago(4))); // the NULL-session group

        let mut labels = std::collections::HashMap::new();
        labels.insert(
            "ses-named".to_owned(),
            super::Label {
                cwd: Some("/home/u/code/toker".into()),
                title: Some("TUI session labels".into()),
                prompt: None,
            },
        );
        let snap = super::aggregate(
            &rows,
            None,
            &no_sections(),
            &labels,
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            4,
        );
        let session = |name: &str| {
            snap.sessions
                .iter()
                .find(|s| s.session == name)
                .unwrap_or_else(|| panic!("no session {name}"))
        };
        assert_eq!(
            session("ses-named").label,
            Some(super::Label {
                cwd: Some("/home/u/code/toker".into()),
                title: Some("TUI session labels".into()),
                prompt: None,
            })
        );
        assert_eq!(session("ses-plain").label, None);
        assert_eq!(
            session(NO_SESSION).label,
            None,
            "the NULL-session group never carries a name"
        );
    }

    /// The TOKENS buckets and their three hit-rate states: a real rate
    /// over the reusable prefix, `?` when cache metrics are missing,
    /// and no line at all when nothing was reused.
    #[test]
    fn tokens_buckets_sums_unknowns_and_the_three_hit_rate_states() {
        use super::HitRate;
        let mut hit = display_bare(mins_ago(2));
        hit.session_id = Some("ses-a".into());
        hit.input = Some(1_000);
        hit.cache_read = Some(9_000);
        hit.cache_write_1h = Some(1_000);
        hit.cache_write_5m = Some(0);
        hit.output = Some(500);

        let snap = agg(&[hit], 1);
        let tokens = &snap.tokens;
        assert_eq!(tokens.fresh_input.value, 1_000);
        assert_eq!(tokens.cache_read.value, 9_000);
        assert_eq!(tokens.write_1h.value, 1_000);
        assert_eq!(tokens.write_5m.value, 0);
        assert_eq!(tokens.output.value, 500);
        assert_eq!(tokens.requests, 1);
        assert_eq!(tokens.cache_unknown, 0);
        assert_eq!(tokens.cold, 0, "the one row reused its prefix");
        assert_eq!(tokens.input_total(), 11_000);
        assert_eq!(tokens.written(), 1_000);
        match tokens.hit_rate() {
            HitRate::Rate(rate) => assert!((rate - 0.9).abs() < 1e-12),
            other => panic!("expected a rate, got {other:?}"),
        }

        // The openai shape: the write metric does not EXIST on that
        // family (structural, not unknown) — the write buckets are
        // floors (`≥0`), the known sums carry the rate, and no caveat
        // is owed.
        let mut openai = display_bare(mins_ago(1));
        openai.session_id = Some("ses-b".into());
        openai.provider = Some("openrouter".into());
        openai.input = Some(1_000);
        openai.cache_read = Some(3_000);
        openai.output = Some(100);
        let snap = agg(&[openai], 1);
        let tokens = &snap.tokens;
        assert_eq!(tokens.cache_unknown, 0, "structural absence is not unknown");
        assert_eq!(
            tokens.write_1h.unavailable, 1,
            "the bucket still floors its figure"
        );
        match tokens.hit_rate() {
            HitRate::Rate(rate) => assert!((rate - 1.0).abs() < 1e-12),
            other => panic!("expected a rate over the knowns, got {other:?}"),
        }

        // An anthropic-shaped row missing its write share IS unknown:
        // a write may have gone unreported, and with nothing reusable
        // known either way, the rate is a `?`, never a guess.
        let mut mystery = display_bare(mins_ago(1));
        mystery.session_id = Some("ses-b2".into());
        mystery.provider = Some("anthropic_sub".into());
        mystery.input = Some(1_000);
        mystery.cache_read = Some(0);
        let snap = agg(&[mystery], 1);
        assert_eq!(snap.tokens.cache_unknown, 1);
        assert_eq!(snap.tokens.hit_rate(), HitRate::Unknown);

        // Nothing read, nothing written, everything reported: no rate
        // is claimable either way — no line at all.
        let mut cold = display_bare(mins_ago(1));
        cold.session_id = Some("ses-c".into());
        cold.input = Some(1_000);
        cold.cache_read = Some(0);
        cold.cache_write_1h = Some(0);
        cold.cache_write_5m = Some(0);
        let snap = agg(&[cold], 1);
        assert_eq!(snap.tokens.cold, 1);
        assert_eq!(snap.tokens.hit_rate(), HitRate::NothingReusable);

        // All-zero and all-reported: zeros, not absence — the total
        // is a real zero, no bucket is missing, and nothing
        // reusable means NO rate (the view's `max(total, 1)` guard),
        // never a zero rate claimed over nothing.
        let mut zeroed = display_bare(mins_ago(1));
        zeroed.session_id = Some("ses-d".into());
        zeroed.input = Some(0);
        zeroed.cache_read = Some(0);
        zeroed.cache_write_1h = Some(0);
        zeroed.cache_write_5m = Some(0);
        let snap = agg(&[zeroed], 1);
        assert_eq!(snap.tokens.input_total(), 0);
        assert_eq!(snap.tokens.cold, 1);
        assert_eq!(snap.tokens.hit_rate(), HitRate::NothingReusable);
    }

    // ── requests in flight, and sessions that only a gate or a failure touched ──

    use crate::store::{AttemptGroupId, InFlightRequest, InFlightStage};

    fn group(name: char) -> AttemptGroupId {
        AttemptGroupId::new(name.to_string().repeat(32)).unwrap()
    }

    /// A request in flight for `session`, begun `secs` seconds before `NOW`.
    fn live(session: &str, secs: i64, stage: InFlightStage) -> InFlightRequest {
        InFlightRequest {
            id: 1,
            started_ms: NOW - secs * 1_000,
            attempt_group_id: None,
            session_id: Some(session.to_owned()),
            lineage: None,
            profile: None,
            requested_model: Some("opus".to_owned()),
            req_messages: Some(7),
            stage,
            attempt_index: None,
            provider: None,
            binding_id: None,
            effective_model: None,
        }
    }

    fn agg_live(rows: &[DisplayRow], in_flight: &[InFlightRequest]) -> Snapshot {
        super::aggregate_in_flight(
            rows,
            in_flight,
            None,
            &no_sections(),
            &no_labels(),
            &no_catalogs(),
            None,
            WINDOW,
            NOW,
            rows.len() as i64,
        )
    }

    fn named(mut row: DisplayRow, session: &str) -> DisplayRow {
        row.session_id = Some(session.to_owned());
        row
    }

    fn session<'a>(snap: &'a Snapshot, name: &str) -> &'a super::SessionAgg {
        snap.sessions
            .iter()
            .find(|session| session.session == name)
            .unwrap_or_else(|| panic!("no session {name}: {:?}", snap.sessions))
    }

    #[test]
    fn a_request_in_flight_alone_gives_its_session_a_row() {
        let request = live("ses-new", 4, InFlightStage::Waiting);
        let snap = agg_live(&[], &[request]);
        let row = session(&snap, "ses-new");
        assert_eq!(row.requests, 1, "an in-flight request is a request");
        assert_eq!(row.in_flight.len(), 1);
        assert_eq!(row.latest_ts_ms, NOW - 4_000);
        assert_eq!(row.req_messages, Some(7));
        assert_eq!(snap.window_requests, 1);
        assert!(!snap.window_empty, "a window holding only a request");
        assert_eq!(snap.rate.buckets.last().unwrap().requests, 1);
    }

    #[test]
    fn the_longest_running_request_leads_and_the_rest_are_counted() {
        // Records arrive oldest first from the store, and the model keeps
        // that order, so the first is the longest-running.
        let snap = agg_live(
            &[],
            &[
                live("ses-a", 40, InFlightStage::Streaming),
                live("ses-a", 5, InFlightStage::Held),
                live("ses-b", 1, InFlightStage::Held),
            ],
        );
        let row = session(&snap, "ses-a");
        assert_eq!(row.in_flight[0].stage, InFlightStage::Streaming);
        assert_eq!(row.in_flight.len(), 2);
        assert_eq!(row.requests, 2);
        assert_eq!(session(&snap, "ses-b").in_flight.len(), 1);
    }

    #[test]
    fn an_unidentified_record_makes_no_row() {
        let mut request = live("x", 1, InFlightStage::Held);
        request.session_id = None;
        request.requested_model = None;
        let snap = agg_live(&[], &[request]);
        assert!(snap.sessions.is_empty());
        assert_eq!(snap.window_requests, 0);
    }

    #[test]
    fn a_session_only_a_gate_stopped_has_a_row_to_release() {
        let mut gate = named(display_kind_row(mins_ago(2), RowKind::Blocked), "ses-gate");
        gate.effective_model = Some("claude-opus-5".to_owned());
        gate.provider = Some("anthropic_sub".to_owned());
        let snap = agg(&[gate], 1);
        let row = session(&snap, "ses-gate");
        assert!(row.stopped);
        assert_eq!(row.requests, 0, "a gate row is no request of its own");
        assert_eq!(row.model.as_deref(), Some("claude-opus-5"));
        assert!(row.model_unserved, "routed to, never served");
        assert_eq!(row.provider.as_deref(), Some("anthropic_sub"));
        assert_eq!(row.latest_ts_ms, mins_ago(2));
    }

    #[test]
    fn a_later_non_gated_route_clears_a_quota_stop_even_before_a_measurement() {
        let mut gate = named(
            display_kind_row(mins_ago(2), RowKind::Blocked),
            "ses-switch",
        );
        gate.provider = Some("anthropic_sub".to_owned());

        let mut earlier = live("ses-switch", 180, InFlightStage::Waiting);
        earlier.provider = Some("codex_sub".to_owned());
        assert!(session(&agg_live(&[gate.clone()], &[earlier]), "ses-switch").stopped);

        let mut switched = live("ses-switch", 60, InFlightStage::Waiting);
        switched.provider = Some("codex_sub".to_owned());
        assert!(!session(&agg_live(&[gate.clone()], &[switched]), "ses-switch").stopped);

        let mut failed = named(display_kind_row(mins_ago(1), RowKind::Error), "ses-switch");
        failed.provider = Some("codex_sub".to_owned());
        assert!(!session(&agg(&[gate, failed], 2), "ses-switch").stopped);
    }

    #[test]
    fn a_non_gated_route_does_not_clear_a_cold_gate_notice() {
        let cold = named(display_kind_row(mins_ago(2), RowKind::Cold), "ses-cold");
        let mut switched = live("ses-cold", 60, InFlightStage::Waiting);
        switched.provider = Some("codex_sub".to_owned());
        assert!(session(&agg_live(&[cold], &[switched]), "ses-cold").stopped);
    }

    #[test]
    fn a_session_whose_only_request_failed_has_a_row_marked_failed() {
        let mut failed = named(
            grouped(
                Some(RowKind::Error),
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                Some(0),
                3,
            ),
            "ses-fail",
        );
        failed.effective_model = Some("claude-sonnet-5".to_owned());
        let snap = agg(&[failed], 1);
        let row = session(&snap, "ses-fail");
        assert!(row.failed);
        assert_eq!(row.requests, 1);
        assert!(row.model_unserved);
        assert_eq!(snap.failed_requests, 1);
    }

    #[test]
    fn a_served_model_beats_a_routed_one() {
        let mut gate = named(display_kind_row(mins_ago(5), RowKind::Blocked), "ses-s");
        gate.effective_model = Some("routed".to_owned());
        let mut served = named(display_bare(mins_ago(1)), "ses-s");
        served.model = Some("served".to_owned());
        served.effective_model = Some("routed".to_owned());
        let snap = agg(&[gate, served], 2);
        let row = session(&snap, "ses-s");
        assert_eq!(row.model.as_deref(), Some("served"));
        assert!(!row.model_unserved);
    }

    #[test]
    fn a_request_in_flight_names_the_routed_model_of_a_session_with_none_served() {
        let mut request = live("ses-r", 3, InFlightStage::Waiting);
        request.effective_model = Some("opus-5".to_owned());
        request.provider = Some("anthropic_sub".to_owned());
        let snap = agg_live(&[], &[request]);
        let row = session(&snap, "ses-r");
        assert_eq!(row.model.as_deref(), Some("opus-5"));
        assert!(row.model_unserved);
    }

    #[test]
    fn the_failure_mark_follows_the_newest_final_outcome() {
        let first_failed = named(
            grouped(
                Some(RowKind::Error),
                "cccccccccccccccccccccccccccccccc",
                Some(0),
                6,
            ),
            "ses-m",
        );
        let then_served = named(
            grouped(None, "dddddddddddddddddddddddddddddddd", Some(0), 4),
            "ses-m",
        );
        let then_failed = named(
            grouped(
                Some(RowKind::Error),
                "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                Some(0),
                2,
            ),
            "ses-m",
        );
        let marked = |rows: &[DisplayRow]| session(&agg(rows, 3), "ses-m").failed;
        assert!(
            marked(std::slice::from_ref(&first_failed)),
            "a failure sets it"
        );
        assert!(
            !marked(&[first_failed.clone(), then_served.clone()]),
            "a later success clears it"
        );
        assert!(
            marked(&[first_failed, then_served, then_failed]),
            "and a later failure sets it again"
        );
    }

    #[test]
    fn a_failure_a_fallback_recovered_does_not_mark_the_session() {
        let rows = [
            named(
                grouped(
                    Some(RowKind::Error),
                    "ffffffffffffffffffffffffffffffff",
                    Some(0),
                    3,
                ),
                "ses-fb",
            ),
            named(
                grouped(None, "ffffffffffffffffffffffffffffffff", Some(1), 2),
                "ses-fb",
            ),
        ];
        let snap = agg(&rows, 2);
        let row = session(&snap, "ses-fb");
        assert!(!row.failed);
        assert_eq!(row.requests, 1, "two attempts, one request");
    }

    #[test]
    fn a_group_in_flight_neither_sets_nor_clears_the_failure_mark() {
        let group_id = group('a');
        let mut failed_attempt = named(
            grouped(Some(RowKind::Error), group_id.as_str(), Some(0), 3),
            "ses-live",
        );
        failed_attempt.started_ms = Some(mins_ago(3) - 1_000);
        let mut request = live("ses-live", 100, InFlightStage::Waiting);
        request.attempt_group_id = Some(group_id.clone());
        // The group's failed attempt row is written, and the fallback is
        // still going: the client has seen no failure.
        let snap = agg_live(&[failed_attempt.clone()], &[request.clone()]);
        let row = session(&snap, "ses-live");
        assert!(!row.failed);
        assert_eq!(snap.failed_requests, 0);
        assert_eq!(
            row.requests, 1,
            "the group counts once, not once more as live"
        );
        assert_eq!(snap.window_requests, 1);

        // An earlier failure stays set while a later request is in flight.
        let earlier = named(
            grouped(
                Some(RowKind::Error),
                "99999999999999999999999999999999",
                Some(0),
                20,
            ),
            "ses-live",
        );
        let snap = agg_live(&[earlier], &[live("ses-live", 5, InFlightStage::Held)]);
        assert!(session(&snap, "ses-live").failed);
    }

    #[test]
    fn a_request_in_flight_is_placed_in_the_minute_it_began() {
        let group_id = group('b');
        // Its first row only lands as the response ends, minutes on.
        let mut row = named(grouped(None, group_id.as_str(), Some(0), 1), "ses-long");
        row.started_ms = Some(mins_ago(9));
        let snap = agg(&[row.clone()], 1);
        let buckets = &snap.rate.buckets;
        assert_eq!(buckets[buckets.len() - 1 - 9].requests, 1, "by started_ms");
        assert_eq!(buckets[buckets.len() - 2].requests, 0);

        // The same request still in flight: counted once, by its record.
        let mut request = live("ses-long", 9 * 60, InFlightStage::Streaming);
        request.attempt_group_id = Some(group_id);
        let snap = agg_live(&[row], &[request]);
        let total: usize = snap.rate.buckets.iter().map(|bucket| bucket.requests).sum();
        assert_eq!(total, 1);
        assert_eq!(snap.window_requests, 1);
    }

    #[test]
    fn rows_without_started_ms_are_placed_by_when_they_were_written() {
        let row = named(grouped(None, group('c').as_str(), Some(0), 4), "ses-old");
        let snap = agg(&[row], 1);
        let buckets = &snap.rate.buckets;
        assert_eq!(buckets[buckets.len() - 1 - 4].requests, 1);
    }

    #[test]
    fn a_request_that_began_before_the_window_lands_in_its_first_minute() {
        let mut row = named(grouped(None, group('d').as_str(), Some(0), 1), "ses-pre");
        row.started_ms = Some(mins_ago(WINDOW as i64 + 40));
        let snap = agg(&[row], 1);
        assert_eq!(snap.rate.buckets[0].requests, 1);
    }

    #[test]
    fn a_window_with_nothing_in_flight_aggregates_as_it_did() {
        let mut served = named(display_bare(mins_ago(2)), "ses-q");
        served.model = Some("m".to_owned());
        served.input = Some(10);
        served.cache_read = Some(0);
        let rows = [served];
        assert_eq!(agg(&rows, 1), agg_live(&rows, &[]));
        let quiet = agg_live(&rows, &[]);
        let row = session(&quiet, "ses-q");
        assert!(row.in_flight.is_empty());
        assert!(!row.failed);
        assert!(!row.model_unserved);
    }

    #[test]
    fn only_the_sessions_own_conversation_moves_its_message_count() {
        let mut served = named(display_bare(mins_ago(2)), "ses-p");
        served.model = Some("m".to_owned());
        served.req_messages = Some(3);
        let mut child = live("ses-c", 2, InFlightStage::Held);
        child.lineage = SessionLineage::codex_guardian("guardian:ses-p");
        child.req_messages = Some(99);
        let snap = agg_live(&[served.clone()], &[child.clone()]);
        let row = session(&snap, "ses-p");
        assert_eq!(
            row.req_messages,
            Some(3),
            "a child's turn is not the conversation"
        );
        assert_eq!(
            row.in_flight.len(),
            1,
            "but it is in flight under its parent"
        );
        assert_eq!(row.child_roles.len(), 1);

        let mut own = live("ses-p", 1, InFlightStage::Held);
        own.req_messages = Some(5);
        let snap = agg_live(&[served], &[child, own]);
        assert_eq!(session(&snap, "ses-p").req_messages, Some(5));
    }

    #[test]
    fn a_sessionless_failure_does_not_mark_the_unattributed_row() {
        let mut served = display_bare(mins_ago(2));
        served.model = Some("m".to_owned());
        let failed = display_kind_row(mins_ago(1), RowKind::Error);
        let grouped_failure = grouped(
            Some(RowKind::Error),
            "77777777777777777777777777777777",
            Some(0),
            1,
        );
        let snap = agg(&[served, failed, grouped_failure], 3);
        assert!(!session(&snap, NO_SESSION).failed);
        assert_eq!(snap.failed_requests, 1, "still counted as a failure");
    }
}
