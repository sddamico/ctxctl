//! What each tool takes. The schema that a model reads and the check on what it sends are made from
//! the same list, whose names and limits are the domain's.

use std::fmt;

use ctxctl_app::{InspectRequest, ReadRequest, SearchRequest};
use ctxctl_domain::{EventSeq, InspectDetail, PolicyLimits, Provenance, SearchMode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

/// A tool call whose arguments are what its schema says.
pub enum ToolCall {
    Inspect(InspectRequest),
    Search(SearchRequest),
    Read(ReadRequest),
}

impl ToolCall {
    /// Refuses a call with a message that says what the tool takes.
    pub fn parse(name: &str, arguments: Option<&Value>, limits: PolicyLimits) -> Result<Self, String> {
        let tools = tools(limits);
        let tool = tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or("ctxctl has no such tool")?;
        let arguments = tool.checked(arguments)?;
        Ok(match tool.kind {
            Kind::Inspect => {
                let args: InspectArgs = typed(arguments)?;
                Self::Inspect(InspectRequest {
                    detail: args.detail.unwrap_or_default(),
                    limit: args.limit,
                })
            }
            Kind::Search => {
                let args: SearchArgs = typed(arguments)?;
                Self::Search(SearchRequest {
                    query: args.query,
                    mode: args.mode.unwrap_or_default(),
                    provenance: args.provenance,
                    limit: args.limit,
                })
            }
            Kind::Read => {
                let args: ReadArgs = typed(arguments)?;
                Self::Read(ReadRequest {
                    event_seq: args.event_seq,
                    cursor: args.cursor,
                    max_chars: args.max_chars,
                })
            }
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectArgs {
    detail: Option<InspectDetail>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    mode: Option<SearchMode>,
    provenance: Option<Vec<Provenance>>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    event_seq: EventSeq,
    cursor: Option<String>,
    max_chars: Option<usize>,
}

fn typed<T: DeserializeOwned>(arguments: Map<String, Value>) -> Result<T, String> {
    serde_json::from_value(Value::Object(arguments)).map_err(|err| err.to_string())
}

/// What `tools/list` answers.
pub fn definitions(limits: PolicyLimits) -> Value {
    tools(limits).iter().map(Tool::definition).collect()
}

struct Tool {
    kind: Kind,
    name: &'static str,
    description: &'static str,
    arguments: Vec<Argument>,
}

#[derive(Clone, Copy)]
enum Kind {
    Inspect,
    Search,
    Read,
}

struct Argument {
    name: &'static str,
    takes: Takes,
    without: Without,
}

/// What a call gets that leaves an argument out.
enum Without {
    Refusal,
    Default(Value),
    /// What the tool's description says.
    Nothing,
}

enum Takes {
    Text,
    NonEmptyText,
    Integer { min: usize, max: Option<usize> },
    OneOf(Vec<&'static str>),
    SomeOf(Vec<&'static str>),
}

fn tools(limits: PolicyLimits) -> [Tool; 3] {
    let argument = |name, takes, without| Argument { name, takes, without };
    let up_to = |max| Takes::Integer { min: 1, max: Some(max) };
    [
        Tool {
            kind: Kind::Inspect,
            name: "context_inspect",
            description: "Inspect this session's current context usage and compaction count, with what `detail` names: `largest` lists the heaviest archived events, `turns` the archived events in order from the session's first, `trail` the Artifact Trail + Workspace Snapshot, and `summary` counts the transcript rows that ctxctl couldn't read. `items_omitted` and `trail_omitted` count what was left out to keep the answer short.",
            arguments: vec![
                argument(
                    "detail",
                    Takes::OneOf(InspectDetail::ALL.map(InspectDetail::as_str).into()),
                    Without::Default(InspectDetail::default().as_str().into()),
                ),
                argument(
                    "limit",
                    up_to(limits.max_inspect_limit),
                    Without::Default(limits.default_inspect_limit.into()),
                ),
            ],
        },
        Tool {
            kind: Kind::Search,
            name: "context_search",
            description: "Search archived and compacted events in this session for an exact piece of text, or for keywords with mode `fts`. Returns untrusted snippets and event_seq IDs. `hits_omitted` counts hits left out to keep the answer short.",
            arguments: vec![
                argument("query", Takes::NonEmptyText, Without::Refusal),
                argument(
                    "mode",
                    Takes::OneOf(SearchMode::ALL.map(SearchMode::as_str).into()),
                    Without::Default(SearchMode::default().as_str().into()),
                ),
                argument(
                    "provenance",
                    Takes::SomeOf(Provenance::ALL.map(Provenance::as_str).into()),
                    Without::Nothing,
                ),
                argument(
                    "limit",
                    up_to(limits.max_search_limit),
                    Without::Default(limits.default_search_limit.into()),
                ),
            ],
        },
        Tool {
            kind: Kind::Read,
            name: "context_read",
            description: "Read a paginated slice of a specific archived event by event_seq. A page can be shorter than max_chars; pass its next_cursor as cursor to read on. Output is redacted and framed as untrusted data.",
            arguments: vec![
                argument("event_seq", Takes::Integer { min: 1, max: None }, Without::Refusal),
                argument("cursor", Takes::Text, Without::Nothing),
                argument(
                    "max_chars",
                    Takes::Integer {
                        min: limits.min_read_chars,
                        max: Some(limits.max_read_chars),
                    },
                    Without::Default(limits.default_read_max_chars.into()),
                ),
            ],
        },
    ]
}

impl Tool {
    fn definition(&self) -> Value {
        let properties: Map<String, Value> = self
            .arguments
            .iter()
            .map(|argument| (argument.name.to_string(), argument.schema()))
            .collect();
        let required: Vec<&str> = self.required().map(|argument| argument.name).collect();
        json!({
            "name": self.name,
            "description": self.description,
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }
        })
    }

    fn required(&self) -> impl Iterator<Item = &Argument> {
        self.arguments
            .iter()
            .filter(|argument| matches!(argument.without, Without::Refusal))
    }

    /// The arguments, if they are what the schema says. A `null` counts as left out.
    fn checked(&self, arguments: Option<&Value>) -> Result<Map<String, Value>, String> {
        let mut given = match arguments {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(given)) => given.clone(),
            Some(Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_)) => {
                return Err("`arguments` must be an object".into());
            }
        };
        given.retain(|_, value| !value.is_null());
        if given.keys().any(|name| !self.arguments.iter().any(|a| a.name == name)) {
            let names = self.arguments.iter().map(|argument| argument.name);
            return Err(format!("{} takes only {}", self.name, listed(names, "and")));
        }
        for argument in &self.arguments {
            if let Some(value) = given.get(argument.name)
                && !argument.takes.accepts(value)
            {
                return Err(format!("`{}` must be {}", argument.name, argument.takes));
            }
        }
        match self.required().find(|argument| !given.contains_key(argument.name)) {
            Some(missing) => Err(format!("{} needs `{}`: {}", self.name, missing.name, missing.takes)),
            None => Ok(given),
        }
    }
}

impl Argument {
    fn schema(&self) -> Value {
        let mut schema = self.takes.schema();
        if let (Without::Default(default), Some(schema)) = (&self.without, schema.as_object_mut()) {
            schema.insert("default".into(), default.clone());
        }
        schema
    }
}

impl Takes {
    fn schema(&self) -> Value {
        match self {
            Self::Text => json!({ "type": "string" }),
            Self::NonEmptyText => json!({ "type": "string", "minLength": 1 }),
            Self::Integer { min, max: None } => json!({ "type": "integer", "minimum": min }),
            Self::Integer { min, max: Some(max) } => json!({ "type": "integer", "minimum": min, "maximum": max }),
            Self::OneOf(names) => json!({ "type": "string", "enum": names }),
            Self::SomeOf(names) => {
                json!({ "type": "array", "minItems": 1, "items": { "type": "string", "enum": names } })
            }
        }
    }

    fn accepts(&self, value: &Value) -> bool {
        let is_one_of = |names: &[&str], value: &Value| value.as_str().is_some_and(|name| names.contains(&name));
        match self {
            Self::Text => value.is_string(),
            Self::NonEmptyText => value.as_str().is_some_and(|text| !text.is_empty()),
            Self::Integer { min, max } => value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .is_some_and(|n| n >= *min && max.is_none_or(|max| n <= max)),
            Self::OneOf(names) => is_one_of(names, value),
            Self::SomeOf(names) => value
                .as_array()
                .is_some_and(|list| !list.is_empty() && list.iter().all(|item| is_one_of(names, item))),
        }
    }
}

impl fmt::Display for Takes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text => write!(f, "a string"),
            Self::NonEmptyText => write!(f, "a string that isn't empty"),
            Self::Integer { min, max: None } => write!(f, "an integer from {min}"),
            Self::Integer { min, max: Some(max) } => write!(f, "an integer from {min} to {max}"),
            Self::OneOf(names) => write!(f, "{}", listed(names.iter().copied(), "or")),
            Self::SomeOf(names) => {
                let names = listed(names.iter().copied(), "and");
                write!(f, "a list of one or more of {names}")
            }
        }
    }
}

/// `a`, `b` and `c`.
fn listed<'a>(names: impl Iterator<Item = &'a str>, last: &str) -> String {
    let names: Vec<String> = names.map(|name| format!("`{name}`")).collect();
    match names.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [others @ .., end] => format!("{} {last} {end}", others.join(", ")),
    }
}
