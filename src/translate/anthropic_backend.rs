//! Canonical request rendering for Anthropic Messages backend bindings.
//!
//! This is the request-egress half of the backend adapter. It always builds a
//! deterministic wire value from canonical IR, including on a Messages to
//! Messages route. Anthropic and OpenRouter's Messages dialects share the
//! extension replay domain; extensions from unrelated dialects are omitted
//! with content-free losses.

use std::collections::BTreeMap;

use serde_json::{Map, Number, Value, json};

use crate::ir::canonical::{
    CanonBlock, CanonError, CanonErrorKind, CanonEvent, CanonMessage, CanonRole, CanonStopReason,
    CanonSystemPart, CanonTool, CanonToolCall, CanonToolChoice, CanonTurn, CanonicalExtension,
    CanonicalRequest, CanonicalUsage, ProviderBlockPhase, ThinkingSpec, ToolResultContent,
};
use crate::observe::sse::SseEvent;
use crate::routing::DialectId;
use crate::translate::anthropic_frontend::content_blocks_of;
use crate::translate::{
    Rendered, TranslateError, TranslationLoss, TranslationLossReason, TranslationReport,
};

/// Render a canonical request onto one Messages provider dialect.
pub fn render_anthropic(
    canonical: &CanonicalRequest,
    dialect: DialectId,
) -> Result<Rendered<Value>, TranslateError> {
    if !matches!(
        dialect,
        DialectId::AnthropicMessages | DialectId::OpenRouterMessages
    ) {
        return Err(TranslateError::Malformed {
            reason: format!("{dialect} is not an Anthropic Messages dialect"),
        });
    }
    let model = canonical
        .model
        .as_deref()
        .ok_or_else(|| TranslateError::Malformed {
            reason: "canonical request has no model".to_owned(),
        })?;
    if canonical.tool_choice == CanonToolChoice::None {
        return Err(TranslateError::Malformed {
            reason: "tool_choice type \"none\" has no messages equivalent".to_owned(),
        });
    }

    let mut report = TranslationReport::default();
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    body.insert(
        "messages".to_owned(),
        Value::Array(
            canonical
                .messages
                .iter()
                .map(|message| message_value(message, dialect, &mut report))
                .collect(),
        ),
    );
    if !canonical.system.is_empty() {
        body.insert(
            "system".to_owned(),
            Value::Array(
                canonical
                    .system
                    .iter()
                    .filter_map(|part| system_value(part, dialect, &mut report))
                    .collect(),
            ),
        );
    }
    if !canonical.tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            Value::Array(
                canonical
                    .tools
                    .iter()
                    .map(|tool| tool_value(tool, dialect, &mut report))
                    .collect(),
            ),
        );
    }
    if canonical.tool_choice != CanonToolChoice::Auto {
        body.insert(
            "tool_choice".to_owned(),
            tool_choice_value(&canonical.tool_choice),
        );
    }
    if let Some(max_tokens) = canonical.sampling.max_tokens {
        body.insert("max_tokens".to_owned(), json!(max_tokens));
    }
    insert_f64(&mut body, "temperature", canonical.sampling.temperature)?;
    insert_f64(&mut body, "top_p", canonical.sampling.top_p)?;
    if let Some(stops) = &canonical.sampling.stop_sequences {
        body.insert("stop_sequences".to_owned(), json!(stops));
    }
    if let Some(thinking) = &canonical.thinking {
        match thinking {
            ThinkingSpec::BudgetTokens(budget_tokens) => {
                body.insert(
                    "thinking".to_owned(),
                    json!({"type": "enabled", "budget_tokens": budget_tokens}),
                );
            }
            ThinkingSpec::Adaptive { effort } => {
                body.insert("thinking".to_owned(), json!({"type": "adaptive"}));
                if let Some(effort) = effort {
                    body.insert("output_config".to_owned(), json!({"effort": effort}));
                }
            }
            ThinkingSpec::Disabled => {
                body.insert("thinking".to_owned(), json!({"type": "disabled"}));
            }
            ThinkingSpec::BetweenTools => {
                body.insert("thinking".to_owned(), json!({"type": "between_tools"}));
            }
            ThinkingSpec::Effort(_) => report.push(TranslationLoss::new(
                "thinking.effort",
                TranslationLossReason::NotRepresentable,
                1,
            )),
        }
    }
    if let Some(stream) = canonical.stream {
        body.insert("stream".to_owned(), Value::Bool(stream));
    }
    replay_extensions(&mut body, &canonical.extensions, dialect, &mut report);

    Ok(Rendered {
        value: Value::Object(body),
        report,
    })
}

fn insert_f64(
    body: &mut Map<String, Value>,
    field: &str,
    value: Option<f64>,
) -> Result<(), TranslateError> {
    let Some(value) = value else {
        return Ok(());
    };
    let number = Number::from_f64(value).ok_or_else(|| TranslateError::Malformed {
        reason: format!("canonical {field} is not finite"),
    })?;
    body.insert(field.to_owned(), Value::Number(number));
    Ok(())
}

fn message_value(
    message: &CanonMessage,
    dialect: DialectId,
    report: &mut TranslationReport,
) -> Value {
    let role = match message.role {
        CanonRole::User => "user",
        CanonRole::Assistant => "assistant",
        CanonRole::System => "system",
        CanonRole::Developer => "system",
    };
    if message.role == CanonRole::Developer {
        report.push(TranslationLoss::new(
            "messages[].role.developer",
            TranslationLossReason::NotRepresentable,
            1,
        ));
    }
    let mut value = json!({
        "role": role,
        "content": message
            .blocks
            .iter()
            .filter_map(|block| block_value(block, dialect, report))
            .collect::<Vec<_>>(),
    });
    replay_extensions(
        value
            .as_object_mut()
            .expect("a rendered message is an object"),
        &message.extensions,
        dialect,
        report,
    );
    value
}

fn block_value(
    block: &CanonBlock,
    dialect: DialectId,
    report: &mut TranslationReport,
) -> Option<Value> {
    if let CanonBlock::Annotated {
        block,
        is_error,
        extensions,
    } = block
    {
        let Some(mut value) = block_value(block, dialect, report) else {
            if is_error.is_some() {
                report.push(TranslationLoss::new(
                    "messages[].blocks[].tool_result.is_error",
                    TranslationLossReason::NotRepresentable,
                    1,
                ));
            }
            for extension in extensions {
                report.push(TranslationLoss::new(
                    extension.wire_path(),
                    if can_replay(extension.source(), dialect) {
                        TranslationLossReason::NotRepresentable
                    } else {
                        TranslationLossReason::IncompatibleExtensionDialect
                    },
                    1,
                ));
            }
            return None;
        };
        let object = value
            .as_object_mut()
            .expect("a canonical block renders as an object");
        if let Some(is_error) = is_error {
            object.insert("is_error".to_owned(), Value::Bool(*is_error));
        }
        replay_extensions(object, extensions, dialect, report);
        return Some(value);
    }

    Some(match block {
        CanonBlock::Opaque(extension) if can_replay(extension.source(), dialect) => {
            extension.value().clone()
        }
        CanonBlock::Opaque(extension) => {
            report_incompatible(extension, report);
            return None;
        }
        CanonBlock::Text(text) => json!({"type": "text", "text": text}),
        CanonBlock::Image { url } => json!({"type": "image", "source": image_source(url)}),
        CanonBlock::Document { .. } => block.wire_value(),
        CanonBlock::ToolUse { id, name, input } => {
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        CanonBlock::ToolResult {
            tool_use_id,
            content,
        } => json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": tool_result_value(content, dialect, report),
        }),
        CanonBlock::Thinking {
            text,
            signature: Some(signature),
        } => json!({"type": "thinking", "thinking": text, "signature": signature}),
        CanonBlock::Thinking {
            signature: None, ..
        } => {
            report.push(TranslationLoss::new(
                "messages[].blocks[].thinking.signature",
                TranslationLossReason::NotRepresentable,
                1,
            ));
            return None;
        }
        CanonBlock::RedactedThinking { data, .. } => {
            json!({"type": "redacted_thinking", "data": data})
        }
        CanonBlock::Annotated { .. } => unreachable!("annotations handled above"),
    })
}

/// An image URL → the Messages `source` object. The canonical form
/// of a base64 source is its `data:` URL; sent back as a `url` source
/// the API tries to fetch it and answers 400 "Unable to download the
/// file", so a `data:` URL goes out as the base64 source it came from.
fn image_source(url: &str) -> Value {
    if let Some((media_type, data)) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    {
        json!({"type": "base64", "media_type": media_type, "data": data})
    } else {
        json!({"type": "url", "url": url})
    }
}

fn tool_result_value(
    content: &ToolResultContent,
    dialect: DialectId,
    report: &mut TranslationReport,
) -> Value {
    match content {
        ToolResultContent::String(text) => Value::String(text.clone()),
        ToolResultContent::Blocks(blocks) => Value::Array(
            blocks
                .iter()
                .filter_map(|block| block_value(block, dialect, report))
                .collect(),
        ),
    }
}

fn system_value(
    part: &CanonSystemPart,
    dialect: DialectId,
    report: &mut TranslationReport,
) -> Option<Value> {
    match part {
        CanonSystemPart::Text { text, extensions } => {
            let mut object = Map::new();
            object.insert("type".to_owned(), Value::String("text".to_owned()));
            object.insert("text".to_owned(), Value::String(text.clone()));
            replay_extensions(&mut object, extensions, dialect, report);
            Some(Value::Object(object))
        }
        CanonSystemPart::Opaque(extension) if can_replay(extension.source(), dialect) => {
            Some(extension.value().clone())
        }
        CanonSystemPart::Opaque(extension) => {
            report_incompatible(extension, report);
            None
        }
    }
}

fn tool_value(tool: &CanonTool, dialect: DialectId, report: &mut TranslationReport) -> Value {
    let mut object = Map::new();
    object.insert("name".to_owned(), Value::String(tool.name.clone()));
    object.insert(
        "description".to_owned(),
        Value::String(tool.description.clone()),
    );
    object.insert("input_schema".to_owned(), tool.parameters.clone());
    replay_extensions(&mut object, &tool.extensions, dialect, report);
    Value::Object(object)
}

fn tool_choice_value(choice: &CanonToolChoice) -> Value {
    match choice {
        CanonToolChoice::Auto => json!({"type": "auto"}),
        CanonToolChoice::Any => json!({"type": "any"}),
        CanonToolChoice::None => unreachable!("rejected before rendering"),
        CanonToolChoice::Tool { name } => {
            let mut object = Map::new();
            object.insert("type".to_owned(), Value::String("tool".to_owned()));
            if let Some(name) = name {
                object.insert("name".to_owned(), Value::String(name.clone()));
            }
            Value::Object(object)
        }
        CanonToolChoice::Other { kind } => json!({"type": kind}),
    }
}

fn replay_extensions(
    object: &mut Map<String, Value>,
    extensions: &[CanonicalExtension],
    dialect: DialectId,
    report: &mut TranslationReport,
) {
    for extension in extensions {
        if can_replay(extension.source(), dialect)
            && let Some(name) = extension.wire_name()
        {
            object.insert(name.to_owned(), extension.value().clone());
            continue;
        }
        report_incompatible(extension, report);
    }
}

pub(crate) fn can_replay(source: DialectId, target: DialectId) -> bool {
    source.shares_replay_domain(target)
}

fn report_incompatible(extension: &CanonicalExtension, report: &mut TranslationReport) {
    report.push(TranslationLoss::new(
        extension.wire_path(),
        TranslationLossReason::IncompatibleExtensionDialect,
        1,
    ));
}

// ── server safeguards ───────────────────────────────────────────────
//
// The one place that knows the provider's spellings (spec: WSAFE). Recognition
// only associates a request or a response with the capability: nothing here
// reads, checks or rewrites what the field or a result holds.

/// The request body field by which a client asks for server safeguards.
const SAFEGUARDS_FIELD: &str = "safeguards";

/// The response member carrying the provider's verdicts.
const SAFEGUARD_RESULTS_FIELD: &str = "safeguard_results";

/// An `anthropic-beta` value announces the field by this prefix; the date
/// after it is the provider's to change.
const SAFEGUARDS_BETA_PREFIX: &str = "dangerous-tool-use-";

/// Whether the request asks for server safeguards: its body carries the field.
/// A beta value arriving without the field is not an ask.
pub fn asks_server_safeguards(request: &CanonicalRequest) -> bool {
    request.extensions.iter().any(|extension| {
        extension.wire_name() == Some(SAFEGUARDS_FIELD)
            && extension
                .source()
                .shares_replay_domain(DialectId::AnthropicMessages)
    })
}

/// Remove the field from a request, for a binding that does not receive the
/// pair. The caller removes the announcing beta value with it.
pub fn withhold_server_safeguards(request: &mut CanonicalRequest) -> bool {
    let before = request.extensions.len();
    request
        .extensions
        .retain(|extension| extension.wire_name() != Some(SAFEGUARDS_FIELD));
    request.extensions.len() != before
}

/// Whether one comma-separated `anthropic-beta` value announces the field.
pub fn is_safeguards_beta(value: &str) -> bool {
    value.trim().starts_with(SAFEGUARDS_BETA_PREFIX)
}

/// Whether an upstream's refusal message names the field or the beta value
/// announcing it.
pub fn is_safeguards_refusal(message: &str) -> bool {
    message.contains(SAFEGUARDS_FIELD) || message.contains(SAFEGUARDS_BETA_PREFIX)
}

/// Whether a wire value, however deep, carries the provider's verdicts: a
/// member of that name, or an object of that type. A boolean only.
pub fn mentions_safeguard_results(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.contains_key(SAFEGUARD_RESULTS_FIELD)
                || object.get("type").and_then(Value::as_str) == Some(SAFEGUARD_RESULTS_FIELD)
                || object.values().any(mentions_safeguard_results)
        }
        Value::Array(items) => items.iter().any(mentions_safeguard_results),
        _ => false,
    }
}

// ── response interpretation ─────────────────────────────────────────

/// What the interpreter hands the canonical form as MODELLED, per wire
/// object. Anything else on those objects is a provider extension and crosses
/// the boundary opaquely ([`CanonEvent::ProviderFields`],
/// [`CanonTurn::output_extensions`]). Usage is modelled whole.
mod modelled {
    pub const MESSAGE_START: &[&str] = &["type", "message"];
    pub const MESSAGE: &[&str] = &[
        "id",
        "type",
        "role",
        "model",
        "content",
        "usage",
        "provider",
        "stop_reason",
        "stop_sequence",
    ];
    pub const BLOCK_START: &[&str] = &["type", "index", "content_block"];
    pub const BLOCK_DELTA: &[&str] = &["type", "index", "delta"];
    pub const BLOCK_STOP: &[&str] = &["type", "index"];
    pub const MESSAGE_DELTA: &[&str] = &["type", "delta", "usage", "provider"];
    pub const MESSAGE_DELTA_DELTA: &[&str] = &["stop_reason", "stop_sequence"];
}

/// The members of `object` outside `modelled`, as an object, when there are
/// any.
fn residue(object: &Value, modelled: &[&str]) -> Option<Value> {
    let fields: Map<String, Value> = object
        .as_object()?
        .iter()
        .filter(|(field, _)| !modelled.contains(&field.as_str()))
        .map(|(field, value)| (field.clone(), value.clone()))
        .collect();
    (!fields.is_empty()).then_some(Value::Object(fields))
}

/// Stateful interpretation of one Anthropic Messages SSE turn.
///
/// Everything the canonical does not model is retained, in arrival order, for
/// a frontend of the same replay domain: unmodelled fields ahead of the event
/// they sit on, unknown content blocks and unknown deltas as whole events at
/// their provider index, unknown event kinds as they arrive. A wire event
/// between `message_delta` and `message_stop` follows the turn's end, which a
/// renderer has already closed, so only the fields modelled there survive.
#[derive(Debug, Clone)]
pub struct AnthropicResponseStream {
    dialect: DialectId,
    blocks: BTreeMap<u64, IncomingBlock>,
    start_usage: Option<Map<String, Value>>,
    serving_provider: Option<String>,
    results_seen: bool,
}

impl Default for AnthropicResponseStream {
    fn default() -> Self {
        AnthropicResponseStream::new()
    }
}

#[derive(Debug, Clone)]
enum IncomingBlock {
    Text,
    Thinking,
    Redacted,
    ToolUse {
        id: String,
        name: String,
        initial_input: Value,
        arguments: String,
    },
    /// A block of a kind the canonical does not model: every event of it
    /// replays whole.
    Opaque,
}

impl IncomingBlock {
    fn is_reasoning(&self) -> bool {
        matches!(self, IncomingBlock::Thinking | IncomingBlock::Redacted)
    }
}

impl AnthropicResponseStream {
    pub fn new() -> AnthropicResponseStream {
        AnthropicResponseStream::for_dialect(DialectId::AnthropicMessages)
    }

    /// An interpreter tagging what it retains with `dialect`, one of the
    /// Messages dialects.
    pub fn for_dialect(dialect: DialectId) -> AnthropicResponseStream {
        AnthropicResponseStream {
            dialect,
            blocks: BTreeMap::new(),
            start_usage: None,
            serving_provider: None,
            results_seen: false,
        }
    }

    /// Whether any event so far carried server safeguards results.
    pub fn results_seen(&self) -> bool {
        self.results_seen
    }

    /// Interpret one already-split SSE event. Invalid JSON and unknown event
    /// shapes stay quiet; response observation must never break the stream.
    pub fn feed_sse(&mut self, event: &SseEvent) -> Vec<CanonEvent> {
        serde_json::from_str::<Value>(&event.data())
            .ok()
            .map(|value| self.feed(&value))
            .unwrap_or_default()
    }

    /// Interpret one Anthropic event data object.
    pub fn feed(&mut self, event: &Value) -> Vec<CanonEvent> {
        self.results_seen |= mentions_safeguard_results(event);
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => self.message_start(event),
            Some("content_block_start") => self.block_start(event),
            Some("content_block_delta") => self.block_delta(event),
            Some("content_block_stop") => self.block_stop(event),
            Some("message_delta") => self.message_delta(event),
            Some("error") => vec![CanonEvent::TurnFailed {
                error: canonical_error(event.get("error").unwrap_or(event)),
            }],
            Some("message_stop") | Some("ping") | None => Vec::new(),
            Some(kind) => vec![CanonEvent::ProviderEvent(CanonicalExtension::new(
                self.dialect,
                format!("$.events.{kind}"),
                event.clone(),
            ))],
        }
    }

    /// The unmodelled fields of one object of `event`, ahead of the events
    /// it produces. `within` names the object by its key, or is empty for the
    /// event itself.
    fn fields(
        &self,
        out: &mut Vec<CanonEvent>,
        event_kind: &str,
        within: &str,
        object: Option<&Value>,
        modelled: &[&str],
        reasoning: bool,
    ) {
        let Some(value) = object.and_then(|object| residue(object, modelled)) else {
            return;
        };
        let path = if within.is_empty() {
            format!("$.{event_kind}")
        } else {
            format!("$.{event_kind}.{within}")
        };
        out.push(CanonEvent::ProviderFields {
            extension: CanonicalExtension::new(self.dialect, path, value),
            reasoning,
        });
    }

    fn block_event(&self, index: u64, phase: ProviderBlockPhase, event: &Value) -> Vec<CanonEvent> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("event");
        vec![CanonEvent::ProviderBlockEvent {
            index,
            phase,
            extension: CanonicalExtension::new(self.dialect, format!("$.{kind}"), event.clone()),
        }]
    }

    fn message_start(&mut self, event: &Value) -> Vec<CanonEvent> {
        let Some(message) = event.get("message") else {
            return Vec::new();
        };
        self.start_usage = message.get("usage").and_then(Value::as_object).cloned();
        self.serving_provider = message
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut out = Vec::new();
        self.fields(
            &mut out,
            "message_start",
            "",
            Some(event),
            modelled::MESSAGE_START,
            false,
        );
        self.fields(
            &mut out,
            "message_start",
            "message",
            Some(message),
            modelled::MESSAGE,
            false,
        );
        out.push(CanonEvent::TurnStarted {
            turn_id: message.get("id").and_then(Value::as_str).map(str::to_owned),
        });
        out
    }

    fn block_start(&mut self, event: &Value) -> Vec<CanonEvent> {
        let Some(index) = event.get("index").and_then(Value::as_u64) else {
            return Vec::new();
        };
        let Some(block) = event.get("content_block") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let (incoming, block_fields): (IncomingBlock, Option<&[&str]>) =
            match block.get("type").and_then(Value::as_str) {
                Some("text") => (IncomingBlock::Text, Some(&["type", "text"])),
                Some("thinking") => (
                    IncomingBlock::Thinking,
                    Some(&["type", "thinking", "signature"]),
                ),
                Some("redacted_thinking") => (IncomingBlock::Redacted, Some(&["type", "data"])),
                Some("tool_use") => match (
                    block.get("id").and_then(Value::as_str),
                    block.get("name").and_then(Value::as_str),
                ) {
                    (Some(id), Some(name)) => (
                        IncomingBlock::ToolUse {
                            id: id.to_owned(),
                            name: name.to_owned(),
                            initial_input: block.get("input").cloned().unwrap_or_else(|| json!({})),
                            arguments: String::new(),
                        },
                        Some(&["type", "id", "name", "input"]),
                    ),
                    _ => (IncomingBlock::Opaque, None),
                },
                _ => (IncomingBlock::Opaque, None),
            };
        let Some(block_fields) = block_fields else {
            self.blocks.insert(index, IncomingBlock::Opaque);
            return self.block_event(index, ProviderBlockPhase::Start, event);
        };
        let reasoning = incoming.is_reasoning();
        self.fields(
            &mut out,
            "content_block_start",
            "",
            Some(event),
            modelled::BLOCK_START,
            reasoning,
        );
        self.fields(
            &mut out,
            "content_block_start",
            "content_block",
            Some(block),
            block_fields,
            reasoning,
        );
        match &incoming {
            IncomingBlock::Text => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(CanonEvent::TextDelta {
                        delta: text.to_owned(),
                    });
                }
            }
            IncomingBlock::Thinking => {
                if let Some(thinking) = block.get("thinking").and_then(Value::as_str)
                    && !thinking.is_empty()
                {
                    out.push(CanonEvent::ThinkingDelta {
                        part: index,
                        delta: thinking.to_owned(),
                    });
                }
            }
            IncomingBlock::Redacted => {
                if let Some(data) = block.get("data").and_then(Value::as_str) {
                    out.push(CanonEvent::RedactedThinking {
                        data: data.to_owned(),
                        provider_id: None,
                    });
                }
            }
            IncomingBlock::ToolUse { .. } | IncomingBlock::Opaque => {}
        }
        self.blocks.insert(index, incoming);
        out
    }

    fn block_delta(&mut self, event: &Value) -> Vec<CanonEvent> {
        let Some(index) = event.get("index").and_then(Value::as_u64) else {
            return Vec::new();
        };
        let Some(delta) = event.get("delta") else {
            return Vec::new();
        };
        let Some(block) = self.blocks.get_mut(&index) else {
            // A delta for a block that never started has nothing to attach to.
            return Vec::new();
        };
        if matches!(block, IncomingBlock::Opaque) {
            return self.block_event(index, ProviderBlockPhase::Delta, event);
        }
        let reasoning = block.is_reasoning();
        let delta_fields: &[&str] = match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => &["type", "text"],
            Some("thinking_delta") => &["type", "thinking"],
            Some("signature_delta") => &["type", "signature"],
            Some("input_json_delta") => &["type", "partial_json"],
            _ => return self.block_event(index, ProviderBlockPhase::Delta, event),
        };
        let mut out = Vec::new();
        self.fields(
            &mut out,
            "content_block_delta",
            "",
            Some(event),
            modelled::BLOCK_DELTA,
            reasoning,
        );
        self.fields(
            &mut out,
            "content_block_delta",
            "delta",
            Some(delta),
            delta_fields,
            reasoning,
        );
        match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => {
                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                    out.push(CanonEvent::TextDelta {
                        delta: text.to_owned(),
                    });
                }
            }
            Some("thinking_delta") => {
                if let Some(thinking) = delta.get("thinking").and_then(Value::as_str) {
                    out.push(CanonEvent::ThinkingDelta {
                        part: index,
                        delta: thinking.to_owned(),
                    });
                }
            }
            Some("signature_delta") => {
                if let Some(signature) = delta.get("signature").and_then(Value::as_str) {
                    out.push(CanonEvent::ThinkingSignature {
                        part: index,
                        signature: signature.to_owned(),
                    });
                }
            }
            _ => {
                if let Some(IncomingBlock::ToolUse { arguments, .. }) = self.blocks.get_mut(&index)
                    && let Some(fragment) = delta.get("partial_json").and_then(Value::as_str)
                {
                    arguments.push_str(fragment);
                }
            }
        }
        out
    }

    fn block_stop(&mut self, event: &Value) -> Vec<CanonEvent> {
        let Some(index) = event.get("index").and_then(Value::as_u64) else {
            return Vec::new();
        };
        let Some(block) = self.blocks.remove(&index) else {
            return Vec::new();
        };
        if matches!(block, IncomingBlock::Opaque) {
            return self.block_event(index, ProviderBlockPhase::Stop, event);
        }
        let mut out = Vec::new();
        // A redacted block renders whole at its start, leaving no stop for
        // these fields to ride.
        if !matches!(block, IncomingBlock::Redacted) {
            self.fields(
                &mut out,
                "content_block_stop",
                "",
                Some(event),
                modelled::BLOCK_STOP,
                block.is_reasoning(),
            );
        }
        match block {
            IncomingBlock::Text => out.push(CanonEvent::TextEnded),
            IncomingBlock::Thinking => out.push(CanonEvent::ThinkingEnded),
            IncomingBlock::ToolUse {
                id,
                name,
                initial_input,
                arguments,
            } => out.push(CanonEvent::ToolCall(CanonToolCall {
                id,
                name,
                arguments: if arguments.is_empty() {
                    serde_json::to_string(&initial_input)
                        .expect("a parsed tool input always serialises")
                } else {
                    arguments
                },
            })),
            IncomingBlock::Redacted | IncomingBlock::Opaque => {}
        }
        out
    }

    fn message_delta(&mut self, event: &Value) -> Vec<CanonEvent> {
        let reason = event
            .get("delta")
            .and_then(|delta| delta.get("stop_reason"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let usage = merged_usage(
            self.start_usage.as_ref(),
            event.get("usage"),
            self.serving_provider.as_deref(),
        );
        let mut out = Vec::new();
        self.fields(
            &mut out,
            "message_delta",
            "",
            Some(event),
            modelled::MESSAGE_DELTA,
            false,
        );
        self.fields(
            &mut out,
            "message_delta",
            "delta",
            event.get("delta"),
            modelled::MESSAGE_DELTA_DELTA,
            false,
        );
        out.push(CanonEvent::TurnEnded {
            stop_reason: stop_reason(reason),
            usage,
        });
        out
    }
}

fn stop_reason(reason: &str) -> CanonStopReason {
    match reason {
        "end_turn" => CanonStopReason::EndTurn,
        "stop_sequence" => CanonStopReason::StopSequence,
        "pause_turn" => CanonStopReason::PauseTurn,
        "tool_use" => CanonStopReason::ToolUse,
        "max_tokens" => CanonStopReason::MaxTokens,
        "model_context_window_exceeded" => CanonStopReason::ContextWindowExceeded,
        "refusal" => CanonStopReason::Refusal,
        other => CanonStopReason::Incomplete(other.to_owned()),
    }
}

fn merged_usage(
    start: Option<&Map<String, Value>>,
    final_usage: Option<&Value>,
    serving_provider: Option<&str>,
) -> Option<CanonicalUsage> {
    let mut merged = start.cloned().unwrap_or_default();
    if let Some(final_usage) = final_usage.and_then(Value::as_object) {
        for (field, value) in final_usage {
            merged.insert(field.clone(), value.clone());
        }
    }
    if merged.is_empty() {
        return None;
    }
    let raw = Value::Object(merged.clone());
    Some(CanonicalUsage {
        input: u64_field(&merged, "input_tokens"),
        cache_read: u64_field(&merged, "cache_read_input_tokens"),
        cache_write: u64_field(&merged, "cache_creation_input_tokens"),
        output: u64_field(&merged, "output_tokens"),
        reasoning: merged
            .get("output_tokens_details")
            .and_then(|details| details.get("thinking_tokens"))
            .and_then(Value::as_u64),
        serving_provider: serving_provider.map(str::to_owned),
        raw,
    })
}

fn u64_field(object: &Map<String, Value>, field: &str) -> Option<u64> {
    object.get(field).and_then(Value::as_u64)
}

fn canonical_error(error: &Value) -> CanonError {
    let kind = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    CanonError {
        kind: match kind {
            "rate_limit_error" => CanonErrorKind::RateLimit,
            "invalid_request_error" => CanonErrorKind::InvalidRequest,
            "authentication_error" => CanonErrorKind::Authentication,
            "permission_error" => CanonErrorKind::Permission,
            "not_found_error" => CanonErrorKind::NotFound,
            "request_too_large" => CanonErrorKind::TooLarge,
            "overloaded_error" => CanonErrorKind::Overloaded,
            _ => CanonErrorKind::Api,
        },
        message: error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(kind)
            .to_owned(),
        resets_at: error.get("retry_after").and_then(Value::as_i64),
    }
}

/// The response content block kinds the canonical models; any other kind is
/// carried whole as [`CanonBlock::Opaque`].
const MODELLED_RESPONSE_BLOCKS: &[&str] = &["text", "thinking", "redacted_thinking", "tool_use"];

/// The top-level members of a complete response the canonical models.
const MODELLED_RESPONSE_FIELDS: &[&str] = &[
    "id",
    "type",
    "role",
    "model",
    "content",
    "stop_reason",
    "stop_sequence",
    "usage",
    "provider",
];

/// Interpret one complete non-streaming Anthropic Messages response.
pub fn canonical_turn_from_anthropic(body: &Value) -> Result<CanonTurn, TranslateError> {
    canonical_turn_from_messages(body, DialectId::AnthropicMessages)
}

/// Interpret one complete non-streaming Messages response of `dialect`,
/// tagging what the canonical does not model with it.
pub fn canonical_turn_from_messages(
    body: &Value,
    dialect: DialectId,
) -> Result<CanonTurn, TranslateError> {
    if body.get("type").and_then(Value::as_str) == Some("error") {
        let error = body
            .get("error")
            .filter(|error| {
                error
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| !kind.is_empty())
            })
            .ok_or_else(|| TranslateError::Malformed {
                reason: "anthropic error response has no typed error object".to_owned(),
            })?;
        return Ok(CanonTurn {
            turn_id: None,
            stop_reason: CanonStopReason::EndTurn,
            usage: None,
            error: Some(canonical_error(error)),
            tool_calls: Vec::new(),
            output_extensions: Vec::new(),
            blocks: None,
            text: String::new(),
            thinking: BTreeMap::new(),
        });
    }

    let content = body
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| TranslateError::Malformed {
            reason: "anthropic response content is missing or not an array".to_owned(),
        })?;
    let mut blocks = Vec::with_capacity(content.len());
    for block in content {
        let modelled = block
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| MODELLED_RESPONSE_BLOCKS.contains(&kind));
        if modelled {
            blocks.extend(content_blocks_of(
                CanonRole::Assistant,
                std::slice::from_ref(block),
                0,
            )?);
        } else if block.is_object() {
            blocks.push(CanonBlock::Opaque(CanonicalExtension::new(
                dialect,
                "$.content[]",
                block.clone(),
            )));
        } else {
            return Err(TranslateError::Malformed {
                reason: "anthropic response content block is not an object".to_owned(),
            });
        }
    }
    let mut text = String::new();
    let mut thinking = BTreeMap::new();
    let mut tool_calls = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        match block.semantic() {
            CanonBlock::Text(part) => text.push_str(part),
            CanonBlock::Thinking { text, .. } => {
                thinking.insert(index as u64, text.clone());
            }
            CanonBlock::ToolUse { id, name, input } => tool_calls.push(CanonToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: serde_json::to_string(input)
                    .expect("a parsed tool input always serialises"),
            }),
            CanonBlock::Image { .. }
            | CanonBlock::Document { .. }
            | CanonBlock::ToolResult { .. }
            | CanonBlock::RedactedThinking { .. }
            | CanonBlock::Opaque(_) => {}
            CanonBlock::Annotated { .. } => unreachable!("semantic() removes annotations"),
        }
    }

    let output_extensions = body
        .as_object()
        .into_iter()
        .flat_map(|object| object.iter())
        .filter(|(field, _)| !MODELLED_RESPONSE_FIELDS.contains(&field.as_str()))
        .map(|(field, value)| {
            CanonicalExtension::node_field(dialect, format!("$.{field}"), field, value.clone())
        })
        .collect();

    Ok(CanonTurn {
        turn_id: body.get("id").and_then(Value::as_str).map(str::to_owned),
        stop_reason: body
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(stop_reason)
            .unwrap_or(CanonStopReason::EndTurn),
        usage: merged_usage(
            None,
            body.get("usage"),
            body.get("provider").and_then(Value::as_str),
        ),
        error: None,
        tool_calls,
        output_extensions,
        blocks: Some(blocks),
        text,
        thinking,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        AnthropicResponseStream, canonical_turn_from_anthropic, render_anthropic, stop_reason,
    };
    use crate::ir::canonical::{
        CanonBlock, CanonEvent, CanonMessage, CanonRole, CanonStopReason, CanonicalExtension,
    };
    use crate::observe::sse::SseSplitter;
    use crate::routing::DialectId;
    use crate::translate::anthropic_frontend::anthropic_from_canonical;
    use crate::translate::anthropic_frontend::from_anthropic;
    use crate::translate::{TranslateError, TranslationLoss, TranslationLossReason};
    use serde_json::json;

    fn fixture_events(source: &str) -> Vec<CanonEvent> {
        let mut splitter = SseSplitter::new();
        let mut stream = AnthropicResponseStream::new();
        let mut events: Vec<_> = splitter
            .feed(source.as_bytes())
            .into_iter()
            .flat_map(|event| stream.feed_sse(&event))
            .collect();
        if let Some(event) = splitter.finish() {
            events.extend(stream.feed_sse(&event));
        }
        events
    }

    #[test]
    fn a_base64_image_round_trips_as_a_base64_source_not_a_url_source() {
        let image = json!({"type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "aVBONyU="}});
        let url = json!({"type": "image",
            "source": {"type": "url", "url": "https://x.test/i.png"}});
        let body = json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [image.clone(), url.clone()]}],
        });
        let canonical = from_anthropic(&body).expect("parses");
        let rendered = render_anthropic(&canonical, DialectId::AnthropicMessages)
            .expect("renders")
            .value;
        assert_eq!(rendered["messages"][0]["content"], json!([image, url]));
    }

    /// A tool's image result goes out as a typed image block, never as
    /// the JSON of its block array in a string: the model reads a
    /// string's base64 as text, at about a token per byte. The source
    /// keys arrive in the client's order and leave in ours.
    #[test]
    fn a_tool_result_image_goes_out_typed() {
        let body = json!({
            "model": "m",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": "t1",
                "content": [
                    {"type": "text", "text": "the screenshot",
                     "cache_control": {"type": "ephemeral"}},
                    {"type": "image", "source": {"type": "base64",
                        "data": "aVBONyU=", "media_type": "image/png"}},
                ],
            }]}],
        });
        let canonical = from_anthropic(&body).expect("parses");
        let rendered = render_anthropic(&canonical, DialectId::AnthropicMessages)
            .expect("renders")
            .value;
        assert_eq!(
            rendered["messages"][0]["content"][0]["content"],
            json!([
                {"type": "text", "text": "the screenshot",
                 "cache_control": {"type": "ephemeral"}},
                {"type": "image", "source": {"type": "base64",
                    "media_type": "image/png", "data": "aVBONyU="}},
            ])
        );
    }

    #[test]
    fn the_tool_use_fixture_interprets_complete_arguments_and_usage() {
        let events = fixture_events(include_str!(
            "../../tests/fixtures/anthropic_sse/02_tool_use.sse"
        ));
        assert_eq!(events.len(), 5, "message_stop is quiet");
        assert!(matches!(
            &events[0],
            CanonEvent::TurnStarted { turn_id: Some(id) } if id == "msg_02T9kQ"
        ));
        assert!(matches!(
            &events[1],
            CanonEvent::TextDelta { delta } if delta == "Checking the weather."
        ));
        assert_eq!(events[2], CanonEvent::TextEnded);
        assert!(matches!(
            &events[3],
            CanonEvent::ToolCall(call)
                if call.id == "toolu_02Wx"
                    && call.name == "get_weather"
                    && call.arguments == r#"{"city":"Wellington","units":"celsius"}"#
        ));
        let CanonEvent::TurnEnded { stop_reason, usage } = &events[4] else {
            panic!("fifth event is the turn end: {:?}", events[4]);
        };
        assert_eq!(stop_reason, &CanonStopReason::ToolUse);
        let usage = usage.as_ref().expect("usage merges start and final");
        assert_eq!(usage.input, Some(4));
        assert_eq!(usage.output, Some(65));
        assert_eq!(usage.reasoning, Some(22));
        assert_eq!(usage.raw["service_tier"], json!("standard"));
    }

    #[test]
    fn openrouter_stream_usage_keeps_billing_and_serving_provider() {
        let events = fixture_events(
            r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","provider":"Example Compute","usage":{"input_tokens":7}}}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3,"cost":0.0007,"cost_details":{"upstream":0.0006}}}

event: message_stop
data: {"type":"message_stop"}

"#,
        );
        let Some(CanonEvent::TurnEnded {
            usage: Some(usage), ..
        }) = events.last()
        else {
            panic!("stream ends with canonical usage: {events:?}");
        };
        assert_eq!(usage.serving_provider.as_deref(), Some("Example Compute"));
        assert_eq!(usage.raw["cost"], json!(0.0007));
        assert_eq!(usage.raw["cost_details"]["upstream"], json!(0.0006));
    }

    #[test]
    fn signed_and_redacted_reasoning_interpret_without_exposing_payloads() {
        let mut stream = AnthropicResponseStream::new();
        let values = [
            json!({"type": "content_block_start", "index": 3,
                   "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 3,
                   "delta": {"type": "thinking_delta", "thinking": "reason"}}),
            json!({"type": "content_block_delta", "index": 3,
                   "delta": {"type": "signature_delta", "signature": "signature"}}),
            json!({"type": "content_block_stop", "index": 3}),
            json!({"type": "content_block_start", "index": 4,
                   "content_block": {"type": "redacted_thinking", "data": "encrypted"}}),
            json!({"type": "content_block_stop", "index": 4}),
        ];
        let events: Vec<_> = values.iter().flat_map(|value| stream.feed(value)).collect();
        assert_eq!(
            events,
            vec![
                CanonEvent::ThinkingDelta {
                    part: 3,
                    delta: "reason".to_owned(),
                },
                CanonEvent::ThinkingSignature {
                    part: 3,
                    signature: "signature".to_owned(),
                },
                CanonEvent::ThinkingEnded,
                CanonEvent::RedactedThinking {
                    data: "encrypted".to_owned(),
                    provider_id: None,
                },
            ]
        );
    }

    #[test]
    fn terminal_anthropic_errors_map_to_the_canonical_taxonomy() {
        let events = fixture_events(include_str!(
            "../../tests/fixtures/anthropic_sse/06_error_event.sse"
        ));
        assert!(matches!(
            events.last(),
            Some(CanonEvent::TurnFailed { error })
                if error.kind == crate::ir::canonical::CanonErrorKind::Overloaded
                    && error.message == "Overloaded"
        ));
    }

    #[test]
    fn every_anthropic_stop_reason_keeps_its_distinction() {
        assert_eq!(stop_reason("end_turn"), CanonStopReason::EndTurn);
        assert_eq!(stop_reason("tool_use"), CanonStopReason::ToolUse);
        assert_eq!(stop_reason("max_tokens"), CanonStopReason::MaxTokens);
        assert_eq!(stop_reason("stop_sequence"), CanonStopReason::StopSequence);
        assert_eq!(stop_reason("pause_turn"), CanonStopReason::PauseTurn);
        assert_eq!(stop_reason("refusal"), CanonStopReason::Refusal);
        assert_eq!(
            stop_reason("model_context_window_exceeded"),
            CanonStopReason::ContextWindowExceeded
        );
        assert_eq!(
            stop_reason("future_reason"),
            CanonStopReason::Incomplete("future_reason".to_owned())
        );
    }

    #[test]
    fn complete_messages_keep_order_signatures_redaction_and_metadata() {
        let body = json!({
            "id": "msg_complete",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5",
            "content": [
                {"type": "thinking", "thinking": "reason", "signature": "signature"},
                {"type": "redacted_thinking", "data": "encrypted"},
                {"type": "text", "text": "Answer", "cache_control": {"type": "ephemeral"}},
                {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "x"}}
            ],
            "stop_reason": "pause_turn",
            "stop_sequence": null,
            "provider": "Example Compute",
            "usage": {"input_tokens": 7, "output_tokens": 9, "cost": 0.0007,
                      "cost_details": {"upstream": 0.0006},
                      "output_tokens_details": {"thinking_tokens": 3}}
        });
        let turn = canonical_turn_from_anthropic(&body).expect("interprets");
        assert_eq!(turn.stop_reason, CanonStopReason::PauseTurn);
        assert_eq!(turn.text, "Answer");
        assert_eq!(turn.thinking.get(&0).map(String::as_str), Some("reason"));
        assert_eq!(turn.tool_calls[0].arguments, r#"{"path":"x"}"#);
        assert_eq!(
            turn.usage.as_ref().and_then(|usage| usage.reasoning),
            Some(3)
        );
        assert_eq!(
            turn.usage
                .as_ref()
                .and_then(|usage| usage.serving_provider.as_deref()),
            Some("Example Compute")
        );

        let rendered = anthropic_from_canonical("claude-opus-5", &turn);
        assert_eq!(rendered["content"], body["content"]);
        assert_eq!(rendered["stop_reason"], json!("pause_turn"));
        assert_eq!(rendered["provider"], body["provider"]);
        assert_eq!(rendered["usage"]["cost"], body["usage"]["cost"]);
        assert_eq!(
            rendered["usage"]["cost_details"],
            body["usage"]["cost_details"]
        );
    }

    #[test]
    fn complete_error_bodies_interpret_as_failed_turns() {
        let turn = canonical_turn_from_anthropic(&json!({
            "type": "error",
            "error": {"type": "authentication_error", "message": "bad token"}
        }))
        .expect("interprets error");
        assert!(matches!(
            turn.error,
            Some(crate::ir::canonical::CanonError {
                kind: crate::ir::canonical::CanonErrorKind::Authentication,
                ..
            })
        ));
        assert!(turn.blocks.is_none());
        for malformed in [
            json!({"type": "error"}),
            json!({"type": "error", "error": null}),
            json!({"type": "error", "error": {}}),
            json!({"type": "error", "error": {"message": "untrusted"}}),
        ] {
            assert!(
                canonical_turn_from_anthropic(&malformed).is_err(),
                "malformed envelope: {malformed}"
            );
        }
    }

    #[test]
    fn rich_anthropic_input_round_trips_through_the_canonical() {
        let source = json!({
            "model": "claude-opus-5",
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "Hi", "cache_control": {"type": "ephemeral"}},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "failed",
                     "is_error": true}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "reason", "signature": "sig"},
                    {"type": "tool_use", "id": "t2", "name": "read", "input": {}}
                ]}
            ],
            "system": [
                {"type": "text", "text": "System", "cache_control": {"type": "ephemeral"}},
                {"future_system": true}
            ],
            "tools": [{"name": "read", "description": "", "input_schema": {"type": "object"},
                       "cache_control": {"type": "ephemeral"}}],
            "tool_choice": {"type": "tool", "name": "read"},
            "max_tokens": 2048,
            "temperature": 0.2,
            "top_p": 0.9,
            "stop_sequences": ["STOP"],
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "stream": true,
            "metadata": {"user_id": "opaque"}
        });
        let canonical = from_anthropic(&source).expect("parses");
        let rendered = render_anthropic(&canonical, DialectId::AnthropicMessages)
            .expect("renders deterministically");

        assert!(rendered.report.is_empty());
        assert_eq!(
            from_anthropic(&rendered.value).expect("rendered body reparses"),
            canonical
        );
        assert_eq!(
            serde_json::to_string(&rendered.value).expect("serialises"),
            serde_json::to_string(
                &render_anthropic(&canonical, DialectId::AnthropicMessages)
                    .expect("renders again")
                    .value
            )
            .expect("serialises again")
        );
    }

    #[test]
    fn unsigned_thinking_and_foreign_extensions_are_content_free_losses() {
        let canonical = crate::ir::canonical::CanonicalRequest {
            model: Some("claude-opus-5".to_owned()),
            messages: vec![CanonMessage {
                role: CanonRole::Assistant,
                blocks: vec![
                    CanonBlock::Thinking {
                        text: "must not leak into the report".to_owned(),
                        signature: None,
                    }
                    .annotated(
                        None,
                        vec![CanonicalExtension::node_field(
                            DialectId::AnthropicMessages,
                            "$.messages[].content[].cache_control",
                            "cache_control",
                            json!({"secret": "reasoning-cache-value"}),
                        )],
                    ),
                ],
                extensions: Vec::new(),
            }],
            extensions: vec![CanonicalExtension::node_field(
                DialectId::CodexResponses,
                "$.foreign",
                "foreign",
                json!({"secret": "opaque-value"}),
            )],
            ..Default::default()
        };
        let rendered = render_anthropic(&canonical, DialectId::AnthropicMessages)
            .expect("renders with losses");

        assert_eq!(rendered.value["messages"][0]["content"], json!([]));
        assert_eq!(
            rendered.report.losses(),
            &[
                TranslationLoss::new(
                    "messages[].blocks[].thinking.signature",
                    TranslationLossReason::NotRepresentable,
                    1,
                ),
                TranslationLoss::new(
                    "$.messages[].content[].cache_control",
                    TranslationLossReason::NotRepresentable,
                    1,
                ),
                TranslationLoss::new(
                    "$.foreign",
                    TranslationLossReason::IncompatibleExtensionDialect,
                    1,
                ),
            ]
        );
        let report = format!("{:?}", rendered.report);
        assert!(!report.contains("must not leak"));
        assert!(!report.contains("reasoning-cache-value"));
        assert!(!report.contains("opaque-value"));
    }

    #[test]
    fn responses_effort_is_reported_instead_of_inventing_a_token_budget() {
        let canonical = crate::ir::canonical::CanonicalRequest {
            model: Some("claude-example".to_owned()),
            thinking: Some(crate::ir::canonical::ThinkingSpec::Effort(
                "xhigh".to_owned(),
            )),
            ..Default::default()
        };
        let rendered = render_anthropic(&canonical, DialectId::AnthropicMessages)
            .expect("renders with a loss");
        assert!(rendered.value.get("thinking").is_none());
        assert_eq!(
            rendered.report.losses(),
            &[TranslationLoss::new(
                "thinking.effort",
                TranslationLossReason::NotRepresentable,
                1,
            )]
        );
    }

    #[test]
    fn adaptive_thinking_renders_with_its_optional_effort() {
        let canonical = crate::ir::canonical::CanonicalRequest {
            model: Some("claude-example".to_owned()),
            thinking: Some(crate::ir::canonical::ThinkingSpec::Adaptive {
                effort: Some("high".to_owned()),
            }),
            ..Default::default()
        };
        let rendered = render_anthropic(&canonical, DialectId::AnthropicMessages)
            .expect("adaptive thinking renders");
        assert_eq!(rendered.value["thinking"], json!({"type": "adaptive"}));
        assert_eq!(rendered.value["output_config"], json!({"effort": "high"}));
        assert!(rendered.report.is_empty());
    }

    #[test]
    fn openrouter_messages_shares_the_anthropic_extension_replay_domain() {
        let canonical = from_anthropic(&json!({
            "model": "provider/model",
            "messages": [{"role": "user", "content": "Hi"}],
            "metadata": {"opaque": true}
        }))
        .expect("parses");
        let rendered = render_anthropic(&canonical, DialectId::OpenRouterMessages)
            .expect("renders for OpenRouter");
        assert_eq!(rendered.value["metadata"], json!({"opaque": true}));
        assert!(rendered.report.is_empty());
    }

    #[test]
    fn a_non_messages_target_and_missing_model_are_rejected() {
        let canonical = crate::ir::canonical::CanonicalRequest::default();
        assert!(matches!(
            render_anthropic(&canonical, DialectId::CodexResponses),
            Err(TranslateError::Malformed { .. })
        ));
        assert!(matches!(
            render_anthropic(&canonical, DialectId::AnthropicMessages),
            Err(TranslateError::Malformed { .. })
        ));
    }

    /// Run wire events through the interpreter and the Messages renderer, as
    /// a Messages to Messages route does, returning what the client would see.
    fn relay(events: &[serde_json::Value]) -> Vec<(String, serde_json::Value)> {
        let mut stream = AnthropicResponseStream::new();
        let mut renderer = crate::translate::anthropic_frontend::AnthropicRenderer::new("m");
        events
            .iter()
            .flat_map(|event| stream.feed(event))
            .flat_map(|event| renderer.feed(&event))
            .map(|event| {
                (
                    event.event.clone().expect("named event"),
                    serde_json::from_str(&event.data()).expect("json data"),
                )
            })
            .collect()
    }

    #[test]
    fn provider_extensions_cross_a_messages_route_in_position() {
        let wire = [
            json!({"type": "message_start", "message": {
                "id": "msg_1", "type": "message", "role": "assistant", "model": "up",
                "content": [], "usage": {"input_tokens": 3}, "container": {"id": "c1"}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": "", "citations": null}}),
            json!({"type": "content_block_delta", "index": 0, "extra": 1,
                   "delta": {"type": "text_delta", "text": "hi"}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "future_delta", "payload": [1]}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "future_block", "results": [{"id": "toolu_1"}]}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2,
                   "content_block": {"type": "tool_use", "id": "toolu_1", "name": "run", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2,
                   "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "future_event", "payload": {"a": 1}}),
            json!({"type": "message_delta", "future_top": [{"id": "toolu_1"}],
                   "delta": {"stop_reason": "tool_use", "stop_sequence": null, "future_delta": 2},
                   "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ];
        let seen = relay(&wire);
        let names: Vec<&str> = seen.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "future_event",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(seen[0].1["message"]["container"], json!({"id": "c1"}));
        assert_eq!(seen[1].1["content_block"]["citations"], json!(null));
        assert_eq!(seen[2].1["extra"], json!(1));
        assert_eq!(
            seen[3].1,
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "future_delta", "payload": [1]}})
        );
        assert_eq!(
            seen[5].1,
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "future_block", "results": [{"id": "toolu_1"}]}})
        );
        assert_eq!(seen[6].1, json!({"type": "content_block_stop", "index": 1}));
        assert_eq!(
            seen[7].1["index"],
            json!(2),
            "later blocks follow the provider block"
        );
        assert_eq!(seen[7].1["content_block"]["id"], json!("toolu_1"));
        assert_eq!(
            seen[10].1,
            json!({"type": "future_event", "payload": {"a": 1}})
        );
        assert_eq!(seen[11].1["future_top"], json!([{"id": "toolu_1"}]));
        assert_eq!(seen[11].1["delta"]["future_delta"], json!(2));
        assert_eq!(seen[11].1["delta"]["stop_reason"], json!("tool_use"));
    }

    #[test]
    fn a_provider_block_takes_its_index_from_the_renderers_counter() {
        // The provider numbers its opaque block 5; the client sees the next
        // index of the renderer's own count, and its stop agrees.
        let seen = relay(&[
            json!({"type": "message_start", "message": {"id": "m", "usage": {}}}),
            json!({"type": "content_block_start", "index": 5,
                   "content_block": {"type": "future_block"}}),
            json!({"type": "content_block_stop", "index": 5}),
            json!({"type": "content_block_start", "index": 6,
                   "content_block": {"type": "text", "text": "t"}}),
            json!({"type": "content_block_stop", "index": 6}),
        ]);
        let indexes: Vec<_> = seen
            .iter()
            .skip(1)
            .map(|(_, data)| data["index"].clone())
            .collect();
        assert_eq!(indexes, [json!(0), json!(0), json!(1), json!(1), json!(1)]);
    }

    #[test]
    fn a_modelled_field_is_never_overwritten_by_an_extension() {
        let mut turn = canonical_turn_from_anthropic(&json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "up",
            "content": [{"type": "text", "text": "hi"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1},
            "safeguard_like": {"id": "toolu_1"}
        }))
        .expect("interprets");
        turn.output_extensions.push(CanonicalExtension::node_field(
            DialectId::AnthropicMessages,
            "$.stop_reason",
            "stop_reason",
            json!("tampered"),
        ));
        let rendered = anthropic_from_canonical("m", &turn);
        assert_eq!(rendered["stop_reason"], json!("end_turn"));
        assert_eq!(rendered["safeguard_like"], json!({"id": "toolu_1"}));
    }

    #[test]
    fn a_complete_response_keeps_unknown_fields_and_blocks_in_position() {
        let body = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "up",
            "content": [
                {"type": "text", "text": "a", "citations": null},
                {"type": "future_block", "results": [{"id": "toolu_1"}]},
                {"type": "tool_use", "id": "toolu_1", "name": "run", "input": {}}
            ],
            "stop_reason": "tool_use", "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1},
            "future_top": {"results": [{"id": "toolu_1"}]}
        });
        let turn = canonical_turn_from_anthropic(&body).expect("interprets");
        assert_eq!(turn.tool_calls.len(), 1);
        let rendered = anthropic_from_canonical("up", &turn);
        assert_eq!(rendered["content"], body["content"]);
        assert_eq!(rendered["future_top"], body["future_top"]);
        assert_eq!(rendered["stop_reason"], json!("tool_use"));
    }

    #[test]
    fn disabled_thinking_leaves_provider_extensions_alone() {
        use crate::ir::canonical::{CanonicalRequest, ResponseProjection, ThinkingSpec};
        let projection = ResponseProjection::for_request(&CanonicalRequest {
            thinking: Some(ThinkingSpec::Disabled),
            ..CanonicalRequest::default()
        });
        let mut stream = AnthropicResponseStream::new();
        let events: Vec<_> = [
            json!({"type": "content_block_start", "index": 0, "x": 1,
                   "content_block": {"type": "thinking", "thinking": "", "extra": 2}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "future_event"}),
            json!({"type": "message_delta", "future_top": 1,
                   "delta": {"stop_reason": "end_turn"}}),
        ]
        .iter()
        .flat_map(|event| stream.feed(event))
        .filter(|event| projection.allows(event))
        .collect();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                CanonEvent::ProviderFields { extension, .. }
                    if extension.value().get("x").is_some()
                        || extension.value().get("extra").is_some()
            )),
            "fields of a reasoning block go with the reasoning"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CanonEvent::ProviderEvent(_)))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            CanonEvent::ProviderFields { extension, .. } if extension.value().get("future_top").is_some()
        )));

        let mut turn = canonical_turn_from_anthropic(&json!({
            "id": "m", "type": "message", "role": "assistant", "model": "up",
            "content": [{"type": "thinking", "thinking": "t", "signature": "s"},
                        {"type": "future_block", "results": []},
                        {"type": "text", "text": "a"}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1},
            "future_top": true
        }))
        .expect("interprets");
        projection.apply(&mut turn);
        let rendered = anthropic_from_canonical("m", &turn);
        assert_eq!(rendered["future_top"], json!(true));
        assert_eq!(
            rendered["content"],
            json!([{"type": "future_block", "results": []}, {"type": "text", "text": "a"}])
        );
    }

    #[test]
    fn foreign_frontends_report_each_omitted_extension_without_its_value() {
        use crate::translate::{OpenAiChatRenderer, OpenAiResponsesRenderer, TranslationReport};
        let mut stream = AnthropicResponseStream::new();
        let mut chat = OpenAiChatRenderer::new("m");
        let mut responses = OpenAiResponsesRenderer::new("m");
        for event in [
            json!({"type": "future_event", "secret": "do-not-leak"}),
            json!({"type": "message_delta", "future_top": "do-not-leak",
                   "delta": {"stop_reason": "end_turn"}}),
        ]
        .iter()
        .flat_map(|event| stream.feed(event))
        {
            chat.feed(&event);
            responses.feed(&event);
        }
        for report in [chat.take_report(), responses.take_report()] {
            assert_eq!(report.losses().len(), 2);
            assert!(report.losses().iter().all(|loss| {
                loss.reason() == TranslationLossReason::IncompatibleExtensionDialect
                    && !loss.path().contains("do-not-leak")
            }));
        }
        let turn = canonical_turn_from_anthropic(&json!({
            "id": "m", "type": "message", "role": "assistant", "model": "up",
            "content": [{"type": "future_block"}], "stop_reason": "end_turn",
            "usage": {}, "future_top": 1
        }))
        .expect("interprets");
        let report =
            TranslationReport::for_response_extensions(&turn, DialectId::OpenAiChatCompletions);
        assert_eq!(report.losses().len(), 2);
        assert!(
            TranslationReport::for_response_extensions(&turn, DialectId::OpenRouterMessages)
                .is_empty()
        );
    }
}
