//! The hosts that answer asks in place: host-answered, blocking and HTTP.

use super::*;

/// Stands in for a store, service or substrate host that answers through [`Progress::Await`]: the
/// kernel is built with it where an async host has no synchronous handler. A call that reaches it
/// outside a resumable run fails.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostAnswered;

pub(super) const HOST_ANSWERED: &str = "this host answers through Progress::Await";

impl EntitySource for HostAnswered {
    fn holds_rows(&self) -> bool {
        false
    }
    fn read(&self, _: &str, _: &str) -> Result<Arc<Value>, String> {
        Err(HOST_ANSWERED.to_string())
    }
    fn write(&self, _: &str, _: &str, _: &Value) -> Result<Value, String> {
        Err(HOST_ANSWERED.to_string())
    }
    fn create(&self, _: &str, _: &Value) -> Result<Value, String> {
        Err(HOST_ANSWERED.to_string())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err(HOST_ANSWERED.to_string())
    }
    fn clear(&self) -> Result<(), String> {
        Err(HOST_ANSWERED.to_string())
    }
    fn count(&self) -> Result<usize, String> {
        Ok(0)
    }
    fn list(&self, _: &str) -> Result<Vec<Arc<Value>>, String> {
        Err(HOST_ANSWERED.to_string())
    }
}

impl ServiceHandler for HostAnswered {
    fn call(
        &self,
        _: &str,
        _: &str,
        _: &Value,
        _: Option<&str>,
        _: Option<&ServiceCaller>,
    ) -> Result<Value, String> {
        Err(HOST_ANSWERED.to_string())
    }
    fn cancel(&self, _: &str) -> Result<(), String> {
        Err(HOST_ANSWERED.to_string())
    }
    fn answered_by_host(&self) -> bool {
        true
    }
}

impl SubstrateHandler for HostAnswered {
    fn run(&self, _: &str, _: &[Value]) -> Result<Value, SubstrateFailure> {
        Err(SubstrateFailure {
            message: HOST_ANSWERED.to_string(),
            errors: Vec::new(),
        })
    }
}

/// What `kind` an unprovided ask is refused with: a host that has no such action (`Unavailable`), or one that cannot have it (`Unsupported`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnprovidedKind {
    Unavailable,
    Unsupported,
}

/// How a host that did not declare an ask kind refuses it: the one table every answerer reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unprovided {
    pub message: String,
    pub kind: UnprovidedKind,
}

impl Unprovided {
    pub(super) fn substrate_failure(self) -> SubstrateFailure {
        match self.kind {
            UnprovidedKind::Unavailable => crate::agent_ports::no_host_failure(self.message),
            UnprovidedKind::Unsupported => crate::agent_ports::guest_failure(OsErrorKind::Unsupported, self.message),
        }
    }
}

fn no_guest_kernels(op: &str) -> String {
    format!("{op}: this host starts no guest kernels")
}

/// The refusal of `request` by a host that did not declare its kind. The wording of a service refusal is the JS host's
/// `NOT_CONFIGURED` integration error, so a program sees one refusal on every host.
pub(super) fn unprovided(request: &IoRequest) -> Unprovided {
    use UnprovidedKind::{Unavailable, Unsupported};
    let (kind, message) = match request {
        IoRequest::CallService { service, method, .. } => (Unavailable, format!("Integration not configured: {service}.{method}")),
        IoRequest::Substrate { op, .. } => return unprovided_ask(op),
        IoRequest::Guest { .. } => (Unsupported, no_guest_kernels("program/dispatch")),
        IoRequest::GuestWork { op, .. } => (Unsupported, no_guest_kernels(op)),
        IoRequest::PageFacts { .. } => (Unavailable, NO_PAGE_FACTS_HOST.to_string()),
        IoRequest::Tab { .. } => (Unavailable, NO_TAB_HOST.to_string()),
        IoRequest::Prompt { .. } => (Unavailable, NO_PROMPT_HOST.to_string()),
        IoRequest::Embed { .. } => (Unavailable, NO_EMBED_HOST.to_string()),
        IoRequest::Os { op, .. } => (Unsupported, orbital_core_base::os::OsError::no_os_host(*op).message),
        _ => (Unavailable, NO_PORT_HOST.to_string()),
    };
    Unprovided { message, kind }
}

/// The refusal of a host ask the host did not declare: the one wording a host's `unprovided` outcome of `op` is given when
/// the kernel builds its failure route (EXEC-STEP-7). The operator table's `host` says which: a substrate operator that does not run on
/// the client names a missing substrate host, any other op a missing client host action.
pub(crate) fn unprovided_message(op: &str) -> String {
    unprovided_ask(op).message
}

/// The refusal of a generic `host/ask` whose contract the host does not answer (EXEC-DIST-13b), worded per contract.
pub(crate) fn unprovided_contract_message(contract: &str) -> String {
    match contract {
        "ClipboardWrite" => format!("no host clipboard is configured for the {contract} contract"),
        "OpenExternalUrl" => format!("no host browser is configured for the {contract} contract"),
        "GpuAdapterInfo" => format!("no host graphics adapter reader is configured for the {contract} contract"),
        _ => format!("no host answers the {contract} contract"),
    }
}

pub(super) fn unprovided_ask(op: &str) -> Unprovided {
    let client_run = orbital_core_base::language::registry::try_get_operator(op).is_some_and(|operator| operator.runs_on.as_deref() == Some("client"));
    if orbital_core_base::ir::effects::is_substrate_operator(op) && !client_run {
        return Unprovided { message: format!("no substrate host configured for {op}"), kind: UnprovidedKind::Unavailable };
    }
    let message = match op {
        "auth/sign-out" => format!("no host sign-out is configured for {op}"),
        "auth/sign-in" => format!("no host sign-in is configured for {op}"),
        "auth/consent" => format!("no host consent is configured for {op}"),
        "audio/schedule" => format!("no host audio scheduler is configured for {op}"),
        "audio/clock" => format!("no host audio clock is configured for {op}"),
        _ if op.starts_with("audio/") => format!("no host audio is configured for {op}"),
        "browser/open-file-picker" => format!("no host file picker is configured for {op}"),
        "browser/push-subscribe" => format!("no host push service is configured for {op}"),
        "browser/camera-capture" | "browser/scan-code" => format!("no host camera is configured for {op}"),
        "browser/page-facts" => NO_PAGE_FACTS_HOST.to_string(),
        "os/fetch" => format!("no browser fetch answers {op} on this host"),
        _ if op.starts_with("kv/") => format!("no browser kv store answers {op} on this host"),
        _ => format!("no host action is configured for {op}"),
    };
    Unprovided { message, kind: UnprovidedKind::Unavailable }
}

/// The answer a host that provides nothing for `request` gives it: the refusal [`unprovided`] words, in the answer kind
/// the request calls for.
pub(super) fn unprovided_answer(request: &IoRequest) -> IoAnswer {
    match request {
        IoRequest::CallService { .. } => IoAnswer::Service(Err(unprovided(request).message)),
        IoRequest::Substrate { .. } | IoRequest::Guest { .. } | IoRequest::GuestWork { .. } => {
            IoAnswer::Substrate(Err(unprovided(request).substrate_failure()))
        }
        IoRequest::ReadRow { .. } | IoRequest::CreateRow { .. } | IoRequest::WriteRow { .. } => IoAnswer::Row(Err(unprovided(request).message)),
        IoRequest::ListRows { .. } => IoAnswer::Rows(Err(unprovided(request).message)),
        IoRequest::QueryRows { project: RowProjection::Rows, .. } => IoAnswer::Page(Err(unprovided(request).message)),
        IoRequest::QueryRows { project: RowProjection::Ids, .. } => IoAnswer::IdPage(Err(unprovided(request).message)),
        IoRequest::WriteRows { .. } => IoAnswer::Wrote(Err(unprovided(request).message)),
        IoRequest::CommitRows { .. } => IoAnswer::Committed(Err(unprovided(request).message)),
        IoRequest::DeleteRow { .. } => IoAnswer::Deleted(Err(unprovided(request).message)),
        other => answer_ports(None, other),
    }
}

/// The synchronous handlers of a blocking host, as one answerer of [`IoRequest`]s.
pub struct BlockingHost<'a> {
    pub source: &'a dyn EntitySource,
    pub service: Option<Arc<dyn ServiceHandler>>,
    pub substrate: Option<&'a dyn SubstrateHandler>,
}

/// The store an ask's `collections` names for `entity_type`: the kernel names one for every entity it writes.
fn store_named(collections: &std::collections::BTreeMap<String, String>, entity_type: &str) -> Result<String, String> {
    collections.get(entity_type).cloned().ok_or_else(|| format!("the row ask names no store for {entity_type}"))
}

/// `batch` keyed by the stores the ask names, as a source that keys its storage by store answers it.
fn stored_batch(batch: &RowWriteBatch, collections: &std::collections::BTreeMap<String, String>) -> Result<RowWriteBatch, String> {
    let ops = batch.ops.iter().map(|op| Ok(op.in_store(store_named(collections, op.entity_type())?))).collect::<Result<_, String>>()?;
    Ok(RowWriteBatch { ops, on_failure: batch.on_failure })
}

/// [`stored_batch`] for a commit's rows.
fn stored_rows(rows: &[RowCommit], collections: &std::collections::BTreeMap<String, String>) -> Result<Vec<RowCommit>, String> {
    rows.iter()
        .map(|row| {
            let entity_type = store_named(collections, &row.entity_type)?;
            Ok(RowCommit { entity_type, id: row.id.clone(), expected: row.expected.clone(), write: row.write.clone() })
        })
        .collect()
}

impl BlockingHost<'_> {
    pub fn answer(&self, request: &IoRequest) -> IoAnswer {
        self.answer_at(None, request)
    }

    /// [`Self::answer`] with `Clock` read from the kernel's configured `clock` when it has one.
    pub fn answer_at(&self, clock: Option<&crate::config::DispatchClock>, request: &IoRequest) -> IoAnswer {
        match request {
            IoRequest::ReadRow { collection, id, .. } => IoAnswer::Row(
                self.source
                    .find(collection, id)
                    .map(|row| row.map_or(Value::Null, |r| (*r).clone())),
            ),
            IoRequest::ListRows { collection, .. } => IoAnswer::Rows(self.source.list(collection)),
            IoRequest::QueryRows {
                collection,
                query,
                project: RowProjection::Rows,
                ..
            } => match self.source.query_page(collection, query) {
                QueryAnswer::Rows(page) => IoAnswer::Page(Ok(page)),
                QueryAnswer::Declined(reason) => IoAnswer::QueryUnsupported(reason),
                QueryAnswer::Failed(message) => IoAnswer::Page(Err(message)),
            },
            IoRequest::QueryRows {
                collection,
                query,
                project: RowProjection::Ids,
                ..
            } => match self.source.query_ids(collection, query) {
                QueryAnswer::Rows(page) => IoAnswer::IdPage(Ok(page)),
                QueryAnswer::Declined(reason) => IoAnswer::QueryUnsupported(reason),
                QueryAnswer::Failed(message) => IoAnswer::IdPage(Err(message)),
            },
            IoRequest::CommitRows { rows, collections } => IoAnswer::Committed(
                stored_rows(rows, collections).and_then(|rows| commit_on(self.source, &rows)),
            ),
            IoRequest::WriteRows { batch, collections } => match stored_batch(batch, collections) {
                Err(error) => IoAnswer::Wrote(Err(error)),
                Ok(batch) => match self.source.write_batch(&batch) {
                    Some(outcomes) => IoAnswer::Wrote(outcomes),
                    None => {
                        IoAnswer::WriteUnsupported("the source has no conditional writes".to_string())
                    }
                },
            },
            IoRequest::CreateRow { collection, data, .. } => {
                IoAnswer::Row(self.source.create(collection, data))
            }
            IoRequest::WriteRow {
                collection,
                id,
                data,
                ..
            } => IoAnswer::Row(self.source.write(collection, id, data)),
            IoRequest::DeleteRow { collection, id, .. } => {
                IoAnswer::Deleted(self.source.delete(collection, id))
            }
            IoRequest::CallService {
                service,
                method,
                args,
                key,
                caller,
                ..
            } => IoAnswer::Service(match &self.service {
                Some(handler) => {
                    handler.call(service, method, args, key.as_deref(), caller.as_ref())
                }
                None => Err(unprovided(request).message),
            }),
            IoRequest::CancelCall { key } => IoAnswer::Cancelled(match &self.service {
                Some(handler) => handler.cancel(key),
                None => Ok(()),
            }),
            IoRequest::Substrate { op, args, asker, .. } => IoAnswer::Substrate(match self.substrate {
                Some(handler) => handler.run_as(asker, op, args),
                None => Err(unprovided(request).substrate_failure()),
            }),
            IoRequest::GuestWork { work, .. } => IoAnswer::Substrate(work.run()),
            IoRequest::Guest { .. } => IoAnswer::Substrate(Err(unprovided(request).substrate_failure())),
            _ => answer_ports_at(None, clock, request),
        }
    }

    /// [`Self::answer`], with the host's own asks answered by `ports`.
    pub fn answer_with_ports(&self, ports: &PortHost<'_>, request: &IoRequest) -> IoAnswer {
        match request {
            request if is_port_ask(request) => answer_ports(Some(ports), request),
            IoRequest::CancelCall { key } if os_completion_cancelled(ports, key) => IoAnswer::Cancelled(Ok(())),
            other => self.answer(other),
        }
    }
}

/// Whether `request` is one of the host's own port asks (secret, random, clock, credential, `os/`, prompt, tab, page
/// facts, delivery): the one table both blocking answers and the kernel's own answerer read.
pub(crate) fn is_port_ask(request: &IoRequest) -> bool {
    matches!(
        request,
        IoRequest::PageFacts { .. }
            | IoRequest::Prompt { .. }
            | IoRequest::Embed { .. }
            | IoRequest::Tab { .. }
            | IoRequest::Secret { .. }
            | IoRequest::SecretSet { .. }
            | IoRequest::SecretRotate { .. }
            | IoRequest::Random { .. }
            | IoRequest::Clock
            | IoRequest::Sealed { .. }
            | IoRequest::Os { .. }
            | IoRequest::CredentialStatus { .. }
            | IoRequest::CredentialForget { .. }
            | IoRequest::CredentialConnect { .. }
            | IoRequest::CredentialStoreList
            | IoRequest::CredentialEnvTails { .. }
            | IoRequest::CredentialStoreRead { .. }
            | IoRequest::CredentialStoreWrite { .. }
            | IoRequest::CredentialStoreRemove { .. }
            | IoRequest::CredentialStoreRotate
            | IoRequest::CredentialModeRead
            | IoRequest::CredentialModeWrite { .. }
            | IoRequest::Deliver { .. }
    )
}

/// What a blocking host holds to answer the kernel's secret, random, clock, credential and `os/` asks.
pub struct PortHost<'a> {
    pub secrets: &'a dyn SecretSource,
    /// The native `os/` answerer's grants and handles; `None` denies every `os/` ask.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub os: Option<&'a crate::os_host::OsHost<'a>>,
}

#[cfg(test)]
mod unprovided_tests {
    use super::*;
    use crate::embed::wire::IoAnswerWire;

    fn accepted(request: IoRequest) -> IoAnswer {
        let wire: IoAnswerWire = serde_json::from_str(r#"{"kind":"unprovided"}"#).expect("decodes");
        let pending = vec![PendingRequest { id: RequestId::from_raw(0), request }];
        let reply = IoReply { id: RequestId::from_raw(0), answer: wire.into() };
        let mut exchanges = accept_replies(&pending, vec![reply], &|_, answer| answer).expect("accepted");
        exchanges.remove(0).answer
    }

    #[test]
    fn an_unprovided_reply_is_answered_from_the_one_table() {
        let os = IoRequest::Os { op: OsOp::Cwd, args: Vec::new(), key: None, site: None, principal: None, orbital: None };
        assert_eq!(accepted(os.clone()), unprovided_answer(&os));
        assert!(matches!(accepted(os), IoAnswer::Os(Err(_))));

        let sign_out = IoRequest::Substrate { op: "auth/sign-out".to_string(), args: Vec::new(), key: None, site: None, asker: Default::default() };
        let IoAnswer::Substrate(Err(failure)) = accepted(sign_out.clone()) else { panic!("a substrate refusal") };
        assert_eq!(failure.message, "no host sign-out is configured for auth/sign-out");
        assert_eq!(accepted(sign_out.clone()), unprovided_answer(&sign_out));
    }

    #[test]
    fn a_commit_row_is_renamed_to_its_named_store_and_keeps_the_rest() {
        let row = RowCommit { entity_type: "E".into(), id: "1".into(), expected: Some(Value::Int(1)), write: RowCommitWrite::Delete };
        let collections = std::collections::BTreeMap::from([("E".to_string(), "es".to_string())]);
        let stored = stored_rows(std::slice::from_ref(&row), &collections).expect("a named store");
        assert_eq!(stored, vec![RowCommit { entity_type: "es".into(), ..row.clone() }]);
        assert!(stored_rows(&[row], &Default::default()).is_err(), "control: no store is named");
    }

    #[test]
    fn an_unanswered_read_row_fails_the_ask_not_the_dispatch() {
        let read = IoRequest::ReadRow { entity_type: "DevPersonaRow".into(), collection: "dev_personas".into(), id: "singleton".into() };
        assert!(matches!(accepted(read), IoAnswer::Row(Err(_))));
        let list = IoRequest::ListRows { entity_type: "E".into(), collection: "c".into(), limit: None };
        assert!(matches!(accepted(list), IoAnswer::Rows(Err(_))));
        let delete = IoRequest::DeleteRow { entity_type: "E".into(), collection: "c".into(), id: "1".into() };
        assert!(matches!(accepted(delete), IoAnswer::Deleted(Err(_))));
    }

    #[test]
    fn control_an_unanswered_http_ask_still_fails_as_a_service_error() {
        let call = IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: None, caller: None, record: None, site: None };
        assert_eq!(accepted(call), IoAnswer::Service(Err("Integration not configured: s.m".to_string())));
    }

    #[test]
    fn a_blocking_host_owns_its_service_handler_and_still_answers_after_the_caller_drops_its_own_handle() {
        let ask = IoRequest::CallService {
            service: "s".to_string(),
            method: "m".to_string(),
            args: Value::Null,
            key: None,
            caller: None,
            record: None,
            site: None,
        };
        let service: Arc<dyn ServiceHandler> = Arc::new(HostAnswered);
        let host = BlockingHost { source: &HostAnswered, service: Some(service.clone()), substrate: None };
        assert_eq!(Arc::strong_count(&service), 2, "the host holds its own reference to the handler");
        drop(service);
        assert_eq!(host.answer(&ask), IoAnswer::Service(Err(HOST_ANSWERED.to_string())));
    }

    #[test]
    fn control_a_blocking_host_without_a_service_handler_refuses_a_service_call_in_the_tables_words() {
        let ask = IoRequest::CallService {
            service: "s".to_string(),
            method: "m".to_string(),
            args: Value::Null,
            key: None,
            caller: None,
            record: None,
            site: None,
        };
        let host = BlockingHost { source: &HostAnswered, service: None, substrate: None };
        assert_eq!(host.answer(&ask), IoAnswer::Service(Err(unprovided(&ask).message)));
    }

    #[test]
    fn a_relayed_unprovided_client_ask_reaches_the_failure_route_with_the_tables_message() {
        use orbital_core_base::client_effect::HostAskCompletion;
        use orbital_core_base::host_ask::RelayedAnswer;
        use orbital_core_base::value::Value;
        let completion = HostAskCompletion {
            trait_name: "Clock".into(),
            success: Some("TICKED".into()),
            failure: Some("FAILED".into()),
            key: Some("k1".into()),
            ..HostAskCompletion::default()
        };
        let answer = orbital_core_base::host_ask::answer(r#"{"unprovided":"audio/clock"}"#).expect("decodes");
        assert_eq!(answer, RelayedAnswer::Unprovided { unprovided: "audio/clock".into() });
        let (event, payload) = crate::client::client_core::host_ask_route(&completion, &answer).expect("the failure route");
        assert_eq!(event, "FAILED");
        let fields = payload.as_object().expect("an object payload");
        assert_eq!(fields.get("error"), Some(&Value::string(unprovided_ask("audio/clock").message)));
        assert_eq!(fields.get("kind"), Some(&Value::string("unavailable")));
        assert_eq!(fields.get("key"), Some(&Value::string("k1")));
    }
}
