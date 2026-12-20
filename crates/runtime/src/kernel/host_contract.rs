//! The one generic host ask (owner ruling 2026-12-09, EXEC-DIST-13b): `(host/ask "<contract>" payload { key, emit })`.
//! A contract is declared in std `.lolo` as a spec trait whose `emits` are the ask payload (`HOST_ASK`) and the reply
//! payload (`HOST_REPLY`); the kernel holds the declared contracts, refuses an undeclared one, a payload that does not fit
//! its `ASK` and a reply that does not fit its `REPLY`, and interprets neither otherwise. A client host answers by
//! contract name with raw I/O, as for any host ask: `{ ok }`, `{ error, kind }` or `{ unprovided }`.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::payload_validation::{validate_event_payload_with_types, PayloadFailure};
use orbital_core_base::host_ask::RelayedAnswer;
use orbital_core_base::ir::types::OirType;
use orbital_core_base::schema::types::PayloadField;
use orbital_core_base::schema::ExpectDeclaration;
use orbital_core_base::value::Value;
use std::collections::BTreeMap;

/// The operator a generic host ask is written with.
pub const HOST_ASK_OPERATOR: &str = "host/ask";
/// The spec event that declares a contract's ask payload.
pub const ASK_EVENT: &str = "HOST_ASK";
/// The spec event that declares a contract's reply payload.
pub const REPLY_EVENT: &str = "HOST_REPLY";

/// Whether `address` leaves the app: the schemes an outside address may open with.
pub(crate) fn is_outside_address(address: &str) -> bool {
    let lower = address.trim_start().to_ascii_lowercase();
    ["http://", "https://", "mailto:"].iter().any(|scheme| lower.starts_with(scheme))
}

/// The refusal of any other address, at every door that opens one.
pub(crate) fn outside_address_refusal(address: &str) -> String {
    format!("external opens only an http, https or mailto address, not {address}")
}

/// One declared contract: its name and the two typed payloads.
#[derive(Debug, Clone)]
pub struct HostContract {
    pub name: String,
    pub ask: Vec<PayloadField>,
    pub reply: Vec<PayloadField>,
}

/// A contract's reply as a completion carries it (`HostAskCompletion::reply`, JSON text): the contract's name, which words
/// an unanswered ask, and the `HOST_REPLY` fields a host's `{ ok }` is checked against.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeclaredReply {
    pub contract: String,
    pub fields: Vec<PayloadField>,
}

/// Why the kernel refused a generic host ask or its reply.
#[derive(Debug, Clone, PartialEq)]
pub enum HostAskRefusal {
    /// The ask names no contract the program's std declares, or is not `(host/ask "<name>" { payload })`.
    Undeclared { contract: String },
    /// The ask is malformed: its contract is not a text or its payload is not a record.
    Malformed { reason: String },
    /// The payload does not fit the contract's `ASK`.
    Payload { contract: String, failures: Vec<PayloadFailure> },
    /// The host's reply does not fit the contract's `REPLY`.
    Reply { contract: String, failures: Vec<PayloadFailure> },
}

impl HostAskRefusal {
    /// The failure kind the asking trait's failure route receives.
    pub fn kind(&self) -> &'static str {
        match self {
            HostAskRefusal::Undeclared { .. } => "unavailable",
            HostAskRefusal::Malformed { .. } | HostAskRefusal::Payload { .. } | HostAskRefusal::Reply { .. } => "invalid",
        }
    }

    pub fn message(&self) -> String {
        let fields = |failures: &[PayloadFailure]| {
            failures
                .iter()
                .map(|f| format!("{} ({:?}, expected {})", f.field, f.reason, f.expected_type))
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            HostAskRefusal::Undeclared { contract } => format!("host/ask: no host contract named `{contract}` is declared"),
            HostAskRefusal::Malformed { reason } => format!("host/ask: {reason}"),
            HostAskRefusal::Payload { contract, failures } => format!("host/ask `{contract}`: the payload does not fit the contract: {}", fields(failures)),
            HostAskRefusal::Reply { contract, failures } => format!("host/ask `{contract}`: the host's reply does not fit the contract: {}", fields(failures)),
        }
    }
}

/// The contracts a program's std declares, by name.
#[derive(Debug, Clone, Default)]
pub struct HostContracts {
    contracts: BTreeMap<String, HostContract>,
    named: BTreeMap<String, OirType>,
}

impl HostContracts {
    /// `named` are the program's type aliases, which a payload field may name.
    pub fn new(named: BTreeMap<String, OirType>) -> Self {
        HostContracts { contracts: BTreeMap::new(), named }
    }

    /// Declare one contract; a name declared twice is refused.
    pub fn declare(&mut self, contract: HostContract) -> Result<(), String> {
        if self.contracts.contains_key(&contract.name) {
            return Err(format!("host contract `{}` is declared twice", contract.name));
        }
        self.contracts.insert(contract.name.clone(), contract);
        Ok(())
    }

    /// The contracts a spec orbital's `expects trait <Name> { emits { HOST_ASK { .. } HOST_REPLY { .. } } }` declares:
    /// each trait that declares either event names a contract and must declare both; other events are not contracts.
    pub fn from_expects(expects: &[ExpectDeclaration], named: BTreeMap<String, OirType>) -> Result<Self, String> {
        let mut asks: BTreeMap<&str, Vec<PayloadField>> = BTreeMap::new();
        let mut replies: BTreeMap<&str, Vec<PayloadField>> = BTreeMap::new();
        for expectation in expects {
            if let ExpectDeclaration::Event { trait_name, event, payload, .. } = expectation {
                let fields = payload.clone().unwrap_or_default();
                match event.as_str() {
                    ASK_EVENT => asks.insert(trait_name.as_str(), fields),
                    REPLY_EVENT => replies.insert(trait_name.as_str(), fields),
                    _ => None,
                };
            }
        }
        let mut declared = HostContracts::new(named);
        for (name, ask) in asks {
            let Some(reply) = replies.remove(name) else {
                return Err(format!("host contract `{name}` declares {ASK_EVENT} and no {REPLY_EVENT}"));
            };
            declared.declare(HostContract { name: name.to_string(), ask, reply })?;
        }
        if let Some(name) = replies.keys().next() {
            return Err(format!("host contract `{name}` declares {REPLY_EVENT} and no {ASK_EVENT}"));
        }
        Ok(declared)
    }

    pub fn contract(&self, name: &str) -> Option<&HostContract> {
        self.contracts.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.contracts.keys().map(String::as_str)
    }

    /// Check one `host/ask` call's resolved arguments `[contract, payload, ..]`; the declared contract on success.
    pub fn check_ask(&self, args: &[Value]) -> Result<&HostContract, HostAskRefusal> {
        let Some(contract) = args.first().and_then(Value::as_str) else {
            return Err(HostAskRefusal::Malformed { reason: "the first argument is the contract name, a text".to_string() });
        };
        let declared = self.contract(contract).ok_or_else(|| HostAskRefusal::Undeclared { contract: contract.to_string() })?;
        let Some(payload) = args.get(1).filter(|payload| payload.as_object().is_some()) else {
            return Err(HostAskRefusal::Malformed { reason: format!("the payload of `{contract}` is a record") });
        };
        let failures = validate_event_payload_with_types(ASK_EVENT, payload, &declared.ask, &self.named);
        if !failures.is_empty() {
            return Err(HostAskRefusal::Payload { contract: contract.to_string(), failures });
        }
        for field in declared.ask.iter().filter(|field| field.field_type == "url") {
            let address = payload.as_object().and_then(|fields| fields.get(field.name.as_str())).and_then(Value::as_str);
            if let Some(address) = address.filter(|address| !is_outside_address(address)) {
                return Err(HostAskRefusal::Malformed { reason: format!("`{contract}`: {}", outside_address_refusal(address)) });
            }
        }
        Ok(declared)
    }

    /// [`Self::check_ask`], answering the contract's `HOST_REPLY` fields as JSON text: the declared reply shape the
    /// ask's completion carries to the host's route (`HostAskCompletion::reply`).
    pub fn check_ask_reply_text(&self, args: &[Value]) -> Result<String, HostAskRefusal> {
        let declared = self.check_ask(args)?;
        serde_json::to_string(&DeclaredReply { contract: declared.name.clone(), fields: declared.reply.clone() }).map_err(|e| HostAskRefusal::Malformed { reason: format!("the reply of `{}` cannot be written: {e}", declared.name) })
    }

    /// Check a host's answer to `contract`: an `{ ok }` must fit the contract's `REPLY`; a refusal or an `unprovided`
    /// outcome carries no reply and passes through for the kernel to word.
    pub fn check_reply(&self, contract: &str, answer: &RelayedAnswer) -> Result<(), HostAskRefusal> {
        let declared = self.contract(contract).ok_or_else(|| HostAskRefusal::Undeclared { contract: contract.to_string() })?;
        let RelayedAnswer::Ok { ok } = answer else { return Ok(()) };
        let failures = validate_event_payload_with_types(REPLY_EVENT, ok, &declared.reply, &self.named);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(HostAskRefusal::Reply { contract: contract.to_string(), failures })
        }
    }

    /// The outcome a completion's `reply` text (a [`DeclaredReply`]) makes of a host's `answer`: an `{ ok }` that does
    /// not fit the contract's `HOST_REPLY` is refused `invalid`, an `unprovided` answer is refused `unavailable` in the
    /// contract's own wording, any other answer passes. The one reader of the text, which every host reaches through
    /// the kernel's `host_ask_route`.
    pub fn settle_against_reply_text(reply: &str, answer: RelayedAnswer) -> RelayedAnswer {
        let declared: DeclaredReply = match orbital_core_base::json_value::from_json_str(reply) {
            Ok(declared) => declared,
            Err(e) => return RelayedAnswer::Refused { error: format!("host/ask: the declared reply is unreadable: {e}"), kind: "invalid".to_string() },
        };
        match &answer {
            RelayedAnswer::Unprovided { .. } => {
                RelayedAnswer::Refused { error: crate::resumable::unprovided_contract_message(&declared.contract), kind: "unavailable".to_string() }
            }
            RelayedAnswer::Refused { .. } => answer,
            RelayedAnswer::Cancelled { .. } => {
                RelayedAnswer::Refused { error: format!("host/ask: the {} contract declares no cancelled answer", declared.contract), kind: "invalid".to_string() }
            }
            RelayedAnswer::Ok { ok } => {
                let failures = validate_event_payload_with_types(REPLY_EVENT, ok, &declared.fields, &BTreeMap::new());
                if failures.is_empty() {
                    answer
                } else {
                    let refusal = HostAskRefusal::Reply { contract: declared.contract, failures };
                    RelayedAnswer::Refused { error: refusal.message(), kind: refusal.kind().to_string() }
                }
            }
        }
    }

    /// The answer the asking trait's route receives: `answer` when it fits the contract, else a refusal of kind
    /// `invalid` naming what did not fit.
    pub fn settle(&self, contract: &str, answer: RelayedAnswer) -> RelayedAnswer {
        match self.check_reply(contract, &answer) {
            Ok(()) => answer,
            Err(refusal) => RelayedAnswer::Refused { error: refusal.message(), kind: refusal.kind().to_string() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn fields(spec: serde_json::Value) -> Vec<PayloadField> {
        from_json_value(&spec).unwrap()
    }

    fn clipboard() -> HostContracts {
        let expects: Vec<ExpectDeclaration> = from_json_value(&json!([
            { "kind": "event", "traitName": "ClipboardWrite", "event": "HOST_ASK", "payload": [{ "name": "text", "type": "string", "required": true }], "strict": true },
            { "kind": "event", "traitName": "ClipboardWrite", "event": "HOST_REPLY", "payload": [{ "name": "written", "type": "boolean", "required": true }], "strict": true }
        ]))
        .unwrap();
        HostContracts::from_expects(&expects, BTreeMap::new()).unwrap()
    }

    fn text(value: &str) -> Value {
        Value::string(value.to_string())
    }

    fn record(json: serde_json::Value) -> Value {
        from_json_value(&json).unwrap()
    }

    #[test]
    fn a_declared_contract_round_trips_an_ask_and_its_reply() {
        let contracts = clipboard();
        let declared = contracts.check_ask(&[text("ClipboardWrite"), record(json!({ "text": "hi" }))]).unwrap();
        assert_eq!(declared.name, "ClipboardWrite");
        let answer = RelayedAnswer::Ok { ok: record(json!({ "written": true })) };
        assert_eq!(contracts.settle("ClipboardWrite", answer.clone()), answer);
    }

    #[test]
    fn a_url_field_takes_only_an_address_a_navigate_would_open() {
        let expects: Vec<ExpectDeclaration> = from_json_value(&json!([
            { "kind": "event", "traitName": "OpenExternalUrl", "event": "HOST_ASK", "payload": [{ "name": "url", "type": "url", "required": true }], "strict": true },
            { "kind": "event", "traitName": "OpenExternalUrl", "event": "HOST_REPLY", "payload": [{ "name": "opened", "type": "boolean", "required": true }], "strict": true }
        ]))
        .unwrap();
        let contracts = HostContracts::from_expects(&expects, BTreeMap::new()).unwrap();
        let ask = |url: &str| contracts.check_ask(&[text("OpenExternalUrl"), record(json!({ "url": url }))]);
        assert!(ask("https://docs.test/a").is_ok());
        assert!(ask("mailto:a@docs.test").is_ok());
        let refused = ask("javascript:alert(1)").unwrap_err();
        assert_eq!(refused.kind(), "invalid");
        assert_eq!(refused.message(), format!("host/ask: `OpenExternalUrl`: {}", outside_address_refusal("javascript:alert(1)")));
    }

    #[test]
    fn an_undeclared_contract_is_refused() {
        let refused = clipboard().check_ask(&[text("ClipboardSteal"), record(json!({}))]).unwrap_err();
        assert_eq!(refused, HostAskRefusal::Undeclared { contract: "ClipboardSteal".to_string() });
        assert_eq!(refused.kind(), "unavailable");
    }

    #[test]
    fn a_payload_of_the_wrong_type_is_refused_and_so_is_a_missing_field() {
        let contracts = clipboard();
        let wrong = contracts.check_ask(&[text("ClipboardWrite"), record(json!({ "text": 7 }))]).unwrap_err();
        assert!(matches!(&wrong, HostAskRefusal::Payload { failures, .. } if failures[0].field == "text"), "{wrong:?}");
        assert_eq!(wrong.kind(), "invalid");
        let missing = contracts.check_ask(&[text("ClipboardWrite"), record(json!({}))]).unwrap_err();
        assert!(matches!(missing, HostAskRefusal::Payload { .. }));
        let not_a_record = contracts.check_ask(&[text("ClipboardWrite"), text("hi")]).unwrap_err();
        assert!(matches!(not_a_record, HostAskRefusal::Malformed { .. }));
    }

    #[test]
    fn a_reply_that_does_not_fit_is_refused_and_a_refusal_or_unprovided_passes() {
        let contracts = clipboard();
        let bad = contracts.settle("ClipboardWrite", RelayedAnswer::Ok { ok: record(json!({ "written": "yes" })) });
        assert!(matches!(&bad, RelayedAnswer::Refused { kind, .. } if kind == "invalid"), "{bad:?}");
        let denied = RelayedAnswer::Refused { error: "denied".to_string(), kind: "denied".to_string() };
        assert_eq!(contracts.settle("ClipboardWrite", denied.clone()), denied);
        let unprovided = RelayedAnswer::Unprovided { unprovided: "host/ask".to_string() };
        assert_eq!(contracts.settle("ClipboardWrite", unprovided.clone()), unprovided);
    }

    #[test]
    fn the_reply_text_settles_a_fit_a_misfit_and_an_unanswered_ask_by_contract() {
        let contracts = clipboard();
        let text = contracts.check_ask_reply_text(&[text("ClipboardWrite"), record(json!({ "text": "hi" }))]).unwrap();
        let fit = RelayedAnswer::Ok { ok: record(json!({ "written": true })) };
        assert_eq!(HostContracts::settle_against_reply_text(&text, fit.clone()), fit);
        let misfit = HostContracts::settle_against_reply_text(&text, RelayedAnswer::Ok { ok: record(json!({})) });
        assert!(matches!(&misfit, RelayedAnswer::Refused { kind, .. } if kind == "invalid"), "{misfit:?}");
        let unanswered = HostContracts::settle_against_reply_text(&text, RelayedAnswer::Unprovided { unprovided: "host/ask".to_string() });
        assert_eq!(unanswered, RelayedAnswer::Refused { error: "no host clipboard is configured for the ClipboardWrite contract".to_string(), kind: "unavailable".to_string() });
    }

    #[test]
    fn edge_a_contract_missing_its_reply_or_declared_twice_is_refused_at_declaration() {
        let only_ask: Vec<ExpectDeclaration> =
            from_json_value(&json!([{ "kind": "event", "traitName": "c", "event": "HOST_ASK", "payload": [], "strict": true }])).unwrap();
        assert!(HostContracts::from_expects(&only_ask, BTreeMap::new()).unwrap_err().contains("no HOST_REPLY"));
        let mut contracts = HostContracts::default();
        let contract = HostContract { name: "c".to_string(), ask: fields(json!([])), reply: fields(json!([])) };
        contracts.declare(contract.clone()).unwrap();
        assert!(contracts.declare(contract).unwrap_err().contains("twice"));
    }
}
