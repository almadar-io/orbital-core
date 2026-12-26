//! State machines, transitions and ticks.

use super::*;
use serde::de::Error as _;

fn check_calls<E: serde::de::Error>(slot: &str, effects: &[SExpression]) -> Result<(), E> {
    match effects.iter().position(|e| !e.is_call() && !matches!(e, SExpression::Null)) {
        Some(i) => Err(E::custom(format!(
            "{slot}[{i}] is not a call: expected a non-empty array whose first element is a string, or null (no effect)"
        ))),
        None => Ok(()),
    }
}

fn deserialize_transition_effects<'de, D>(d: D) -> Result<Option<Vec<SExpression>>, D::Error>
where
    D: Deserializer<'de>,
{
    let effects = Option::<Vec<SExpression>>::deserialize(d)?;
    if let Some(list) = &effects {
        check_calls::<D::Error>("effects", list)?;
    }
    Ok(effects)
}

fn deserialize_tick_effects<'de, D>(d: D) -> Result<Vec<SExpression>, D::Error>
where
    D: Deserializer<'de>,
{
    let effects = Vec::<SExpression>::deserialize(d)?;
    if effects.is_empty() {
        return Err(D::Error::custom("a tick needs at least one effect, found an empty list"));
    }
    check_calls::<D::Error>("effects", &effects)?;
    Ok(effects)
}

/// `$` names are the kernel's own rows in the deadline table.
fn deserialize_tick_name<'de, D>(d: D) -> Result<NonEmptyText, D::Error>
where
    D: Deserializer<'de>,
{
    let name = NonEmptyText::deserialize(d)?;
    if name.as_str().starts_with('$') {
        return Err(D::Error::custom(format!("a tick name does not start with `$`, found {:?}", name.as_str())));
    }
    Ok(name)
}

fn deserialize_tick_interval<'de, D>(d: D) -> Result<Option<StringOrNumber>, D::Error>
where
    D: Deserializer<'de>,
{
    let interval = Option::<StringOrNumber>::deserialize(d)?;
    match &interval {
        Some(StringOrNumber::Number(n)) if !n.is_finite() || *n <= 0.0 || *n > u64::MAX as f64 => Err(D::Error::custom(
            format!("a numeric tick interval is a positive number of milliseconds, found {n}"),
        )),
        Some(StringOrNumber::String(s)) => check_tick_interval_text(s).map(|()| interval.clone()).map_err(D::Error::custom),
        _ => Ok(interval),
    }
}

/// The one check of a tick's text interval, for the `.orb` parse and the `.lolo` parser: `"frame"` (every pass), a
/// positive duration `<digits>[ms|s|m|h]`, or a cron expression.
pub fn check_tick_interval_text(text: &str) -> Result<(), String> {
    match duration_text_ms(text) {
        Some(0) => Err(format!("a tick interval is a positive duration, found \"{text}\"")),
        Some(_) => Ok(()),
        None if text == "frame" || crate::cron::parse_cron(text).is_ok() => Ok(()),
        None => Err(format!(
            "a tick interval is \"frame\", a duration such as \"5s\", or a cron expression, found \"{text}\""
        )),
    }
}

/// A duration text `<digits>[ms|s|m|h]` as milliseconds (a bare digit string is milliseconds); `None` for any other text.
fn duration_text_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let value: u64 = digits.parse().ok()?;
    match unit {
        "ms" | "" => Some(value),
        "s" => Some(value * 1000),
        "m" => Some(value * 60 * 1000),
        "h" => Some(value * 60 * 60 * 1000),
        _ => None,
    }
}

// =============================================================================
// State Machine
// =============================================================================

/// State machine definition
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StateMachine {
    /// States in the machine
    pub states: Vec<StateDefinition>,

    /// Events (for documentation)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<EventDefinition>>,

    /// Transitions
    pub transitions: Vec<TransitionDefinition>,
}

impl StateMachine {
    /// Every proposition the machine states: each state's `@holds` and each transition's `@ensures`.
    pub fn propositions_mut(&mut self) -> impl Iterator<Item = &mut SExpression> {
        let StateMachine { states, transitions, .. } = self;
        states
            .iter_mut()
            .filter_map(|s| s.holds.as_mut())
            .chain(transitions.iter_mut().flat_map(|t| t.ensures.iter_mut().flatten()))
    }
}

/// State definition
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StateDefinition {
    /// State name
    pub name: NonEmptyText,

    /// Whether this is the initial state
    #[serde(rename = "isInitial", skip_serializing_if = "Option::is_none")]
    pub is_initial: Option<bool>,

    /// Whether this is a terminal state (no outgoing transitions expected)
    #[serde(rename = "isTerminal", skip_serializing_if = "Option::is_none")]
    pub is_terminal: Option<bool>,

    /// Human-readable description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Duration in milliseconds after which a synthesized/explicit TIMEOUT
    /// transition should fire, from `state X for Ns { ... }`. `None` for a
    /// state with no time bound.
    #[serde(rename = "timeBoundMs", skip_serializing_if = "Option::is_none")]
    pub time_bound_ms: Option<u64>,

    /// `@holds <expr>`: the trait's `@entity` satisfies it whenever the trait is in this state, proved by
    /// `orb validate`. No runtime effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holds: Option<SExpression>,
}

/// Event definition (for documentation)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EventDefinition {
    /// Event key
    pub key: String,

    /// V4 dual-carry id sibling of `key` — optional until the Phase-7 flip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,

    /// Display name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Semantic description (authored `@description` on the emit/listen), the
    /// per-event analogue of a field/config `@description`. Feeds the matcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// User-vocabulary synonyms (comma-separated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synonyms: Option<String>,

    /// Authoring tier (`essential`/`customization`/`advanced`/`internal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,

    /// Payload schema — declarative type info for the event's payload.
    /// JSON key: `payloadSchema`. Distinct from the runtime payload value
    /// (`@payload.X` bindings, `EventPayload`) which is unrelated.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "payloadSchema"
    )]
    pub payload_schema: Option<crate::value::Shared<Vec<PayloadField>>>,

    /// Same marker as `EmitDefinition.payload_entity` — this transition's
    /// bare-event payload was declared `type X = Event <EntityName>` and is
    /// a flat mirror of that entity's fields. See that field's doc for the
    /// full contract (G4, `Almadar_Compiler_Gaps.md` §82).
    #[serde(
        rename = "payloadEntity",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub payload_entity: Option<String>,

    /// `...T` in this payload (P-040): the fields of the struct or entity the type parameter `$T` is bound to come
    /// first, flat, then `payload_schema`'s own fields. Set by `orbital-lolo` for a spread type parameter; the
    /// inline phase (`resolve_type_param_sentinels`) fills it from the call-site argument or the parameter default
    /// and clears it, so a validated program never carries one.
    #[serde(
        rename = "payloadSpread",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub payload_spread: Option<String>,

    /// A declared input (`listens { EVENT -> input { … } }`): a
    /// client outside the program (an API, an agent, an MCP client) may send
    /// this event to the trait. Absent = not an input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<bool>,

    /// Declared in the trait's own `listens { EVENT … }` block (the local form,
    /// external or not): an input the author offers to the program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listened: Option<bool>,

    /// A declared inbound delivery (`listens { EVENT -> inbound "name" answers ANSWER { … } }`): the host
    /// carries the HTTP request at `/api/hooks/<name>` and the kernel delivers it to this event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound: Option<InboundDeclaration>,
}

/// What an inbound event declares: the hook name it receives and the event whose payload answers the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundDeclaration {
    /// The hook name, the `:name` of `/api/hooks/:name`.
    pub name: String,
    /// The event the handler emits to answer; its payload is `{ status, body }`.
    pub answers: String,
    /// The sender check the kernel makes before the handler runs; its result is the payload's `verified`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifies: Option<InboundVerification>,
}

/// `verifies "<header>" "<CREDENTIAL>"`: the request header that must equal the named credential. The kernel
/// compares them in constant time; the credential's value never reaches program data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundVerification {
    /// The header name, lower-case.
    pub header: String,
    /// The credential name the host resolves.
    pub credential: String,
}

/// Transition definition
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TransitionDefinition {
    /// Source state(s)
    pub from: StringOrArray,

    /// Target state
    pub to: String,

    /// Triggering event
    pub event: String,

    /// V4 dual-carry id sibling of `event` — optional until the Phase-7 flip.
    #[serde(rename = "eventId", default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,

    /// Guard condition (S-expression)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard: Option<SExpression>,

    /// Effects to execute (S-expressions)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_transition_effects"
    )]
    pub effects: Option<Vec<SExpression>>,

    /// `@ensures <expr>`: the outcome contract owed at this transition (`@fromEntity` is the row before it), proved
    /// by `orb validate` and judged by `orb verify`. No runtime effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ensures: Option<Vec<SExpression>>,

    /// Predicted renders this transition's server effects lead to (awaiting-server skeletons). Computed by
    /// orbital-compiler from the resolved schema; never authored.
    #[serde(rename = "awaitRender", default, skip_serializing_if = "Option::is_none")]
    pub await_render: Option<Vec<crate::ir::types::AwaitRender>>,
}

/// String or array of strings (for `from` field)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum StringOrArray {
    Single(String),
    Multiple(Vec<String>),
}

impl std::fmt::Display for StringOrArray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StringOrArray::Single(s) => f.write_str(s),
            StringOrArray::Multiple(arr) => write!(f, "[{}]", arr.join(", ")),
        }
    }
}

impl StringOrArray {
    /// Check if a state matches
    pub fn matches(&self, state: &str) -> bool {
        match self {
            StringOrArray::Single(s) => s == state,
            StringOrArray::Multiple(arr) => arr.iter().any(|s| s == state),
        }
    }

    /// Get all states as a slice
    pub fn states(&self) -> Vec<&str> {
        match self {
            StringOrArray::Single(s) => vec![s.as_str()],
            StringOrArray::Multiple(arr) => arr.iter().map(|s| s.as_str()).collect(),
        }
    }
}

// =============================================================================
// Tick Definition
// =============================================================================

/// Scheduled tick definition
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TickDefinition {
    /// Tick name
    #[serde(deserialize_with = "deserialize_tick_name")]
    pub name: NonEmptyText,

    /// Interval (milliseconds, "5s", "1m", or cron expression). Absent on a deadline tick (`at`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_tick_interval"
    )]
    pub interval: Option<StringOrNumber>,

    /// A deadline tick (`NAME at <instant>`): the instant a row's tick is due, read again after every step of the
    /// trait on that row; null leaves the row unarmed (EXEC-TICK-9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<SExpression>,

    /// Guard condition
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard: Option<SExpression>,

    /// Effects to execute
    #[serde(deserialize_with = "deserialize_tick_effects")]
    pub effects: Vec<SExpression>,

    /// The trait states the tick runs in; absent or empty = every state.
    #[serde(rename = "appliesTo", skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<Vec<String>>,

    /// Description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// `[background]`: runs with no client mounted; otherwise paused while no client has the trait mounted.
    #[serde(
        rename = "runsInBackground",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub background: bool,

    /// `[visible]`: a browser tick that pauses while its trait's rendered output is off screen.
    #[serde(
        rename = "whileVisible",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub while_visible: bool,

    /// Runs only once its row has been in its current state this many milliseconds (a state's `for Ns`, EXEC-TICK-8).
    #[serde(rename = "afterEntryMs", default, skip_serializing_if = "Option::is_none")]
    pub after_entry_ms: Option<u64>,
}

impl TickDefinition {
    /// Whether the tick runs in trait state `state` (EXEC-TICK-1): the states it lists, or every state when it lists none.
    pub fn runs_in(&self, state: &str) -> bool {
        self.applies_to.as_ref().is_none_or(|states| states.is_empty() || states.iter().any(|listed| listed == state))
    }

    /// Whether no state can hold the tick back: it lists none and waits on none.
    pub fn runs_in_every_state(&self) -> bool {
        self.after_entry_ms.is_none() && self.applies_to.as_ref().is_none_or(Vec::is_empty)
    }

    /// Whether a row in its state since `entered_at` has been there as long as the tick waits (EXEC-TICK-8).
    pub fn waited(&self, entered_at: i64, now: i64) -> bool {
        self.after_entry_ms.is_none_or(|bound| now.saturating_sub(entered_at) >= bound as i64)
    }

    /// This tick's interval as milliseconds when it is a duration: a number, or a string `<digits>[ms|s|m|h]` (a bare
    /// digit string is milliseconds). `None` for a per-frame tick, a cron expression and any other string. The one
    /// duration parser, the Rust twin of `@almadar/runtime`'s `parseDurationString` (`time/duration.ts`).
    pub fn duration_ms(&self) -> Option<u64> {
        match self.interval.as_ref()? {
            StringOrNumber::Number(n) => Some(n.max(0.0) as u64),
            StringOrNumber::String(s) => duration_text_ms(s),
        }
    }

    /// Whether the kernel runs this tick from a per-row deadline instead of an interval clock: an `at` tick, or a
    /// bounded state's tick (`afterEntryMs`, EXEC-TICK-8), due once its row has been in its state that long.
    pub fn is_deadline(&self) -> bool {
        self.at.is_some() || self.after_entry_ms.is_some()
    }

    /// Resolve this tick's interval to milliseconds. `None` = `"frame"`, fired on every pass. A text interval is
    /// checked at the parse (`check_tick_interval_text`), and a cron expression is scheduled by its caller before
    /// this is asked. A tick with no interval runs every 1000ms (G-ORBITAL-CORE-398). Shared by the runtime kernel's
    /// tick path and the client tick scheduler.
    pub fn interval_ms(&self) -> Option<u64> {
        if matches!(&self.interval, Some(StringOrNumber::String(s)) if s == "frame") {
            return None;
        }
        Some(self.duration_ms().unwrap_or(1000))
    }
}

/// String or number (for intervals)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum StringOrNumber {
    String(String),
    Number(f64),
}
