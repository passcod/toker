//! Typed forms for the routing page.
//!
//! A form edits one record's JSON in place, field by field, from a schema of
//! the shapes the daemon's document types accept: text, numbers, switches,
//! enum choices, tagged unions (matcher kind, presentation source, candidate
//! model), optional groups, ordered lists, maps and a route's candidate
//! chain. What it saves is the same typed record the daemon's edit operations
//! take, so the daemon stays the validator of what is acceptable. Keys the
//! schema does not name are left as they were.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Map, Value, json};

use crate::policy::REQUESTED_MODEL_PARAMETER;

/// What a field holds and how it is edited.
#[derive(Debug, Clone, Copy)]
pub(super) enum Node {
    Text,
    /// Text where an empty entry means the field is absent.
    OptText,
    Int,
    OptInt,
    /// A switch, with the value a new one starts at.
    Bool(bool),
    Choice(&'static [&'static str]),
    /// A binding id, completed from the bindings toker implements.
    Binding,
    /// A backend model id, completed from the offers of the nearest binding.
    Model,
    /// The id of another record in the policy, completed from those ids.
    Ref {
        kind: &'static str,
        optional: bool,
    },
    Object(&'static [Field]),
    OptObject(&'static [Field]),
    /// A tagged union: the tag names a variant, each with its own fields.
    Union {
        tag: &'static str,
        variants: &'static [Variant],
        optional: bool,
    },
    List(&'static Node),
    /// A set of strings chosen from a fixed list, kept in list order.
    Flags(&'static [&'static str]),
    /// An object whose keys are the user's and whose values share a shape.
    Map(&'static Node),
    /// A route's candidates: the first, then each step's edge and candidate.
    Chain,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Field {
    key: &'static str,
    label: &'static str,
    node: Node,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Variant {
    name: &'static str,
    fields: &'static [Field],
}

/// The most records a reference's list shows at once.
const PICKS: usize = 8;

const fn field(key: &'static str, label: &'static str, node: Node) -> Field {
    Field { key, label, node }
}

const fn variant(name: &'static str, fields: &'static [Field]) -> Variant {
    Variant { name, fields }
}

const PROTOCOL: Node = Node::Choice(&["anthropic_messages", "openai_chat", "openai_responses"]);
const LANE_TRANSITION: Node =
    Node::Choice(&["preserve_pinned", "move_when_cold", "allow_immediate"]);
const CACHE_TRANSITION: Node =
    Node::Choice(&["preserve_warm", "allow_when_cold", "allow_cache_loss"]);
const CONSENT: Node = Node::Choice(&["deny", "allow"]);
const FAILURES: &[&str] = &[
    "authentication",
    "model_not_found",
    "rate_limit",
    "provider_quota",
    "overload",
    "server_error",
    "transport_before_accept",
    "ambiguous_transport",
];

const SCOPE: Node = Node::Union {
    tag: "kind",
    optional: false,
    variants: &[
        variant("protocol", &[field("protocol", "protocol", PROTOCOL)]),
        variant(
            "profile",
            &[
                field("profile", "profile", Node::Text),
                field("protocol", "protocol", PROTOCOL),
            ],
        ),
    ],
};

const MATCHER: Node = Node::Union {
    tag: "kind",
    optional: false,
    variants: &[
        variant("exact", &[field("value", "value", Node::Text)]),
        variant("glob", &[field("value", "pattern", Node::Text)]),
        variant("regex", &[field("value", "pattern", Node::Text)]),
    ],
};

const ARGUMENT: Node = Node::Union {
    tag: "kind",
    optional: false,
    variants: &[
        variant("literal", &[field("value", "value", Node::Text)]),
        variant("requested_model", &[]),
        variant("regex_capture_name", &[field("name", "name", Node::Text)]),
        variant("regex_capture_index", &[field("index", "index", Node::Int)]),
    ],
};

const ROUTE_REFERENCE: Node = Node::Object(&[
    field(
        "route_id",
        "route",
        Node::Ref {
            kind: "routes",
            optional: false,
        },
    ),
    field("parameters", "arguments", Node::Map(&ARGUMENT)),
]);

const ORDERING: Node = Node::Union {
    tag: "kind",
    optional: false,
    variants: &[
        variant("catalogue_chronology", &[]),
        variant(
            "classified_version",
            &[field(
                "classifier_id",
                "classifier",
                Node::Ref {
                    kind: "classifiers",
                    optional: false,
                },
            )],
        ),
        variant(
            "explicit",
            &[field("model_ids", "models", Node::List(&Node::Model))],
        ),
    ],
};

const OFFER_SELECTOR: Node = Node::Object(&[
    field("binding_id", "binding", Node::Binding),
    field("include", "include", Node::List(&MATCHER)),
    field("exclude", "exclude", Node::List(&MATCHER)),
    field("ordering", "ordering", ORDERING),
    field("keep", "keep", Node::Int),
]);

const CANDIDATE_SELECTOR: Node = Node::Object(&[
    field("include", "include", Node::List(&MATCHER)),
    field("exclude", "exclude", Node::List(&MATCHER)),
    field("ordering", "ordering", ORDERING),
]);

const CODEX_MODEL: &[Field] = &[
    field("description", "description", Node::OptText),
    field(
        "supported_reasoning_levels",
        "reasoning levels",
        Node::List(&Node::Object(&[
            field("effort", "effort", Node::Text),
            field("description", "description", Node::Text),
        ])),
    ),
    field("default_reasoning_level", "default level", Node::OptText),
    field(
        "visibility",
        "visibility",
        Node::Choice(&["list", "hide", "none"]),
    ),
    field(
        "shell_type",
        "shell type",
        Node::Choice(&["unified_exec", "disabled"]),
    ),
    field("supported_in_api", "supported in API", Node::Bool(true)),
    field("support_verbosity", "supports verbosity", Node::Bool(false)),
    field("priority", "priority", Node::Int),
    field("context_window", "context window", Node::OptInt),
    field("max_context_window", "max context window", Node::OptInt),
];

const METADATA: Node = Node::Union {
    tag: "adapter",
    optional: true,
    variants: &[
        variant(
            "claude",
            &[field("behaves_as", "behaves as", Node::OptText)],
        ),
        variant("openai", &[]),
        variant(
            "codex",
            &[field("model", "codex model", Node::OptObject(CODEX_MODEL))],
        ),
    ],
};

const PRESENTATION_SOURCE: Node = Node::Union {
    tag: "kind",
    optional: false,
    variants: &[
        variant(
            "exact_offer",
            &[
                field("binding_id", "binding", Node::Binding),
                field("model_id", "model", Node::Model),
            ],
        ),
        variant(
            "offer_selector",
            &[
                field("selector", "selector", OFFER_SELECTOR),
                field("label_template", "label template", Node::OptText),
            ],
        ),
        variant("virtual", &[field("target", "route", ROUTE_REFERENCE)]),
    ],
};

const CANDIDATE_MODEL: Node = Node::Union {
    tag: "kind",
    optional: false,
    variants: &[
        variant("exact", &[field("model_id", "model", Node::Model)]),
        variant("requested_model", &[]),
        variant("template", &[field("template", "template", Node::Text)]),
        variant(
            "offer_selector",
            &[field("selector", "selector", CANDIDATE_SELECTOR)],
        ),
    ],
};

const CANDIDATE: &[Field] = &[
    field("id", "id", Node::Text),
    field("binding_id", "binding", Node::Binding),
    field("model", "model", CANDIDATE_MODEL),
    field(
        "upgrade_policy_id",
        "upgrade policy",
        Node::Ref {
            kind: "upgrades",
            optional: true,
        },
    ),
    field(
        "alias_policy",
        "alias rules",
        Node::OptObject(&[field(
            "rules",
            "rules",
            Node::List(&Node::Object(&[
                field("matcher", "matches", MATCHER),
                field("exclude", "except", Node::List(&MATCHER)),
                field("replacement", "replacement", Node::Text),
            ])),
        )]),
    ),
    field(
        "required_capabilities",
        "required capabilities",
        Node::Object(&[
            field("sampling", "sampling", Node::Bool(false)),
            field(
                "system_in_messages",
                "system in messages",
                Node::Bool(false),
            ),
            field("thinking_replay", "thinking replay", Node::Bool(false)),
            field("images", "images", Node::Bool(false)),
            field("tools", "tools", Node::Bool(false)),
            field("tool_choice_none", "tool choice none", Node::Bool(false)),
            field("tool_choice_named", "tool choice named", Node::Bool(false)),
            field(
                "tool_choice_unnamed",
                "tool choice unnamed",
                Node::Bool(false),
            ),
            field("tool_choice_other", "tool choice other", Node::Bool(false)),
        ]),
    ),
    field("enabled", "enabled", Node::Bool(true)),
    field(
        "health_circuits",
        "health circuits",
        Node::List(&Node::Object(&[
            field("failure", "failure", Node::Choice(FAILURES)),
            field("duration_seconds", "seconds open", Node::Int),
        ])),
    ),
];

const EDGE: &[Field] = &[
    field(
        "preflight",
        "fallback before send",
        Node::Choice(&["disabled", "enabled"]),
    ),
    field("post_send", "fallback after send on", Node::Flags(FAILURES)),
    field("billed_boundary", "may start billed spend", CONSENT),
    field(
        "ambiguous_transport",
        "may retry an ambiguous send",
        CONSENT,
    ),
    field("cache_transition", "cache transition", CACHE_TRANSITION),
];

const PRESENTATION: &[Field] = &[
    field("id", "id", Node::Text),
    field("scope", "scope", SCOPE),
    field("slug", "slug", Node::Text),
    field("label", "label", Node::OptText),
    field("description", "description", Node::OptText),
    field("enabled", "enabled", Node::Bool(true)),
    field("shadow_native", "shadows a native model", Node::Bool(false)),
    field("source", "source", PRESENTATION_SOURCE),
    field("metadata", "adapter metadata", METADATA),
];

const ROUTE: &[Field] = &[
    field("id", "id", Node::Text),
    field("display_name", "name", Node::Text),
    field("description", "description", Node::OptText),
    field("parameters", "parameters", Node::List(&Node::Text)),
    field("chain", "candidates", Node::Chain),
    field("lane_transition", "lane transition", LANE_TRANSITION),
    field(
        "fallback_on_quota_stop",
        "fall back on quota stop",
        Node::Bool(true),
    ),
    // Saved through its own edit operation rather than inside the route, so
    // setting it can raise the document's format with it.
    field(
        "honours_server_safeguards",
        "honours server safeguards",
        Node::Bool(false),
    ),
];

const DEFAULT: &[Field] = &[
    field("scope", "scope", SCOPE),
    field("target", "route", ROUTE_REFERENCE),
];

/// A rewrite is shown by what it matches and the route it picks, so its form
/// does not ask for the identifier it has: a new one is made one
/// (`Form::name_rewrite`), and an existing one keeps its own.
const REWRITE: &[Field] = &[
    field("scope", "scope", SCOPE),
    field("priority", "priority", Node::Int),
    field("model_matcher", "matches", MATCHER),
    field("target", "route", ROUTE_REFERENCE),
];

const CLASSIFIER: &[Field] = &[
    field("id", "id", Node::Text),
    field("binding_id", "binding", Node::Binding),
    field("model_matcher", "matches", MATCHER),
    field("family_template", "family template", Node::Text),
    field("version_template", "version template", Node::Text),
    field(
        "version_parser",
        "version parser",
        Node::Union {
            tag: "kind",
            optional: false,
            variants: &[
                variant("semver", &[]),
                variant(
                    "date",
                    &[field(
                        "format",
                        "format",
                        Node::Choice(&["yyyy_mm_dd", "yyyymmdd"]),
                    )],
                ),
                variant(
                    "numeric_tuple",
                    &[
                        // Empty takes any count of components.
                        field("components", "components", Node::OptInt),
                        field("separator", "separator", Node::Text),
                    ],
                ),
            ],
        },
    ),
];

const UPGRADE: &[Field] = &[
    field("id", "id", Node::Text),
    field(
        "classifier_id",
        "classifier",
        Node::Ref {
            kind: "classifiers",
            optional: false,
        },
    ),
    field("enabled", "enabled", Node::Bool(true)),
    field(
        "minimum_learning",
        "minimum learning",
        Node::Union {
            tag: "kind",
            optional: false,
            variants: &[
                variant("none", &[]),
                variant("distinct_days", &[field("days", "days", Node::Int)]),
                variant("explicit_promotion", &[]),
                variant("scaled", &[]),
            ],
        },
    ),
    field(
        "allow_manual_promotion",
        "allow manual promotion",
        Node::Bool(false),
    ),
    field(
        "inventory_sources",
        "inventory sources",
        Node::Flags(&["catalogue", "served", "learned"]),
    ),
    field("lane_transition", "lane transition", LANE_TRANSITION),
];

const COMPACTION: &[Field] = &[
    field("target", "route", ROUTE_REFERENCE),
    field("lane_transition", "lane transition", LANE_TRANSITION),
    field("cache_transition", "cache transition", CACHE_TRANSITION),
];

const DESCRIPTION: &[Field] = &[field("description", "description", Node::OptText)];

/// An invented request to trace: what the resolver reads of one, less the
/// parts that only matter to a lane that already exists.
const TRACE: &[Field] = &[
    field("profile", "profile", Node::OptText),
    field("protocol", "protocol", PROTOCOL),
    field("model", "model", Node::OptText),
    field("prompt_bound", "prompt tokens", Node::OptInt),
    field(
        "asks_server_safeguards",
        "asks for safeguards",
        Node::Bool(false),
    ),
];

const PROMOTE: &[Field] = &[
    field("binding_id", "binding", Node::Binding),
    field("model_id", "model", Node::Model),
];

/// A fallback candidate: the edge into it, then the candidate.
const FALLBACK: &[Field] = &[
    field("edge", "fallback when", Node::Object(EDGE)),
    field("candidate", "candidate", Node::Object(CANDIDATE)),
];

/// A route's first candidate, which no edge leads into.
const PRIMARY: &[Field] = &[field("candidate", "candidate", Node::Object(CANDIDATE))];

/// The edge a candidate moved to the front or after another needs, where it
/// had none of its own to carry along.
pub(super) fn default_edge() -> Value {
    default_for(&Node::Object(EDGE), true)
}

/// What a form is for, which decides its schema and what saving it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Record {
        kind: &'static str,
        adding: bool,
    },
    /// One of a route's candidates, with the edge into it unless it is the
    /// first.
    Candidate {
        with_edge: bool,
    },
    Description,
    Promote,
    /// An invented request, to be traced through the policy.
    Trace,
    /// Removing or moving something: a form with no fields, which only
    /// carries the refusals a check finds.
    Fieldless,
}

impl Purpose {
    /// What the form is called, as a phrase.
    pub(super) fn title(self) -> &'static str {
        match self {
            Purpose::Record { kind, adding } => match (kind, adding) {
                ("presentations", false) => "edit presentation",
                ("presentations", true) => "new presentation",
                ("routes", false) => "edit route",
                ("routes", true) => "new route",
                ("defaults", false) => "edit default",
                ("defaults", true) => "new default",
                ("rewrites", false) => "edit rewrite",
                ("rewrites", true) => "new rewrite",
                ("classifiers", false) => "edit classifier",
                ("classifiers", true) => "new classifier",
                ("upgrades", false) => "edit upgrade",
                ("upgrades", true) => "new upgrade",
                ("compaction", false) => "edit compaction",
                ("compaction", true) => "new compaction",
                (_, false) => "edit policy record",
                (_, true) => "new policy record",
            },
            Purpose::Candidate { with_edge: true } => "fallback candidate",
            Purpose::Candidate { with_edge: false } => "first candidate",
            Purpose::Description => "edit description",
            Purpose::Promote => "promote learned model",
            Purpose::Trace => "trace an invented request",
            Purpose::Fieldless => "",
        }
    }

    fn schema(self) -> &'static [Field] {
        match self {
            Purpose::Record { kind, .. } => match kind {
                "presentations" => PRESENTATION,
                "routes" => ROUTE,
                "defaults" => DEFAULT,
                "rewrites" => REWRITE,
                "classifiers" => CLASSIFIER,
                "upgrades" => UPGRADE,
                "compaction" => COMPACTION,
                _ => &[],
            },
            Purpose::Candidate { with_edge: true } => FALLBACK,
            Purpose::Candidate { with_edge: false } => PRIMARY,
            Purpose::Description => DESCRIPTION,
            Purpose::Promote => PROMOTE,
            Purpose::Trace => TRACE,
            Purpose::Fieldless => &[],
        }
    }

    /// Short forms answer one question and Enter submits them. A record form
    /// has many fields, so Enter there moves on.
    fn enter_submits(self) -> bool {
        matches!(
            self,
            Purpose::Description | Purpose::Promote | Purpose::Trace
        )
    }

    fn help(self) -> &'static str {
        match self {
            Purpose::Description => "enter save · esc cancel",
            Purpose::Promote => "tab complete from a daemon offer · enter record · esc cancel",
            Purpose::Trace => "↑/↓ field · ←/→ change · enter trace · esc cancel",
            _ => "↑/↓ field · ←/→ change · tab complete · ctrl+s save · esc cancel",
        }
    }
}

/// Whether a finding stops the form being saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Severity {
    Refusal,
    Warning,
}

/// What a check found out about the form: where it is, as the path inside the
/// record, and what to say beside it (spec: UTUI#editing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Finding {
    pub(super) path: Vec<String>,
    pub(super) severity: Severity,
    pub(super) sentence: String,
    pub(super) fix: Option<String>,
}

/// How a note beside a field reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Note {
    /// What an accepted field does.
    Reading,
    Warning,
    Refusal,
}

/// What the daemon last said that completion draws on.
#[derive(Debug, Clone, Default)]
pub(super) struct Context {
    /// Every binding toker implements.
    pub(super) bindings: Vec<String>,
    /// (binding, model) pairs the catalogues offer.
    pub(super) offers: Vec<(String, String)>,
    /// Record ids in the policy, by collection.
    pub(super) ids: BTreeMap<&'static str, Vec<String>>,
    /// What each record is, in a few words, by collection and id: what tells
    /// the records a field can name apart in its list, and what a field
    /// naming a route says beside itself once it is accepted.
    pub(super) about: BTreeMap<&'static str, BTreeMap<String, String>>,
    /// The parameters each route declares, by its id.
    pub(super) parameters: BTreeMap<String, Vec<String>>,
}

/// One step into a value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    Key(String),
    Index(usize),
}

fn key(name: &str) -> Seg {
    Seg::Key(name.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    Text,
    OptText,
    Int,
    OptInt,
    Binding,
    Model,
    Ref {
        kind: &'static str,
        optional: bool,
    },
    /// A map entry's key: renaming moves the entry.
    MapKey,
}

impl Input {
    fn numeric(self) -> bool {
        matches!(self, Input::Int | Input::OptInt)
    }
    fn nullable(self) -> bool {
        matches!(
            self,
            Input::OptText | Input::OptInt | Input::Ref { optional: true, .. }
        )
    }
}

#[derive(Debug, Clone)]
enum Op {
    /// A label with nothing to edit.
    Heading,
    Input(Input),
    Toggle(bool),
    Choice(&'static [&'static str]),
    /// A tagged union's variant, switching rebuilds the variant's fields.
    Tag {
        node: Node,
    },
    /// Whether an optional group or union is present.
    Presence {
        node: Node,
    },
    Flag(&'static str),
    /// Appends to the list or map at the row's path.
    Add {
        node: Node,
    },
    /// The header of a compound list item; only the item keys act on it.
    ItemHeader,
}

#[derive(Debug, Clone)]
enum ItemKind {
    List,
    Map(String),
    Chain,
}

#[derive(Debug, Clone)]
struct Item {
    /// The list, map or chain's own path.
    owner: Vec<Seg>,
    index: usize,
    len: usize,
    kind: ItemKind,
}

#[derive(Debug, Clone)]
struct Row {
    path: Vec<Seg>,
    depth: usize,
    label: String,
    op: Op,
    item: Option<Item>,
}

impl Row {
    fn focusable(&self) -> bool {
        !matches!(self.op, Op::Heading)
    }

    fn text_like(&self) -> bool {
        matches!(self.op, Op::Input(_))
    }
}

/// What a key did to the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Keep,
    Cancel,
    Submit,
}

/// One rendered line of a form.
#[derive(Debug, Clone)]
pub(super) struct FormLine {
    pub(super) text: String,
    pub(super) focused: bool,
    /// The field a click on this line focuses; a line that only informs
    /// (a heading, the completions) has none.
    pub(super) row: Option<usize>,
    /// What the check says beside the field: a refusal with how to fix it, a
    /// warning, or what the field does.
    pub(super) notes: Vec<(Note, String)>,
}

#[derive(Debug, Clone)]
pub(super) struct Form {
    purpose: Purpose,
    value: Value,
    focus: usize,
    /// The focused input's text and cursor, written through as it changes.
    buffer: String,
    cursor: usize,
    /// While Tab cycles completions: what was typed, and the one showing.
    completing: Option<(String, usize)>,
    /// Whether the focused input was typed into since it was focused: until
    /// it is, a reference offers every record rather than those matching
    /// the id it already holds.
    typed: bool,
    /// The record picked out of a reference's list, not yet chosen.
    pick: Option<usize>,
    context: Context,
    note: Option<String>,
    /// What the last check found, placed beside the fields it concerns.
    findings: Vec<Finding>,
}

impl Form {
    pub(super) fn new(purpose: Purpose, value: Value, context: Context) -> Form {
        let mut form = Form {
            purpose,
            value,
            focus: 0,
            buffer: String::new(),
            cursor: 0,
            completing: None,
            typed: false,
            pick: None,
            context,
            note: None,
            findings: Vec::new(),
        };
        for (path, _) in form.route_choices() {
            form.fill_arguments(&path);
        }
        form.name_rewrite();
        form.focus_first();
        form
    }

    /// Name a new rewrite after what it matches and the route it sends to,
    /// again as either changes (spec: UTUI#editing). A rewrite that exists
    /// keeps its identifier through an edit: its provenance and its count
    /// of catches are kept by it.
    fn name_rewrite(&mut self) {
        if self.purpose
            != (Purpose::Record {
                kind: "rewrites",
                adding: true,
            })
        {
            return;
        }
        let taken: Vec<&str> = self
            .context
            .ids
            .get("rewrites")
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(String::as_str)
            .collect();
        let id = super::template::rewrite_id(
            &self.value["model_matcher"],
            self.value["target"]["route_id"].as_str().unwrap_or(""),
            &taken,
        );
        self.value["id"] = Value::from(id);
    }

    /// Each field naming the route a reference sends to, by its path, with
    /// the route it names.
    fn route_choices(&self) -> Vec<(Vec<Seg>, String)> {
        self.rows()
            .into_iter()
            .filter(|row| {
                matches!(row.op, Op::Input(Input::Ref { kind: "routes", .. }))
                    && row.path.last() == Some(&key("route_id"))
            })
            .map(|row| {
                let route = get(&self.value, &row.path).as_str().unwrap_or("");
                (row.path.clone(), route.to_owned())
            })
            .collect()
    }

    /// Give the reference whose route field is at `path` one argument for
    /// each parameter its route declares and no other, leaving only the
    /// values to choose (spec: UTUI#editing). An argument the route still
    /// declares keeps its value. A route the policy does not hold, as while
    /// its name is being typed, leaves the arguments as they are. What a
    /// reference must supply is RDOC's (spec: RDOC#routes-and-candidates).
    fn fill_arguments(&mut self, path: &[Seg]) {
        let route = get(&self.value, path).as_str().unwrap_or("");
        let Some(declared) = self.context.parameters.get(route).cloned() else {
            return;
        };
        let mut owner = path[..path.len() - 1].to_vec();
        owner.push(key("parameters"));
        let current = get(&self.value, &owner);
        let old = current.as_object().cloned().unwrap_or_default();
        let same =
            old.len() == declared.len() && declared.iter().all(|name| old.contains_key(name));
        // A reference that leaves the map out supplies none, which is
        // what a route declaring none wants.
        if same || (declared.is_empty() && current.is_null()) {
            return;
        }
        let arguments: Map<String, Value> = declared
            .into_iter()
            .map(|name| {
                let argument = old
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| argument_for(&name));
                (name, argument)
            })
            .collect();
        *get_mut(&mut self.value, &owner) = Value::Object(arguments);
    }

    pub(super) fn purpose(&self) -> Purpose {
        self.purpose
    }

    pub(super) fn value(&self) -> &Value {
        &self.value
    }

    pub(super) fn title(&self) -> &'static str {
        self.purpose.title()
    }

    pub(super) fn help(&self) -> &'static str {
        self.purpose.help()
    }

    /// A refusal or hint to show under the form.
    pub(super) fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for field in self.purpose.schema() {
            walk(
                &field.node,
                field.label,
                vec![key(field.key)],
                0,
                &self.value,
                &mut rows,
            );
        }
        rows
    }

    fn focus_first(&mut self) {
        let rows = self.rows();
        self.focus = rows.iter().position(Row::focusable).unwrap_or(0);
        self.load_buffer(&rows);
    }

    /// Put the focused input's current value in the edit buffer.
    fn load_buffer(&mut self, rows: &[Row]) {
        self.completing = None;
        self.typed = false;
        self.pick = None;
        self.buffer = match rows.get(self.focus) {
            Some(row) => match &row.op {
                Op::Input(Input::MapKey) => match &row.item {
                    Some(Item {
                        kind: ItemKind::Map(name),
                        ..
                    }) => name.clone(),
                    _ => String::new(),
                },
                Op::Input(_) => match get(&self.value, &row.path) {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    _ => String::new(),
                },
                _ => String::new(),
            },
            None => String::new(),
        };
        self.cursor = self.buffer.chars().count();
    }

    #[cfg(test)]
    fn set_focus(&mut self, focus: usize) {
        let rows = self.rows();
        self.focus = focus.min(rows.len().saturating_sub(1));
        self.load_buffer(&rows);
    }

    /// Focus a field by its row (a click on its line).
    pub(super) fn focus_row(&mut self, row: usize) {
        let rows = self.rows();
        if rows.get(row).is_some_and(Row::focusable) {
            self.focus = row;
            self.load_buffer(&rows);
        }
    }

    /// Move the focus up or down by whole fields, as the wheel does.
    pub(super) fn step(&mut self, delta: isize) {
        for _ in 0..delta.unsigned_abs() {
            self.step_focus(delta.signum());
        }
    }

    fn step_focus(&mut self, delta: isize) {
        let rows = self.rows();
        let mut at = self.focus as isize;
        loop {
            at += delta;
            if at < 0 || at as usize >= rows.len() {
                return;
            }
            if rows[at as usize].focusable() {
                self.focus = at as usize;
                self.load_buffer(&rows);
                return;
            }
        }
    }

    /// The form's lines, one per row, with completions under the focused
    /// input and each field's notes with it.
    pub(super) fn lines(&self) -> Vec<FormLine> {
        let rows = self.rows();
        let collapsed = self.collapsed(&rows);
        let mut lines = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            if let Some((_, _, summary)) = collapsed.iter().find(|(start, _, _)| *start == index) {
                lines.push(FormLine {
                    text: summary.clone(),
                    focused: false,
                    row: None,
                    notes: Vec::new(),
                });
                continue;
            }
            if collapsed
                .iter()
                .any(|(start, end, _)| index > *start && index < *end)
            {
                continue;
            }
            let focused = index == self.focus;
            lines.push(FormLine {
                text: self.row_text(row, focused),
                focused,
                row: row.focusable().then_some(index),
                notes: self.notes_for(&rows, index),
            });
            if focused && let Some(picks) = self.pick_lines(row) {
                lines.extend(picks);
            } else if focused && let Some(text) = self.suggestion_line() {
                lines.push(FormLine {
                    text: format!("    {text}"),
                    focused: false,
                    row: None,
                    notes: Vec::new(),
                });
            }
        }
        lines
    }

    /// The groups of switches that are drawn as one line while the focus is
    /// not among them and nothing in them is refused: a form of many fields
    /// is mostly such groups left as they are. Each is its first row, the row
    /// after its last, and what it says of itself.
    fn collapsed(&self, rows: &[Row]) -> Vec<(usize, usize, String)> {
        let (placed, _) = self.placed(rows);
        let mut groups = Vec::new();
        let mut index = 0;
        while index < rows.len() {
            let row = &rows[index];
            let end = index
                + 1
                + rows[index + 1..]
                    .iter()
                    .take_while(|child| child.depth > row.depth)
                    .count();
            let children = &rows[index + 1..end];
            let switches = !children.is_empty()
                && children
                    .iter()
                    .all(|child| matches!(child.op, Op::Flag(_) | Op::Toggle(_)));
            let quiet = !(index..end).contains(&self.focus)
                && !placed.iter().any(|(at, _)| (index..end).contains(at));
            if matches!(row.op, Op::Heading) && row.depth >= 1 && switches && quiet {
                let on: Vec<String> = children
                    .iter()
                    .filter(|child| self.is_on(child))
                    .map(|child| match &child.op {
                        Op::Flag(option) => option.replace('_', " "),
                        _ => child.label.clone(),
                    })
                    .collect();
                let said = if on.is_empty() {
                    "none".to_owned()
                } else {
                    on.join(", ")
                };
                groups.push((
                    index,
                    end,
                    format!(
                        "  {}{}: {said}",
                        "  ".repeat(row.depth),
                        row.label.to_uppercase()
                    ),
                ));
                index = end;
                continue;
            }
            index += 1;
        }
        groups
    }

    /// Hand the form what a check found. A finding goes beside the field
    /// its path names, or the nearest one that holds it.
    pub(super) fn set_findings(&mut self, findings: Vec<Finding>) {
        self.findings = findings;
    }

    /// The row a path inside the record lands on: the field it names, or
    /// failing that the deepest one that contains it.
    fn row_for(&self, rows: &[Row], path: &[String]) -> Option<usize> {
        let at = |row: &Row| {
            row.path
                .iter()
                .map(|seg| match seg {
                    Seg::Key(name) => name.clone(),
                    Seg::Index(index) => index.to_string(),
                })
                .collect::<Vec<_>>()
        };
        (0..=path.len()).rev().find_map(|len| {
            rows.iter()
                .position(|row| at(row) == path[..len] && !matches!(row.op, Op::Add { .. }))
        })
    }

    /// What a form's own rules refuse, apart from the check: a blank id.
    fn local_findings(&self) -> Vec<Finding> {
        let mut found = Vec::new();
        if let Purpose::Record { .. } = self.purpose {
            for name in ["id", "slug"] {
                if self.value.get(name).and_then(Value::as_str) == Some("") {
                    found.push(Finding {
                        path: vec![name.to_owned()],
                        severity: Severity::Refusal,
                        sentence: format!("{name} is empty"),
                        fix: Some(format!("give the record a {name}")),
                    });
                }
            }
        }
        found
    }

    /// Every finding that is placed, with the row it lands on, and those no
    /// field holds.
    fn placed(&self, rows: &[Row]) -> (Vec<(usize, Finding)>, Vec<Finding>) {
        let mut on_rows = Vec::new();
        let mut loose = Vec::new();
        for finding in self
            .local_findings()
            .into_iter()
            .chain(self.findings.clone())
        {
            match self.row_for(rows, &finding.path) {
                Some(row) => on_rows.push((row, finding)),
                None => loose.push(finding),
            }
        }
        (on_rows, loose)
    }

    /// The notes beside row `index`.
    fn notes_for(&self, rows: &[Row], index: usize) -> Vec<(Note, String)> {
        let row = &rows[index];
        let (placed, _) = self.placed(rows);
        let mut notes: Vec<(Note, String)> = Vec::new();
        for (at, finding) in placed {
            if at != index {
                continue;
            }
            let note = match finding.severity {
                Severity::Refusal => Note::Refusal,
                Severity::Warning => Note::Warning,
            };
            notes.push((note, finding.sentence));
            notes.extend(finding.fix.map(|fix| (note, fix)));
        }
        if !notes.is_empty() {
            return notes;
        }
        // An accepted field may say what it does.
        if let Op::Input(input) = &row.op {
            // A value still being typed is not judged until it is left.
            if index != self.focus && self.unoffered(row, *input) {
                notes.push((Note::Warning, "the catalogues do not offer this".to_owned()));
            } else if let Input::Ref { kind: "routes", .. } = input
                && let Some(text) = get(&self.value, &row.path).as_str()
                && let Some(said) = self.about("routes", text)
            {
                notes.push((Note::Reading, said.to_owned()));
            }
        }
        notes
    }

    /// The names of the fields that hold a refusal, for the save control to
    /// say what is in the way, and whether a refusal belongs to no field.
    pub(super) fn refused(&self) -> (Vec<String>, bool) {
        let rows = self.rows();
        let (placed, loose) = self.placed(&rows);
        let mut names: Vec<String> = Vec::new();
        for (at, finding) in placed {
            if finding.severity == Severity::Refusal {
                let name = rows[at].label.clone();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        (
            names,
            loose
                .iter()
                .any(|finding| finding.severity == Severity::Refusal),
        )
    }

    /// The findings that landed on no field of the form.
    pub(super) fn loose(&self) -> Vec<Finding> {
        let rows = self.rows();
        self.placed(&rows).1
    }

    #[cfg(test)]
    fn focus(&self) -> usize {
        self.focus
    }

    /// What a record is, in a few words.
    fn about(&self, kind: &str, id: &str) -> Option<&str> {
        self.context
            .about
            .get(kind)
            .and_then(|about| about.get(id))
            .map(String::as_str)
    }

    /// What the focused input's completions are narrowed by: what was typed
    /// into it. A reference starts out holding a whole id, a new record's
    /// prefill or the record's own, and narrowed by that it would offer
    /// nothing but itself.
    fn narrowed_by(&self, input: Input) -> String {
        if let Some((base, _)) = &self.completing {
            return base.clone();
        }
        if matches!(input, Input::Ref { .. }) && !self.typed {
            return String::new();
        }
        self.buffer.clone()
    }

    /// The records a reference field can name, narrowed by what was typed.
    fn picks(&self, row: &Row) -> Vec<String> {
        match row.op {
            Op::Input(input @ Input::Ref { .. }) => {
                self.matches(row, input, &self.narrowed_by(input))
            }
            _ => Vec::new(),
        }
    }

    /// A reference field's list under it: the records it can name, each
    /// with what it is, the picked one marked (spec: UTUI#editing).
    fn pick_lines(&self, row: &Row) -> Option<Vec<FormLine>> {
        let Op::Input(Input::Ref { kind, .. }) = row.op else {
            return None;
        };
        let picks = self.picks(row);
        let indent = "  ".repeat(row.depth + 2);
        let line = |text: String, focused: bool, notes: Vec<(Note, String)>| FormLine {
            text,
            focused,
            row: None,
            notes,
        };
        if picks.is_empty() {
            let noun = super::words::record_noun(kind);
            let said = if self.context.ids.get(kind).is_none_or(Vec::is_empty) {
                format!("no {noun} to name yet")
            } else {
                format!("no {noun} matches")
            };
            return Some(vec![line(format!("{indent}{said}"), false, Vec::new())]);
        }
        let start = self
            .pick
            .unwrap_or(0)
            .saturating_sub(PICKS / 2)
            .min(picks.len().saturating_sub(PICKS));
        let mut lines = Vec::new();
        if start > 0 {
            lines.push(line(
                format!("{indent}  … {start} above"),
                false,
                Vec::new(),
            ));
        }
        for (at, id) in picks.iter().enumerate().skip(start).take(PICKS) {
            let picked = self.pick == Some(at);
            let notes = self
                .about(kind, id)
                .map(|said| vec![(Note::Reading, said.to_owned())])
                .unwrap_or_default();
            let mark = if picked { "▸" } else { " " };
            lines.push(line(format!("{indent}{mark} {id}"), picked, notes));
        }
        let below = picks.len().saturating_sub(start + PICKS);
        if below > 0 {
            lines.push(line(format!("{indent}  … {below} more"), false, Vec::new()));
        }
        Some(lines)
    }

    /// The arrows walk a reference's list as rows under it: down from the
    /// field into the list and on out of its end, up back to the field.
    /// Enter chooses the record picked, and Esc puts the pick down. Returns
    /// whether the key was the list's.
    fn pick_key(&mut self, row: &Row, event: &KeyEvent) -> bool {
        if !matches!(row.op, Op::Input(Input::Ref { .. }))
            || event
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let picks = self.picks(row);
        match (event.code, self.pick) {
            (KeyCode::Down, None) if !picks.is_empty() => self.pick = Some(0),
            (KeyCode::Down, Some(at)) if at + 1 < picks.len() => self.pick = Some(at + 1),
            (KeyCode::Down, Some(_)) => self.step_focus(1),
            (KeyCode::Up, Some(0)) => self.pick = None,
            (KeyCode::Up, Some(at)) => self.pick = Some(at - 1),
            (KeyCode::Enter, Some(at)) => {
                if let Some(id) = picks.get(at) {
                    self.buffer = id.clone();
                    self.cursor = self.buffer.chars().count();
                    self.write_buffer(row);
                }
                // Once chosen, the list offers every record again.
                self.completing = None;
                self.typed = false;
                self.pick = None;
            }
            (KeyCode::Esc, Some(_)) => self.pick = None,
            _ => return false,
        }
        true
    }

    /// The completions for the focused input, on one line.
    fn suggestion_line(&self) -> Option<String> {
        let rows = self.rows();
        let row = rows.get(self.focus)?;
        let Op::Input(input) = &row.op else {
            return None;
        };
        let base = self.narrowed_by(*input);
        let selected = self.completing.as_ref().map(|(_, at)| *at);
        let matches = self.matches(row, *input, &base);
        if matches.is_empty() {
            return None;
        }
        let shown: Vec<String> = matches
            .iter()
            .take(6)
            .enumerate()
            .map(|(index, name)| {
                if Some(index) == selected {
                    format!("[{name}]")
                } else {
                    name.clone()
                }
            })
            .collect();
        let more = matches.len().saturating_sub(shown.len());
        Some(format!(
            "Tab: {}{}",
            shown.join(" | "),
            if more > 0 {
                format!(" (+{more})")
            } else {
                String::new()
            }
        ))
    }

    fn row_text(&self, row: &Row, focused: bool) -> String {
        let indent = "  ".repeat(row.depth);
        let mark = if focused { "> " } else { "  " };
        let body = match &row.op {
            Op::Heading => row.label.to_uppercase(),
            Op::ItemHeader => {
                let id = ["id", "name"]
                    .into_iter()
                    .find_map(|name| {
                        get(&self.value, &[row.path.clone(), vec![key(name)]].concat()).as_str()
                    })
                    .filter(|text| !text.is_empty());
                match id {
                    Some(id) => format!("{} {id}", row.label),
                    None => row.label.clone(),
                }
            }
            Op::Input(input) => {
                let text = if focused {
                    let mut chars: Vec<char> = self.buffer.chars().collect();
                    chars.insert(self.cursor.min(chars.len()), '\u{258f}');
                    chars.into_iter().collect()
                } else {
                    match get(&self.value, &row.path) {
                        Value::String(text) => text.clone(),
                        Value::Number(number) => number.to_string(),
                        _ if matches!(input, Input::MapKey) => match &row.item {
                            Some(Item {
                                kind: ItemKind::Map(name),
                                ..
                            }) => name.clone(),
                            _ => String::new(),
                        },
                        _ => String::new(),
                    }
                };
                format!(
                    "{}: {}",
                    row.label,
                    if text.is_empty() && !focused && input.nullable() {
                        "(none)".to_owned()
                    } else {
                        text
                    },
                )
            }
            Op::Toggle(_) => format!(
                "[{}] {}",
                if self.is_on(row) { "x" } else { " " },
                row.label
            ),
            Op::Choice(_) => format!(
                "{}: < {} >",
                row.label,
                get(&self.value, &row.path).as_str().unwrap_or("?")
            ),
            Op::Tag { node } => {
                let tag = tag_name(node).unwrap_or("kind");
                format!(
                    "{}: < {} >",
                    row.label,
                    get(&self.value, &[row.path.clone(), vec![key(tag)]].concat())
                        .as_str()
                        .unwrap_or("?")
                )
            }
            Op::Presence { .. } => format!(
                "[{}] {}",
                if get(&self.value, &row.path).is_null() {
                    " "
                } else {
                    "x"
                },
                row.label
            ),
            Op::Flag(option) => format!(
                "[{}] {}",
                if get(&self.value, &row.path)
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(option)))
                {
                    "x"
                } else {
                    " "
                },
                option.replace('_', " ")
            ),
            Op::Add { .. } => format!("+ add {}", row.label),
        };
        let fixed = if self.locked(row) && !matches!(row.op, Op::Heading) {
            "  (fixed)"
        } else {
            ""
        };
        format!("{mark}{indent}{body}{fixed}")
    }

    /// Whether a completed field holds a value the catalogues do not offer.
    /// With no candidates known the field cannot be judged, so it is not
    /// marked.
    fn unoffered(&self, row: &Row, input: Input) -> bool {
        let value = match get(&self.value, &row.path).as_str() {
            Some(text) if !text.is_empty() => text,
            _ => return false,
        };
        let all = self.candidates(row, input);
        !all.is_empty() && !all.iter().any(|candidate| candidate == value)
    }

    fn candidates(&self, row: &Row, input: Input) -> Vec<String> {
        match input {
            Input::Binding => self.context.bindings.clone(),
            Input::Model => {
                let binding = self.nearest_binding(&row.path);
                let mut models: Vec<String> = self
                    .context
                    .offers
                    .iter()
                    .filter(|(offered, _)| binding.as_deref().is_none_or(|b| b == offered))
                    .map(|(_, model)| model.clone())
                    .collect();
                models.sort();
                models.dedup();
                models
            }
            Input::Ref { kind, .. } => self.context.ids.get(kind).cloned().unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn matches(&self, row: &Row, input: Input, typed: &str) -> Vec<String> {
        let needle = typed.to_lowercase();
        self.candidates(row, input)
            .into_iter()
            .filter(|candidate| candidate.to_lowercase().contains(&needle))
            .collect()
    }

    /// The binding the field's record names: the nearest `binding_id` on the
    /// way up from the field, so a model completes against its own binding.
    fn nearest_binding(&self, path: &[Seg]) -> Option<String> {
        for end in (0..path.len()).rev() {
            let mut probe = path[..end].to_vec();
            probe.push(key("binding_id"));
            if let Some(binding) = get(&self.value, &probe).as_str()
                && !binding.is_empty()
            {
                return Some(binding.to_owned());
            }
        }
        None
    }

    /// Whether saving would make sense to try: not when a required id or
    /// name is blank, which the daemon would only refuse.
    pub(super) fn problem(&self) -> Option<String> {
        self.local_findings()
            .into_iter()
            .next()
            .map(|finding| finding.sentence)
    }

    pub(super) fn key(&mut self, event: KeyEvent) -> Outcome {
        let before = self.route_choices();
        let outcome = self.handle(event);
        for (path, route) in self.route_choices() {
            if !before.contains(&(path.clone(), route)) {
                self.fill_arguments(&path);
            }
        }
        self.name_rewrite();
        outcome
    }

    fn handle(&mut self, event: KeyEvent) -> Outcome {
        self.note = None;
        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let alt = event.modifiers.contains(KeyModifiers::ALT);
        let rows = self.rows();
        let Some(row) = rows.get(self.focus).cloned() else {
            // A form with no fields still saves and abandons.
            return match event.code {
                KeyCode::Esc => Outcome::Cancel,
                KeyCode::Enter if ctrl => self.submit(),
                KeyCode::Char('s') if ctrl => self.submit(),
                _ => Outcome::Keep,
            };
        };
        if self.locked(&row) && edits(&event, &row) {
            self.note = Some("fixed once added: add a new record to change it".to_owned());
            return Outcome::Keep;
        }
        if self.pick_key(&row, &event) {
            return Outcome::Keep;
        }
        match event.code {
            KeyCode::Esc => return Outcome::Cancel,
            KeyCode::Enter if ctrl => return self.submit(),
            KeyCode::Char('s') if ctrl => return self.submit(),
            KeyCode::Up if ctrl || alt => self.move_item(&row, -1),
            KeyCode::Down if ctrl || alt => self.move_item(&row, 1),
            KeyCode::Char('d') if ctrl => self.remove_item(&row),
            KeyCode::Up | KeyCode::BackTab => self.step_focus(-1),
            KeyCode::Down => self.step_focus(1),
            KeyCode::Tab => self.tab(&row),
            KeyCode::Enter => {
                if self.purpose.enter_submits() && row.text_like() {
                    return self.submit();
                }
                self.activate(&row, true);
            }
            KeyCode::Left => self.arrow(&row, -1),
            KeyCode::Right => self.arrow(&row, 1),
            KeyCode::Home if row.text_like() => self.cursor = 0,
            KeyCode::End if row.text_like() => self.cursor = self.buffer.chars().count(),
            KeyCode::Backspace if row.text_like() => self.erase(&row, true),
            KeyCode::Delete if row.text_like() => self.erase(&row, false),
            KeyCode::Char(' ') if !row.text_like() => self.activate(&row, false),
            KeyCode::Char(character) if row.text_like() && !ctrl && !alt => {
                self.insert(&row, character);
            }
            _ => {}
        }
        Outcome::Keep
    }

    /// What identifies an existing record cannot change in an edit: the edit
    /// names the record by it, so a different value would name another one.
    fn locked(&self, row: &Row) -> bool {
        let Purpose::Record {
            kind,
            adding: false,
        } = self.purpose
        else {
            return false;
        };
        match row.path.first() {
            Some(Seg::Key(name)) => name == "id" || (kind == "defaults" && name == "scope"),
            _ => false,
        }
    }

    fn submit(&mut self) -> Outcome {
        if let Some(problem) = self.problem() {
            self.note = Some(problem);
            return Outcome::Keep;
        }
        Outcome::Submit
    }

    /// Tab completes a completable input, and otherwise moves on.
    fn tab(&mut self, row: &Row) {
        let Op::Input(input) = row.op else {
            self.step_focus(1);
            return;
        };
        let typed = self.narrowed_by(input);
        let matches = self.matches(row, input, &typed);
        if matches.is_empty() {
            self.step_focus(1);
            return;
        }
        let next = self
            .completing
            .as_ref()
            .map_or(0, |(_, at)| (at + 1) % matches.len());
        self.buffer = matches[next].clone();
        self.cursor = self.buffer.chars().count();
        self.completing = Some((typed, next));
        // A reference's list follows the completion.
        if matches!(input, Input::Ref { .. }) {
            self.pick = Some(next);
        }
        self.write_buffer(row);
    }

    fn insert(&mut self, row: &Row, character: char) {
        if let Op::Input(input) = row.op
            && input.numeric()
            && !(character.is_ascii_digit() || (character == '-' && self.cursor == 0))
        {
            return;
        }
        self.completing = None;
        self.typed = true;
        self.pick = None;
        let at = byte_index(&self.buffer, self.cursor);
        self.buffer.insert(at, character);
        self.cursor += 1;
        self.write_buffer(row);
    }

    fn erase(&mut self, row: &Row, backwards: bool) {
        self.completing = None;
        self.typed = true;
        self.pick = None;
        if backwards {
            if self.cursor == 0 {
                return;
            }
            self.cursor -= 1;
        } else if self.cursor >= self.buffer.chars().count() {
            return;
        }
        let at = byte_index(&self.buffer, self.cursor);
        self.buffer.remove(at);
        self.write_buffer(row);
    }

    /// Write the buffer through to the value. A number that does not parse
    /// yet (a lone minus) leaves the value as it was.
    fn write_buffer(&mut self, row: &Row) {
        let Op::Input(input) = row.op else { return };
        if input == Input::MapKey {
            self.rename_entry(row);
            return;
        }
        let value = if input.numeric() {
            match self.buffer.parse::<i64>() {
                Ok(number) => Value::from(number),
                Err(_) if self.buffer.is_empty() && input == Input::OptInt => Value::Null,
                Err(_) if self.buffer.is_empty() => Value::from(0),
                Err(_) => return,
            }
        } else if self.buffer.is_empty() && input.nullable() {
            Value::Null
        } else {
            Value::String(self.buffer.clone())
        };
        *get_mut(&mut self.value, &row.path) = value;
    }

    fn rename_entry(&mut self, row: &Row) {
        let Some(Item {
            owner,
            kind: ItemKind::Map(old),
            ..
        }) = &row.item
        else {
            return;
        };
        let new = self.buffer.clone();
        let Value::Object(map) = get_mut(&mut self.value, owner) else {
            return;
        };
        if new.is_empty() || (new != *old && map.contains_key(&new)) {
            return;
        }
        if let Some(entry) = map.remove(old) {
            map.insert(new.clone(), entry);
        }
        // Entries stay in key order, so the renamed one may have moved.
        let rows = self.rows();
        if let Some(at) = rows.iter().position(|candidate| {
            matches!(
                &candidate.item,
                Some(Item { kind: ItemKind::Map(name), owner: other, .. })
                    if *name == new && other == owner_path(row)
            ) && matches!(candidate.op, Op::Input(Input::MapKey))
        }) {
            self.focus = at;
        }
    }

    fn arrow(&mut self, row: &Row, delta: isize) {
        match &row.op {
            Op::Input(_) => {
                let length = self.buffer.chars().count() as isize;
                self.cursor = (self.cursor as isize + delta).clamp(0, length) as usize;
            }
            Op::Choice(options) => self.cycle_choice(row, options, delta),
            Op::Tag { node } => self.cycle_tag(row, *node, delta),
            Op::Toggle(_) | Op::Presence { .. } | Op::Flag(_) if (delta > 0) != self.is_on(row) => {
                self.activate(row, false);
            }
            _ => {}
        }
    }

    fn is_on(&self, row: &Row) -> bool {
        match &row.op {
            Op::Toggle(default) => get(&self.value, &row.path).as_bool().unwrap_or(*default),
            Op::Presence { .. } => !get(&self.value, &row.path).is_null(),
            Op::Flag(option) => get(&self.value, &row.path)
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(option))),
            _ => false,
        }
    }

    fn cycle_choice(&mut self, row: &Row, options: &'static [&'static str], delta: isize) {
        let current = get(&self.value, &row.path)
            .as_str()
            .and_then(|text| options.iter().position(|option| *option == text));
        let next = cycle(current, options.len(), delta);
        *get_mut(&mut self.value, &row.path) = Value::from(options[next]);
    }

    fn cycle_tag(&mut self, row: &Row, node: Node, delta: isize) {
        let Node::Union { tag, variants, .. } = node else {
            return;
        };
        let current_value = get(&self.value, &row.path).clone();
        let current = current_value
            .get(tag)
            .and_then(Value::as_str)
            .and_then(|name| variants.iter().position(|variant| variant.name == name));
        let next = cycle(current, variants.len(), delta);
        *get_mut(&mut self.value, &row.path) = switch_variant(&current_value, tag, &variants[next]);
        self.refocus(row);
    }

    /// Enter and Space: flip a switch, add to a list, or move on.
    fn activate(&mut self, row: &Row, advance: bool) {
        match &row.op {
            Op::Toggle(_) => {
                let on = self.is_on(row);
                *get_mut(&mut self.value, &row.path) = Value::Bool(!on);
            }
            Op::Choice(options) => self.cycle_choice(row, options, 1),
            Op::Tag { node } => self.cycle_tag(row, *node, 1),
            Op::Presence { node } => {
                let target = get_mut(&mut self.value, &row.path);
                *target = if target.is_null() {
                    default_for(node, true)
                } else {
                    Value::Null
                };
                self.refocus(row);
            }
            Op::Flag(option) => {
                let target = get_mut(&mut self.value, &row.path);
                if !target.is_array() {
                    *target = json!([]);
                }
                let items = target.as_array_mut().expect("just made an array");
                if let Some(at) = items.iter().position(|item| item.as_str() == Some(option)) {
                    items.remove(at);
                } else {
                    items.push(Value::from(*option));
                }
            }
            Op::Add { node } => self.add(row, *node),
            Op::Input(_) if advance => self.step_focus(1),
            _ => {}
        }
    }

    /// After a structural change, keep the focus on the same row.
    fn refocus(&mut self, row: &Row) {
        let rows = self.rows();
        self.focus = rows
            .iter()
            .position(|candidate| {
                candidate.path == row.path
                    && std::mem::discriminant(&candidate.op) == std::mem::discriminant(&row.op)
            })
            .unwrap_or(self.focus.min(rows.len().saturating_sub(1)));
        self.load_buffer(&rows);
    }

    fn add(&mut self, row: &Row, node: Node) {
        if matches!(node, Node::Chain) {
            let chain = get_mut(&mut self.value, &row.path);
            let steps = chain
                .as_object_mut()
                .map(|chain| chain.entry("steps").or_insert_with(|| json!([])));
            if let Some(Value::Array(steps)) = steps {
                steps.push(json!({
                    "edge": default_for(&Node::Object(EDGE), true),
                    "candidate": default_for(&Node::Object(CANDIDATE), true),
                }));
            }
            self.after_add(row);
            return;
        }
        if let Node::Map(item) = node {
            let target = get_mut(&mut self.value, &row.path);
            if !target.is_object() {
                *target = json!({});
            }
            let map = target.as_object_mut().expect("just made an object");
            let name = (1..)
                .map(|n| format!("name-{n}"))
                .find(|name| !map.contains_key(name))
                .expect("an unused name exists");
            map.insert(name, default_for(item, true));
            self.after_add(row);
            return;
        }
        if let Node::List(item) = node {
            let target = get_mut(&mut self.value, &row.path);
            if !target.is_array() {
                *target = json!([]);
            }
            target
                .as_array_mut()
                .expect("just made an array")
                .push(default_for(item, true));
            self.after_add(row);
        }
    }

    /// An addition leaves the focus on the new item's first field.
    fn after_add(&mut self, row: &Row) {
        let rows = self.rows();
        let at = rows
            .iter()
            .position(|candidate| {
                candidate.path == row.path && matches!(candidate.op, Op::Add { .. })
            })
            .unwrap_or(0);
        // The new item's rows sit just above the add row.
        let first_of_new = rows[..at]
            .iter()
            .rposition(|candidate| {
                candidate
                    .item
                    .as_ref()
                    .is_some_and(|item| item.owner == row.path && item.index + 1 == item.len)
                    && matches!(candidate.op, Op::ItemHeader | Op::Input(_))
            })
            .unwrap_or(at.saturating_sub(1));
        self.focus = rows[first_of_new..at]
            .iter()
            .position(Row::focusable)
            .map_or(first_of_new, |offset| first_of_new + offset);
        self.load_buffer(&rows);
    }

    fn remove_item(&mut self, row: &Row) {
        let Some(item) = &row.item else { return };
        match &item.kind {
            ItemKind::List => {
                if let Value::Array(items) = get_mut(&mut self.value, &item.owner)
                    && item.index < items.len()
                {
                    items.remove(item.index);
                }
            }
            ItemKind::Map(name) => {
                if let Value::Object(map) = get_mut(&mut self.value, &item.owner) {
                    map.remove(name);
                }
            }
            ItemKind::Chain => {
                if item.len <= 1 {
                    self.note = Some("a route needs at least one candidate".to_owned());
                    return;
                }
                let chain = get_mut(&mut self.value, &item.owner);
                let Some(steps) = chain.get("steps").and_then(Value::as_array).cloned() else {
                    return;
                };
                let mut steps = steps;
                if item.index == 0 {
                    let promoted = steps.remove(0)["candidate"].clone();
                    chain["first"] = promoted;
                } else {
                    steps.remove(item.index - 1);
                }
                chain["steps"] = Value::Array(steps);
            }
        }
        let rows = self.rows();
        self.focus = self.focus.min(rows.len().saturating_sub(1));
        while self.focus > 0 && !rows[self.focus].focusable() {
            self.focus -= 1;
        }
        self.load_buffer(&rows);
    }

    /// Move an item one place. A route's candidates move while every edge
    /// keeps its position: the first candidate has no edge into it, so one
    /// moved to or from the front cannot carry an edge with it, and every
    /// step always keeps the edge the daemon's step record requires.
    fn move_item(&mut self, row: &Row, delta: isize) {
        let Some(item) = &row.item else { return };
        let to = item.index.saturating_add_signed(delta);
        if to >= item.len || to == item.index {
            return;
        }
        match &item.kind {
            ItemKind::List => {
                if let Value::Array(items) = get_mut(&mut self.value, &item.owner) {
                    items.swap(item.index, to);
                }
            }
            ItemKind::Map(_) => return,
            ItemKind::Chain => {
                let chain = get_mut(&mut self.value, &item.owner);
                let mut candidates = vec![chain["first"].clone()];
                let steps = chain["steps"].as_array().cloned().unwrap_or_default();
                let mut edges = Vec::new();
                for step in &steps {
                    edges.push(step["edge"].clone());
                    candidates.push(step["candidate"].clone());
                }
                candidates.swap(item.index, to);
                let mut candidates = candidates.into_iter();
                chain["first"] = candidates.next().unwrap_or(Value::Null);
                chain["steps"] = Value::Array(
                    edges
                        .into_iter()
                        .zip(candidates)
                        .map(|(edge, candidate)| json!({"edge": edge, "candidate": candidate}))
                        .collect(),
                );
            }
        }
        // Follow the moved item: its header row now sits at the other index.
        let rows = self.rows();
        let moved = rows.iter().position(|candidate| {
            candidate
                .item
                .as_ref()
                .is_some_and(|other| other.owner == item.owner && other.index == to)
                && matches!(candidate.op, Op::ItemHeader | Op::Input(_))
        });
        if let Some(moved) = moved {
            self.focus = moved;
            self.load_buffer(&rows);
        }
    }
}

/// Whether a key would change the focused field, as opposed to moving the
/// cursor or the focus.
fn edits(event: &KeyEvent, row: &Row) -> bool {
    let plain = !event
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match event.code {
        KeyCode::Char(_) => plain,
        KeyCode::Backspace | KeyCode::Delete => true,
        KeyCode::Left | KeyCode::Right | KeyCode::Enter => !row.text_like() && plain,
        _ => false,
    }
}

fn owner_path(row: &Row) -> &[Seg] {
    row.item.as_ref().map_or(&[], |item| &item.owner)
}

fn cycle(current: Option<usize>, length: usize, delta: isize) -> usize {
    match current {
        Some(current) => (current as isize + delta).rem_euclid(length as isize) as usize,
        None => 0,
    }
}

fn byte_index(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(index, _)| index)
}

fn tag_name(node: &Node) -> Option<&'static str> {
    match node {
        Node::Union { tag, .. } => Some(tag),
        _ => None,
    }
}

fn get<'a>(value: &'a Value, path: &[Seg]) -> &'a Value {
    let mut at = value;
    for seg in path {
        at = match seg {
            Seg::Key(name) => at.get(name),
            Seg::Index(index) => at.get(index),
        }
        .unwrap_or(&Value::Null);
    }
    at
}

/// The value at `path`, made if it is not there: objects and arrays are
/// grown as the path needs them.
fn get_mut<'a>(value: &'a mut Value, path: &[Seg]) -> &'a mut Value {
    let mut at = value;
    for seg in path {
        at = match seg {
            Seg::Key(name) => {
                if !at.is_object() {
                    *at = Value::Object(Map::new());
                }
                at.as_object_mut()
                    .expect("made an object")
                    .entry(name.clone())
                    .or_insert(Value::Null)
            }
            Seg::Index(index) => {
                if !at.is_array() {
                    *at = Value::Array(Vec::new());
                }
                let items = at.as_array_mut().expect("made an array");
                while items.len() <= *index {
                    items.push(Value::Null);
                }
                &mut items[*index]
            }
        };
    }
    at
}

/// The value a new instance of `node` starts at. `present` makes an optional
/// group or union exist rather than be absent.
fn default_for(node: &Node, present: bool) -> Value {
    match node {
        Node::Text | Node::Binding | Node::Model => Value::from(""),
        Node::OptText | Node::OptInt => Value::Null,
        Node::Int => Value::from(0),
        Node::Bool(on) => Value::Bool(*on),
        Node::Choice(options) => Value::from(options[0]),
        Node::Ref { optional: true, .. } => Value::Null,
        Node::Ref { .. } => Value::from(""),
        Node::Object(fields) => object_of(fields),
        Node::OptObject(fields) => {
            if present {
                object_of(fields)
            } else {
                Value::Null
            }
        }
        Node::Union {
            tag,
            variants,
            optional,
        } => {
            if *optional && !present {
                Value::Null
            } else {
                switch_variant(&Value::Null, tag, &variants[0])
            }
        }
        Node::List(_) | Node::Flags(_) => json!([]),
        Node::Map(_) => json!({}),
        Node::Chain => json!({
            "first": object_of(CANDIDATE),
            "steps": [],
        }),
    }
}

/// The argument a parameter starts with: the model the client asked for,
/// for the parameter reserved for it, and otherwise a value to fill in.
fn argument_for(parameter: &str) -> Value {
    if parameter == REQUESTED_MODEL_PARAMETER {
        json!({ "kind": "requested_model" })
    } else {
        json!({ "kind": "literal", "value": "" })
    }
}

fn object_of(fields: &[Field]) -> Value {
    let mut map = Map::new();
    for field in fields {
        let value = match field.node {
            Node::Ref { optional: true, .. } | Node::OptObject(_) => Value::Null,
            ref node => default_for(node, false),
        };
        map.insert(field.key.to_owned(), value);
    }
    Value::Object(map)
}

/// The union as `variant`, keeping the fields it shares with what it was: a
/// value of the same JSON type under the same key carries over, so switching
/// a matcher from glob to regex keeps its pattern.
fn switch_variant(old: &Value, tag: &str, variant: &Variant) -> Value {
    let mut map = Map::new();
    map.insert(tag.to_owned(), Value::from(variant.name));
    for field in variant.fields {
        let fresh = match field.node {
            Node::Ref { optional: true, .. } | Node::OptObject(_) => Value::Null,
            ref node => default_for(node, false),
        };
        let kept = old.get(field.key).filter(|existing| {
            std::mem::discriminant(*existing) == std::mem::discriminant(&fresh)
                && !existing.is_null()
        });
        map.insert(field.key.to_owned(), kept.cloned().unwrap_or(fresh));
    }
    Value::Object(map)
}

fn walk(
    node: &Node,
    label: &str,
    path: Vec<Seg>,
    depth: usize,
    value: &Value,
    rows: &mut Vec<Row>,
) {
    let current = get(value, &path);
    let row = |op: Op| Row {
        path: path.clone(),
        depth,
        label: label.to_owned(),
        op,
        item: None,
    };
    match node {
        Node::Text => rows.push(row(Op::Input(Input::Text))),
        Node::OptText => rows.push(row(Op::Input(Input::OptText))),
        Node::Int => rows.push(row(Op::Input(Input::Int))),
        Node::OptInt => rows.push(row(Op::Input(Input::OptInt))),
        Node::Binding => rows.push(row(Op::Input(Input::Binding))),
        Node::Model => rows.push(row(Op::Input(Input::Model))),
        Node::Ref { kind, optional } => rows.push(row(Op::Input(Input::Ref {
            kind,
            optional: *optional,
        }))),
        Node::Bool(default) => rows.push(row(Op::Toggle(*default))),
        Node::Choice(options) => rows.push(row(Op::Choice(options))),
        Node::Object(fields) => {
            rows.push(row(Op::Heading));
            walk_fields(fields, &path, depth + 1, value, rows);
        }
        Node::OptObject(fields) => {
            rows.push(row(Op::Presence { node: *node }));
            if !current.is_null() {
                walk_fields(fields, &path, depth + 1, value, rows);
            }
        }
        Node::Union {
            variants, optional, ..
        } => {
            if *optional {
                rows.push(row(Op::Presence { node: *node }));
                if current.is_null() {
                    return;
                }
            } else {
                rows.push(row(Op::Heading));
            }
            rows.push(Row {
                label: "kind".to_owned(),
                depth: depth + 1,
                ..row(Op::Tag { node: *node })
            });
            let tag = tag_name(node).unwrap_or("kind");
            let name = current.get(tag).and_then(Value::as_str);
            if let Some(variant) = variants.iter().find(|variant| Some(variant.name) == name) {
                walk_fields(variant.fields, &path, depth + 1, value, rows);
            }
        }
        Node::List(item) => {
            rows.push(row(Op::Heading));
            let length = current.as_array().map_or(0, Vec::len);
            for index in 0..length {
                let mut item_path = path.clone();
                item_path.push(Seg::Index(index));
                let item_info = Item {
                    owner: path.clone(),
                    index,
                    len: length,
                    kind: ItemKind::List,
                };
                walk_item(
                    item,
                    &format!("{} {}", singular_label(label), index + 1),
                    item_path,
                    depth + 1,
                    value,
                    item_info,
                    rows,
                );
            }
            rows.push(Row {
                label: singular_label(label),
                depth: depth + 1,
                ..row(Op::Add { node: *node })
            });
        }
        Node::Flags(options) => {
            rows.push(row(Op::Heading));
            for option in *options {
                rows.push(Row {
                    label: (*option).to_owned(),
                    depth: depth + 1,
                    ..row(Op::Flag(option))
                });
            }
        }
        Node::Map(item) => {
            rows.push(row(Op::Heading));
            let names: Vec<String> = current
                .as_object()
                .map(|map| map.keys().cloned().collect())
                .unwrap_or_default();
            let length = names.len();
            for (index, name) in names.into_iter().enumerate() {
                let mut item_path = path.clone();
                item_path.push(Seg::Key(name.clone()));
                rows.push(Row {
                    path: item_path.clone(),
                    depth: depth + 1,
                    label: "name".to_owned(),
                    op: Op::Input(Input::MapKey),
                    item: Some(Item {
                        owner: path.clone(),
                        index,
                        len: length,
                        kind: ItemKind::Map(name),
                    }),
                });
                // The entry's controls sit on its name row, so the value's own
                // rows carry none.
                walk(item, "value", item_path, depth + 2, value, rows);
            }
            rows.push(Row {
                label: "argument".to_owned(),
                depth: depth + 1,
                ..row(Op::Add { node: *node })
            });
        }
        Node::Chain => walk_chain(&path, depth, value, rows),
    }
}

fn walk_fields(fields: &[Field], path: &[Seg], depth: usize, value: &Value, rows: &mut Vec<Row>) {
    for field in fields {
        let mut field_path = path.to_vec();
        field_path.push(key(field.key));
        walk(&field.node, field.label, field_path, depth, value, rows);
    }
}

/// A list or map item. A scalar item is one row that carries the item's
/// controls; a compound one gets a header row that does.
fn walk_item(
    node: &Node,
    label: &str,
    path: Vec<Seg>,
    depth: usize,
    value: &Value,
    item: Item,
    rows: &mut Vec<Row>,
) {
    let scalar = matches!(
        node,
        Node::Text
            | Node::OptText
            | Node::Int
            | Node::OptInt
            | Node::Binding
            | Node::Model
            | Node::Ref { .. }
            | Node::Bool(_)
            | Node::Choice(_)
    );
    if scalar {
        let before = rows.len();
        walk(node, label, path, depth, value, rows);
        if let Some(row) = rows.get_mut(before) {
            row.item = Some(item);
        }
        return;
    }
    rows.push(Row {
        path: path.clone(),
        depth,
        label: label.to_owned(),
        op: Op::ItemHeader,
        item: Some(item),
    });
    // A compound item's own heading would repeat its header.
    let before = rows.len();
    walk(node, "", path, depth + 1, value, rows);
    if rows
        .get(before)
        .is_some_and(|row| matches!(row.op, Op::Heading) && row.label.is_empty())
    {
        rows.remove(before);
    }
}

/// A route's candidates: each candidate's header and fields, with the edge
/// into every candidate after the first between them.
fn walk_chain(path: &[Seg], depth: usize, value: &Value, rows: &mut Vec<Row>) {
    let chain = get(value, path);
    let steps = chain
        .get("steps")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let length = 1 + steps;
    rows.push(Row {
        path: path.to_vec(),
        depth,
        label: "candidates".to_owned(),
        op: Op::Heading,
        item: None,
    });
    for index in 0..length {
        let mut base = path.to_vec();
        let candidate_path = if index == 0 {
            base.push(key("first"));
            base
        } else {
            base.push(key("steps"));
            base.push(Seg::Index(index - 1));
            base.push(key("candidate"));
            base
        };
        if index > 0 {
            let mut edge_path = path.to_vec();
            edge_path.push(key("steps"));
            edge_path.push(Seg::Index(index - 1));
            edge_path.push(key("edge"));
            rows.push(Row {
                path: edge_path.clone(),
                depth: depth + 1,
                label: format!("fallback from candidate {} to {}", index, index + 1),
                op: Op::Heading,
                item: None,
            });
            walk_fields(EDGE, &edge_path, depth + 2, value, rows);
        }
        rows.push(Row {
            path: candidate_path.clone(),
            depth: depth + 1,
            label: format!("candidate {}", index + 1),
            op: Op::ItemHeader,
            item: Some(Item {
                owner: path.to_vec(),
                index,
                len: length,
                kind: ItemKind::Chain,
            }),
        });
        walk_fields(CANDIDATE, &candidate_path, depth + 2, value, rows);
    }
    rows.push(Row {
        path: path.to_vec(),
        depth: depth + 1,
        label: "candidate".to_owned(),
        op: Op::Add { node: Node::Chain },
        item: None,
    });
}

/// "health circuits" is a list of "health circuit".
fn singular_label(label: &str) -> String {
    let label = label.trim();
    if let Some(stem) = label.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = label.strip_suffix('s') {
        stem.to_owned()
    } else {
        label.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tui::routing::template::template;

    fn press(form: &mut Form, code: KeyCode) -> Outcome {
        form.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(form: &mut Form, text: &str) {
        for character in text.chars() {
            press(form, KeyCode::Char(character));
        }
    }

    fn focus_label(form: &mut Form, label: &str) {
        let rows = form.rows();
        let at = rows
            .iter()
            .position(|row| row.focusable() && row.label == label)
            .unwrap_or_else(|| panic!("no field labelled {label:?}"));
        form.set_focus(at);
    }

    fn record(kind: &'static str) -> Form {
        Form::new(
            Purpose::Record { kind, adding: true },
            template(kind, Some("route-id")),
            Context::default(),
        )
    }

    /// Saving a form that was not edited gives back the template's record,
    /// whole: nothing the schema walks adds, drops or reorders a field the
    /// daemon takes.
    #[test]
    fn an_unedited_form_saves_the_record_it_was_given() {
        for kind in [
            "presentations",
            "routes",
            "defaults",
            "rewrites",
            "classifiers",
            "upgrades",
            "compaction",
        ] {
            let form = record(kind);
            assert_eq!(*form.value(), template(kind, Some("route-id")), "{kind}");
        }
    }

    /// Every key a template carries has a field in the form, so a field the
    /// daemon takes cannot be missing from what the form shows.
    #[test]
    fn every_key_of_every_template_has_a_field() {
        for kind in [
            "presentations",
            "routes",
            "defaults",
            "rewrites",
            "classifiers",
            "upgrades",
            "compaction",
        ] {
            let form = record(kind);
            let rows = form.rows();
            for name in form.value().as_object().expect("an object").keys() {
                // A rewrite's id is made for it, not asked for.
                if (kind, name.as_str()) == ("rewrites", "id") {
                    continue;
                }
                assert!(
                    rows.iter().any(|row| row.path.first() == Some(&key(name))),
                    "{kind}: no field for {name}"
                );
            }
        }
    }

    #[test]
    fn every_kind_has_fields_to_edit() {
        for kind in [
            "presentations",
            "routes",
            "defaults",
            "rewrites",
            "classifiers",
            "upgrades",
            "compaction",
        ] {
            assert!(
                record(kind).rows().iter().any(Row::focusable),
                "{kind} has no field"
            );
        }
    }

    #[test]
    fn typing_edits_the_focused_text_and_the_cursor_moves() {
        let mut form = record("classifiers");
        focus_label(&mut form, "id");
        // The cursor starts at the end of "new-classifier".
        type_text(&mut form, "-x");
        assert_eq!(form.value()["id"], "new-classifier-x");
        press(&mut form, KeyCode::Home);
        press(&mut form, KeyCode::Delete);
        assert_eq!(form.value()["id"], "ew-classifier-x");
        press(&mut form, KeyCode::End);
        press(&mut form, KeyCode::Backspace);
        assert_eq!(form.value()["id"], "ew-classifier-");
    }

    /// A rewrite's form has no id to fill in: a new one is named after what
    /// it matches and where it sends, as those change, unlike any other.
    #[test]
    fn a_new_rewrite_is_named_for_it() {
        let mut context = Context::default();
        context
            .ids
            .insert("rewrites", vec!["model-name-to-fast".to_owned()]);
        let mut form = Form::new(
            Purpose::Record {
                kind: "rewrites",
                adding: true,
            },
            template("rewrites", Some("fast")),
            context,
        );
        assert!(form.rows().iter().all(|row| row.label != "id"));
        assert_eq!(form.value()["id"], "model-name-to-fast-2");
        focus_label(&mut form, "value");
        for _ in 0.."model-name".len() {
            press(&mut form, KeyCode::Backspace);
        }
        type_text(&mut form, "claude-opus");
        assert_eq!(form.value()["id"], "claude-opus-to-fast");
        focus_label(&mut form, "route");
        type_text(&mut form, "er");
        assert_eq!(form.value()["id"], "claude-opus-to-faster");
    }

    /// Provenance and catch counts are kept by a rewrite's id, so an edit
    /// never changes it, whatever else does.
    #[test]
    fn an_edited_rewrite_keeps_its_id() {
        let mut value = template("rewrites", Some("fast"));
        value["id"] = Value::from("chosen-long-ago");
        let mut form = Form::new(
            Purpose::Record {
                kind: "rewrites",
                adding: false,
            },
            value,
            Context::default(),
        );
        assert_eq!(form.value()["id"], "chosen-long-ago");
        focus_label(&mut form, "value");
        type_text(&mut form, "-2");
        focus_label(&mut form, "route");
        type_text(&mut form, "er");
        assert_eq!(form.value()["model_matcher"]["value"], "model-name-2");
        assert_eq!(form.value()["id"], "chosen-long-ago");
    }

    #[test]
    fn a_number_accepts_digits_and_an_optional_count_can_be_cleared() {
        let mut form = record("rewrites");
        focus_label(&mut form, "priority");
        type_text(&mut form, "ab7");
        assert_eq!(form.value()["priority"], 7);
        press(&mut form, KeyCode::Backspace);
        assert_eq!(form.value()["priority"], 0);

        let mut upgrade = record("upgrades");
        focus_label(&mut upgrade, "classifier");
        press(&mut upgrade, KeyCode::Backspace);
        assert_eq!(upgrade.value()["classifier_id"], "new-classifie");
    }

    #[test]
    fn a_choice_cycles_through_the_values_the_daemon_accepts() {
        let mut form = record("routes");
        focus_label(&mut form, "lane transition");
        assert_eq!(form.value()["lane_transition"], "move_when_cold");
        press(&mut form, KeyCode::Right);
        assert_eq!(form.value()["lane_transition"], "allow_immediate");
        press(&mut form, KeyCode::Right);
        assert_eq!(form.value()["lane_transition"], "preserve_pinned");
        press(&mut form, KeyCode::Left);
        assert_eq!(form.value()["lane_transition"], "allow_immediate");
    }

    #[test]
    fn a_route_defaults_to_quota_fallback_and_can_opt_out() {
        let mut form = record("routes");
        focus_label(&mut form, "fall back on quota stop");
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(form.value()["fallback_on_quota_stop"], false);
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(form.value()["fallback_on_quota_stop"], true);
    }

    #[test]
    fn a_route_can_be_set_to_honour_server_safeguards_and_back() {
        let mut form = record("routes");
        focus_label(&mut form, "honours server safeguards");
        assert!(form.value().get("honours_server_safeguards").is_none());
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(form.value()["honours_server_safeguards"], true);
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(form.value()["honours_server_safeguards"], false);
    }

    /// Switching a union's kind rebuilds its fields and keeps the ones the
    /// two kinds share.
    #[test]
    fn switching_a_matcher_kind_keeps_the_pattern() {
        let mut form = record("rewrites");
        let rows = form.rows();
        let kind = rows
            .iter()
            .position(|row| {
                matches!(&row.op, Op::Tag { .. }) && row.path == vec![key("model_matcher")]
            })
            .expect("a matcher kind row");
        form.set_focus(kind);
        assert_eq!(form.value()["model_matcher"]["kind"], "exact");
        press(&mut form, KeyCode::Right);
        assert_eq!(
            form.value()["model_matcher"],
            json!({"kind": "glob", "value": "model-name"})
        );
        press(&mut form, KeyCode::Right);
        assert_eq!(form.value()["model_matcher"]["kind"], "regex");
        assert_eq!(form.value()["model_matcher"]["value"], "model-name");
    }

    #[test]
    fn switching_a_presentation_source_gives_the_new_kinds_fields() {
        let mut form = record("presentations");
        let rows = form.rows();
        let kind = rows
            .iter()
            .position(|row| matches!(&row.op, Op::Tag { .. }) && row.path == vec![key("source")])
            .expect("a source kind row");
        form.set_focus(kind);
        press(&mut form, KeyCode::Right);
        assert_eq!(form.value()["source"]["kind"], "offer_selector");
        assert!(form.value()["source"]["selector"]["ordering"].is_object());
        press(&mut form, KeyCode::Right);
        assert_eq!(
            form.value()["source"],
            json!({"kind": "virtual", "target": {"route_id": "", "parameters": {}}})
        );
        // Back to an exact offer: its binding and model start empty again.
        press(&mut form, KeyCode::Right);
        assert_eq!(form.value()["source"]["kind"], "exact_offer");
        assert_eq!(form.value()["source"]["model_id"], "");
    }

    #[test]
    fn flags_toggle_a_failure_in_and_out_of_a_list() {
        let mut form = record("routes");
        press(&mut form, KeyCode::Down);
        // Add a second candidate, which brings an edge with its flags.
        focus_label(&mut form, "candidate");
        press(&mut form, KeyCode::Enter);
        focus_label(&mut form, "rate_limit");
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(
            form.value()["chain"]["steps"][0]["edge"]["post_send"],
            json!(["rate_limit"])
        );
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(
            form.value()["chain"]["steps"][0]["edge"]["post_send"],
            json!([])
        );
    }

    #[test]
    fn candidates_are_added_removed_and_reordered_with_edges_in_place() {
        let mut form = record("routes");
        focus_label(&mut form, "candidate");
        press(&mut form, KeyCode::Enter);
        // Adding leaves the focus on the new candidate, so go back to add.
        focus_label(&mut form, "candidate");
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.value()["chain"]["steps"].as_array().unwrap().len(), 2);
        // Name the three candidates a, b, c and give the edges distinct
        // consent so a moved edge would show.
        for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
            let path = match index {
                0 => vec![key("chain"), key("first"), key("id")],
                n => vec![
                    key("chain"),
                    key("steps"),
                    Seg::Index(n - 1),
                    key("candidate"),
                    key("id"),
                ],
            };
            *get_mut(&mut form.value, &path) = Value::from(name);
        }
        form.value["chain"]["steps"][0]["edge"]["billed_boundary"] = Value::from("allow");

        // Move candidate b (index 1) to the front.
        let rows = form.rows();
        let header = rows
            .iter()
            .position(|row| matches!(row.op, Op::ItemHeader) && row.label == "candidate 2")
            .unwrap();
        form.set_focus(header);
        form.key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(form.value()["chain"]["first"]["id"], "b");
        assert_eq!(form.value()["chain"]["steps"][0]["candidate"]["id"], "a");
        assert_eq!(form.value()["chain"]["steps"][1]["candidate"]["id"], "c");
        // The edge into the second slot stayed in the second slot.
        assert_eq!(
            form.value()["chain"]["steps"][0]["edge"]["billed_boundary"],
            "allow"
        );

        // Removing the first promotes the next.
        let rows = form.rows();
        let header = rows
            .iter()
            .position(|row| matches!(row.op, Op::ItemHeader) && row.label == "candidate 1")
            .unwrap();
        form.set_focus(header);
        form.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(form.value()["chain"]["first"]["id"], "a");
        assert_eq!(form.value()["chain"]["steps"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn the_last_candidate_cannot_be_removed() {
        let mut form = record("routes");
        let rows = form.rows();
        let header = rows
            .iter()
            .position(|row| matches!(row.op, Op::ItemHeader))
            .unwrap();
        form.set_focus(header);
        form.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(form.value()["chain"]["first"]["id"], "new-candidate");
        assert!(
            form.note()
                .is_some_and(|note| note.contains("at least one"))
        );
    }

    fn offered() -> Context {
        Context {
            bindings: vec![
                "anthropic_sub.anthropic_messages".to_owned(),
                "codex_sub.codex_responses".to_owned(),
            ],
            offers: vec![
                ("codex_sub.codex_responses".to_owned(), "gpt-one".to_owned()),
                ("codex_sub.codex_responses".to_owned(), "gpt-two".to_owned()),
                (
                    "anthropic_sub.anthropic_messages".to_owned(),
                    "claude-x".to_owned(),
                ),
            ],
            ..Context::default()
        }
    }

    #[test]
    fn a_binding_completes_by_search_and_cycles_with_tab() {
        let mut form = Form::new(
            Purpose::Record {
                kind: "classifiers",
                adding: true,
            },
            template("classifiers", None),
            offered(),
        );
        focus_label(&mut form, "binding");
        for _ in 0..40 {
            press(&mut form, KeyCode::Backspace);
        }
        type_text(&mut form, "codex");
        assert!(
            form.lines()
                .iter()
                .any(|line| line.text.trim() == "Tab: codex_sub.codex_responses"),
            "{:?}",
            form.lines()
        );
        press(&mut form, KeyCode::Tab);
        assert_eq!(form.value()["binding_id"], "codex_sub.codex_responses");
        // A second Tab wraps within the matches rather than moving on.
        press(&mut form, KeyCode::Tab);
        assert_eq!(form.value()["binding_id"], "codex_sub.codex_responses");
    }

    #[test]
    fn a_model_completes_against_its_own_bindings_offers() {
        let mut form = Form::new(
            Purpose::Record {
                kind: "presentations",
                adding: true,
            },
            json!({
                "id": "p", "slug": "s", "enabled": true,
                "scope": {"kind": "protocol", "protocol": "openai_responses"},
                "source": {"kind": "exact_offer",
                           "binding_id": "codex_sub.codex_responses", "model_id": ""},
            }),
            offered(),
        );
        focus_label(&mut form, "model");
        assert!(
            form.lines()
                .iter()
                .any(|line| line.text.trim() == "Tab: gpt-one | gpt-two"),
            "{:?}",
            form.lines()
        );
        type_text(&mut form, "two");
        press(&mut form, KeyCode::Tab);
        assert_eq!(form.value()["source"]["model_id"], "gpt-two");
    }

    /// A value the catalogues do not offer is kept as typed and marked, so a
    /// model that is not fetched yet can still be named.
    #[test]
    fn a_typed_value_that_is_not_offered_is_kept_and_marked() {
        let mut form = Form::new(
            Purpose::Record {
                kind: "presentations",
                adding: true,
            },
            json!({
                "id": "p", "slug": "s", "enabled": true,
                "scope": {"kind": "protocol", "protocol": "openai_responses"},
                "source": {"kind": "exact_offer",
                           "binding_id": "codex_sub.codex_responses", "model_id": ""},
            }),
            offered(),
        );
        focus_label(&mut form, "model");
        type_text(&mut form, "gpt-three");
        press(&mut form, KeyCode::Down);
        assert_eq!(form.value()["source"]["model_id"], "gpt-three");
        let shown = form
            .lines()
            .into_iter()
            .find(|line| line.text.contains("gpt-three"))
            .expect("the model row");
        assert_eq!(
            shown.notes,
            [(Note::Warning, "the catalogues do not offer this".to_owned())]
        );
    }

    #[test]
    fn a_record_id_completes_from_the_policys_ids() {
        let mut context = Context::default();
        context
            .ids
            .insert("routes", vec!["fast".to_owned(), "slow".to_owned()]);
        let mut form = Form::new(
            Purpose::Record {
                kind: "defaults",
                adding: true,
            },
            template("defaults", None),
            context,
        );
        focus_label(&mut form, "route");
        for _ in 0..10 {
            press(&mut form, KeyCode::Backspace);
        }
        type_text(&mut form, "sl");
        press(&mut form, KeyCode::Tab);
        assert_eq!(form.value()["target"]["route_id"], "slow");
    }

    /// Two routes, each said in a few words.
    fn two_routes() -> Context {
        let mut context = Context::default();
        context
            .ids
            .insert("routes", vec!["fast".to_owned(), "slow".to_owned()]);
        context.about.insert(
            "routes",
            [
                ("fast".to_owned(), "1 candidate · sub".to_owned()),
                ("slow".to_owned(), "2 candidates · sub → api".to_owned()),
            ]
            .into(),
        );
        context
    }

    fn a_default(context: Context) -> Form {
        Form::new(
            Purpose::Record {
                kind: "defaults",
                adding: true,
            },
            template("defaults", Some("fast")),
            context,
        )
    }

    /// The lines under the focused field that list what it can name.
    fn listed(form: &Form) -> Vec<FormLine> {
        form.lines()
            .into_iter()
            .skip_while(|line| !line.focused)
            .skip(1)
            // The list sits deeper than the heading of the field after it.
            .take_while(|line| line.row.is_none() && line.text.starts_with("      "))
            .collect()
    }

    /// A field naming a route lists every route with what it is, though it
    /// already holds one whole id, and a pick from the list is chosen with
    /// enter.
    #[test]
    fn a_reference_lists_the_records_it_can_name_and_one_is_picked() {
        let mut form = a_default(two_routes());
        focus_label(&mut form, "route");
        let list = listed(&form);
        assert_eq!(list.len(), 2, "{list:?}");
        assert!(list[0].text.ends_with("  fast"), "{list:?}");
        assert_eq!(
            list[1].notes,
            [(Note::Reading, "2 candidates · sub → api".to_owned())]
        );
        assert!(list.iter().all(|line| !line.focused), "nothing picked yet");
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Down);
        let list = listed(&form);
        assert!(
            list[1].focused && list[1].text.contains("▸ slow"),
            "{list:?}"
        );
        // Picking is not choosing: the field holds what it held.
        assert_eq!(form.value()["target"]["route_id"], "fast");
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.value()["target"]["route_id"], "slow");
        assert_eq!(form.rows()[form.focus()].label, "route", "it stays");
        assert_eq!(listed(&form).len(), 2, "and lists every route again");
    }

    #[test]
    fn typing_narrows_a_references_list() {
        let mut form = a_default(two_routes());
        focus_label(&mut form, "route");
        for _ in 0.."fast".len() {
            press(&mut form, KeyCode::Backspace);
        }
        type_text(&mut form, "sl");
        let list = listed(&form);
        assert_eq!(list.len(), 1, "{list:?}");
        assert!(list[0].text.ends_with("slow"));
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.value()["target"]["route_id"], "slow");
        // A name no route has is kept as typed, and the list says so.
        type_text(&mut form, "er");
        assert_eq!(form.value()["target"]["route_id"], "slower");
        assert!(listed(&form)[0].text.contains("no route matches"));
    }

    /// The list is rows under the field: up from it is back on the field,
    /// up again the field before, and esc puts a pick down rather than
    /// abandoning the form.
    #[test]
    fn the_arrows_walk_through_a_references_list() {
        let mut form = a_default(two_routes());
        focus_label(&mut form, "route");
        let at = form.focus();
        press(&mut form, KeyCode::Down);
        assert_eq!(press(&mut form, KeyCode::Esc), Outcome::Keep);
        assert!(listed(&form).iter().all(|line| !line.focused));
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Up);
        assert_eq!(form.focus(), at, "back on the field");
        press(&mut form, KeyCode::Up);
        assert!(form.focus() < at, "the field before");
        // Down off the end of the list is the field after.
        form.set_focus(at);
        for _ in 0..3 {
            press(&mut form, KeyCode::Down);
        }
        assert!(form.focus() > at);
        assert_eq!(form.value()["target"]["route_id"], "fast", "nothing chosen");
    }

    #[test]
    fn a_reference_with_nothing_to_name_says_so() {
        let mut form = a_default(Context::default());
        focus_label(&mut form, "route");
        let list = listed(&form);
        assert_eq!(list.len(), 1);
        assert!(list[0].text.contains("no route to name yet"), "{list:?}");
    }

    /// Three routes: one taking the requested model and a tier, one taking
    /// only a tier, and one taking nothing.
    fn routes_with_parameters() -> Context {
        let mut context = Context::default();
        let routes = [
            ("fast", &["requested_model", "tier"][..]),
            ("slow", &["tier"]),
            ("bare", &[]),
        ];
        context.ids.insert(
            "routes",
            routes.iter().map(|(id, _)| (*id).to_owned()).collect(),
        );
        context.parameters = routes
            .iter()
            .map(|(id, declared)| {
                let declared = declared.iter().map(|name| (*name).to_owned()).collect();
                ((*id).to_owned(), declared)
            })
            .collect();
        context
    }

    /// Choose the `nth` route of a reference's list.
    fn choose(form: &mut Form, nth: usize) {
        focus_label(form, "route");
        for _ in 0..=nth {
            press(form, KeyCode::Down);
        }
        press(form, KeyCode::Enter);
    }

    /// A form that opens on a route has an argument for each of its
    /// parameters, the requested model passed through and the rest to fill.
    #[test]
    fn a_reference_opens_with_an_argument_per_parameter_of_its_route() {
        let form = a_default(routes_with_parameters());
        assert_eq!(
            form.value()["target"]["parameters"],
            json!({
                "requested_model": {"kind": "requested_model"},
                "tier": {"kind": "literal", "value": ""},
            })
        );
    }

    /// Choosing another route keeps the arguments it shares with the last
    /// one and drops those it does not declare.
    #[test]
    fn choosing_a_route_fills_its_arguments_and_keeps_the_shared_ones() {
        let mut form = a_default(routes_with_parameters());
        form.value["target"]["parameters"]["tier"]["value"] = Value::from("gold");
        choose(&mut form, 1);
        assert_eq!(form.value()["target"]["route_id"], "slow");
        assert_eq!(
            form.value()["target"]["parameters"],
            json!({"tier": {"kind": "literal", "value": "gold"}})
        );
        choose(&mut form, 2);
        assert_eq!(form.value()["target"]["parameters"], json!({}));
        choose(&mut form, 0);
        assert_eq!(
            form.value()["target"]["parameters"],
            json!({
                "requested_model": {"kind": "requested_model"},
                "tier": {"kind": "literal", "value": ""},
            })
        );
    }

    /// A route being typed is not one yet: its arguments stay until it
    /// names one, and an argument added by hand stays while the route is
    /// the same.
    #[test]
    fn arguments_change_only_when_the_route_does() {
        let mut form = a_default(routes_with_parameters());
        focus_label(&mut form, "route");
        for _ in 0.."fast".len() {
            press(&mut form, KeyCode::Backspace);
        }
        type_text(&mut form, "slo");
        assert_eq!(
            form.value()["target"]["parameters"]["requested_model"]["kind"],
            "requested_model"
        );
        type_text(&mut form, "w");
        assert_eq!(
            form.value()["target"]["parameters"],
            json!({"tier": {"kind": "literal", "value": ""}})
        );
        focus_label(&mut form, "argument");
        press(&mut form, KeyCode::Enter);
        assert_eq!(
            form.value()["target"]["parameters"]
                .as_object()
                .map(Map::len),
            Some(2),
            "an argument added by hand is kept"
        );
    }

    /// A rewrite and a presentation's route fill their arguments the same.
    #[test]
    fn every_reference_fills_its_arguments() {
        let rewrite = Form::new(
            Purpose::Record {
                kind: "rewrites",
                adding: true,
            },
            template("rewrites", Some("slow")),
            routes_with_parameters(),
        );
        assert_eq!(
            rewrite.value()["target"]["parameters"],
            json!({"tier": {"kind": "literal", "value": ""}})
        );
        let mut presentation = Form::new(
            Purpose::Record {
                kind: "presentations",
                adding: true,
            },
            template("presentations", None),
            routes_with_parameters(),
        );
        let rows = presentation.rows();
        let kind = rows
            .iter()
            .position(|row| matches!(&row.op, Op::Tag { .. }) && row.path == vec![key("source")])
            .expect("a source kind row");
        presentation.set_focus(kind);
        press(&mut presentation, KeyCode::Left);
        assert_eq!(presentation.value()["source"]["kind"], "virtual");
        choose(&mut presentation, 2);
        assert_eq!(presentation.value()["source"]["target"]["route_id"], "bare");
        assert_eq!(
            presentation.value()["source"]["target"]["parameters"],
            json!({})
        );
        choose(&mut presentation, 0);
        assert_eq!(
            presentation.value()["source"]["target"]["parameters"]["requested_model"],
            json!({"kind": "requested_model"})
        );
    }

    #[test]
    fn a_map_of_arguments_adds_renames_and_removes_entries() {
        let mut form = record("defaults");
        focus_label(&mut form, "argument");
        press(&mut form, KeyCode::Enter);
        assert_eq!(
            form.value()["target"]["parameters"],
            json!({"name-1": {"kind": "literal", "value": ""}})
        );
        // The new entry's name is focused: rename it.
        for _ in 0..6 {
            press(&mut form, KeyCode::Backspace);
        }
        type_text(&mut form, "tier");
        assert_eq!(
            form.value()["target"]["parameters"],
            json!({"tier": {"kind": "literal", "value": ""}})
        );
        form.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(form.value()["target"]["parameters"], json!({}));
    }

    #[test]
    fn an_optional_group_is_switched_on_and_off() {
        let mut form = record("presentations");
        let rows = form.rows();
        let presence = rows
            .iter()
            .position(|row| {
                matches!(&row.op, Op::Presence { .. }) && row.path == vec![key("metadata")]
            })
            .expect("a metadata row");
        form.set_focus(presence);
        assert_eq!(form.value()["metadata"], Value::Null);
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(form.value()["metadata"]["adapter"], "claude");
        press(&mut form, KeyCode::Char(' '));
        assert_eq!(form.value()["metadata"], Value::Null);
    }

    #[test]
    fn keys_the_schema_does_not_name_survive_an_edit() {
        let mut value = template("classifiers", None);
        value["future_field"] = Value::Bool(true);
        let mut form = Form::new(
            Purpose::Record {
                kind: "classifiers",
                adding: false,
            },
            value,
            Context::default(),
        );
        focus_label(&mut form, "id");
        type_text(&mut form, "x");
        assert_eq!(form.value()["future_field"], true);
    }

    #[test]
    fn the_id_of_an_existing_record_is_fixed() {
        let mut form = Form::new(
            Purpose::Record {
                kind: "classifiers",
                adding: false,
            },
            template("classifiers", None),
            Context::default(),
        );
        focus_label(&mut form, "id");
        type_text(&mut form, "x");
        assert_eq!(form.value()["id"], "new-classifier");
        assert!(form.note().is_some_and(|note| note.contains("fixed")));
        press(&mut form, KeyCode::Backspace);
        assert_eq!(form.value()["id"], "new-classifier");
        // Moving the cursor is not an edit.
        press(&mut form, KeyCode::Left);
        assert!(form.note().is_none());
        // A default is identified by its scope, so that is fixed too.
        let mut default = Form::new(
            Purpose::Record {
                kind: "defaults",
                adding: false,
            },
            template("defaults", None),
            Context::default(),
        );
        focus_label(&mut default, "kind");
        press(&mut default, KeyCode::Right);
        assert_eq!(default.value()["scope"]["kind"], "protocol");
        // The route it points at is not part of its identity.
        focus_label(&mut default, "route");
        type_text(&mut default, "-2");
        assert_eq!(default.value()["target"]["route_id"], "route-id-2");
    }

    #[test]
    fn a_blank_id_is_not_submitted() {
        let mut form = record("classifiers");
        focus_label(&mut form, "id");
        for _ in 0..20 {
            press(&mut form, KeyCode::Backspace);
        }
        let outcome = form.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(outcome, Outcome::Keep);
        assert_eq!(form.note(), Some("id is empty"));
        type_text(&mut form, "ok");
        let outcome = form.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(outcome, Outcome::Submit);
    }

    /// What a check found is said beside the field its path names, or the
    /// nearest field that holds it, with the fix, and the form says which
    /// fields hold a refusal.
    #[test]
    fn findings_are_placed_beside_the_field_they_name() {
        let mut form = Form::new(
            Purpose::Record {
                kind: "routes",
                adding: false,
            },
            template("routes", None),
            Context::default(),
        );
        form.set_findings(vec![
            Finding {
                path: vec!["chain".into(), "first".into(), "binding_id".into()],
                severity: Severity::Refusal,
                sentence: "the binding is not one toker implements".to_owned(),
                fix: Some("choose one that is".to_owned()),
            },
            // A path the form has no field for lands on the one that holds it.
            Finding {
                path: vec![
                    "chain".into(),
                    "first".into(),
                    "model".into(),
                    "nope".into(),
                ],
                severity: Severity::Warning,
                sentence: "the model may not be there".to_owned(),
                fix: None,
            },
        ]);
        let lines = form.lines();
        let binding = lines
            .iter()
            .find(|line| line.text.contains("binding:"))
            .expect("the binding field");
        assert_eq!(
            binding.notes,
            [
                (
                    Note::Refusal,
                    "the binding is not one toker implements".to_owned()
                ),
                (Note::Refusal, "choose one that is".to_owned()),
            ]
        );
        assert!(
            lines.iter().any(
                |line| line.notes == [(Note::Warning, "the model may not be there".to_owned())]
            ),
            "{lines:?}"
        );
        assert_eq!(form.refused(), (vec!["binding".to_owned()], false));
        assert!(form.loose().is_empty());
    }

    /// A finding about nothing the form holds belongs to no field, and still
    /// blocks the save.
    #[test]
    fn a_finding_no_field_holds_is_loose() {
        let mut form = record("rewrites");
        form.set_findings(vec![Finding {
            path: Vec::new(),
            severity: Severity::Refusal,
            sentence: "no".to_owned(),
            fix: None,
        }]);
        assert_eq!(form.refused(), (Vec::new(), true));
        assert_eq!(form.loose().len(), 1);
    }

    #[test]
    fn short_forms_submit_on_enter_and_record_forms_move_on() {
        let mut promote = Form::new(Purpose::Promote, json!({}), offered());
        assert_eq!(press(&mut promote, KeyCode::Enter), Outcome::Submit);
        let mut record = record("rewrites");
        focus_label(&mut record, "priority");
        assert_eq!(press(&mut record, KeyCode::Enter), Outcome::Keep);
        assert_eq!(record.rows()[record.focus()].label, "kind");
    }
}
