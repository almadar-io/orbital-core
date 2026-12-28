use super::*;
use std::time::Duration;
use std::sync::atomic::{AtomicUsize, Ordering};

fn call(id: u64, key: Option<&str>) -> PendingRequest {
    PendingRequest {
        id: RequestId(id),
        request: IoRequest::CallService {
            service: "svc".to_string(),
            method: "work".to_string(),
            args: Value::Null,
            key: key.map(str::to_string),
            caller: None,
            record: None,
            site: None,
        },
    }
}

fn widest_overlap(requests: &[PendingRequest]) -> (usize, Vec<IoReply>) {
    let inflight = AtomicUsize::new(0);
    let widest = AtomicUsize::new(0);
    let replies = answer_batch(requests, &|_| {
        let now = inflight.fetch_add(1, Ordering::SeqCst) + 1;
        widest.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        inflight.fetch_sub(1, Ordering::SeqCst);
        IoAnswer::Service(Ok(Value::Null))
    });
    (widest.load(Ordering::SeqCst), replies)
}

#[test]
fn keyed_calls_of_one_step_are_answered_at_the_same_time_and_in_request_order() {
    let requests = [call(7, Some("a")), call(8, Some("b")), call(9, Some("c"))];
    let (widest, replies) = widest_overlap(&requests);
    assert!(widest >= 2, "keyed calls ran one at a time: {widest}");
    let ids: Vec<RequestId> = replies.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![RequestId(7), RequestId(8), RequestId(9)]);
}

#[test]
fn control_unkeyed_calls_are_answered_one_at_a_time() {
    let requests = [call(1, None), call(2, None), call(3, None)];
    let (widest, replies) = widest_overlap(&requests);
    assert_eq!(widest, 1);
    assert_eq!(replies.len(), 3);
}

#[test]
fn a_panicking_answerer_becomes_a_failed_call_not_a_crashed_host() {
    let requests = [call(1, Some("a")), call(2, Some("b"))];
    let replies = answer_batch(&requests, &|request| match request {
        IoRequest::CallService { key: Some(key), .. } if key == "a" => panic!("boom"),
        _ => IoAnswer::Service(Ok(Value::Null)),
    });
    assert!(matches!(&replies[0].answer, IoAnswer::Service(Err(message)) if message.contains("panicked")));
    assert!(matches!(&replies[1].answer, IoAnswer::Service(Ok(_))));
}

fn port() -> IoPort {
    IoPort::new(Arc::new(HostAnswered), None, None)
}

struct Vaulted;

impl SecretSource for Vaulted {
    fn secret(&self, _: &str) -> Result<Option<String>, String> {
        Ok(Some("sk-live-999".to_string()))
    }
}

#[test]
fn no_debug_of_a_secret_ask_answer_or_journal_shows_a_secret_value() {
    let secret = "sk-live-999";
    let journal = vec![
        Exchange::new(
            IoRequest::Secret { name: "TOKEN".to_string(), principal: None },
            IoAnswer::Secret(Ok(Some((secret.to_string()).into()))),
        ),
        Exchange::new(
            IoRequest::SecretSet {
                name: "oauth2:t".to_string(),
                value: (secret.to_string()).into(),
                ttl_ms: 5,
                principal: None,
            },
            IoAnswer::SecretSet(Ok(())),
        ),
    ];
    let shown = format!("{journal:?} {:?}", ResumeError::Diverged {
        recorded: Box::new(journal[1].request.clone()),
        got: Box::new(journal[0].request.clone()),
    });
    assert!(!shown.contains(secret), "leaked: {shown}");
    assert!(shown.contains("TOKEN") && shown.contains("oauth2:t"), "control: names are shown");
}

#[test]
fn a_connect_ask_in_the_journal_shows_neither_the_code_nor_the_verifier() {
    use crate::credential_admin::{ClientAuth, CredentialGrant};
    let grant = CredentialGrant {
        name: "TOKEN".to_string(),
        principal: Some("u1".to_string()),
        token_endpoint: "https://auth.example/token".to_string(),
        grant: "authorization_code".to_string(),
        code: "one-time-code".into(),
        redirect_uri: "https://app.example/cb".to_string(),
        verifier: Some("pkce-verifier".into()),
        client_id: "CLIENT_ID".to_string(),
        client_secret: Some("CLIENT_SECRET".to_string()),
        client_auth: ClientAuth::Basic,
        scopes: vec!["openid".to_string()],
        refresh_credential: None,
        assertion: None,
        json_token: None,
        client_credentials: None,
    };
    let ask = IoRequest::CredentialConnect { grant: Box::new(grant) };
    let answer = answer_ports(None, &ask);
    let shown = format!("{:?}", Exchange::new(ask, answer));
    assert!(!shown.contains("one-time-code") && !shown.contains("pkce-verifier"), "leaked: {shown}");
    assert!(shown.contains("TOKEN") && shown.contains("CLIENT_ID") && shown.contains("Unavailable"), "control: names and the outcome show: {shown}");
}

#[test]
fn a_blocking_random_answer_is_fresh_csprng_output_of_the_asked_length() {
    let ask = IoRequest::Random { bytes: 32 };
    let (IoAnswer::Random(Ok(a)), IoAnswer::Random(Ok(b))) =
        (answer_ports(None, &ask), answer_ports(None, &ask))
    else {
        panic!("expected random bytes")
    };
    let (a, b) = (a.expose(), b.expose());
    assert_eq!((a.len(), b.len()), (32, 32));
    assert_ne!(a, b);
    assert!(a.iter().any(|byte| *byte != 0));
}

#[test]
fn a_pinned_dispatch_clock_answers_the_clock_ask_without_asking_the_host() {
    let pinned: crate::config::DispatchClock = Arc::new(|| 1_700_000_000_123.0);
    let port = port().with_clock(Some(pinned));
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| port.clock());
    assert_eq!(out, Ok(1_700_000_000_123));
    assert!(end.pending.is_empty() && end.diverged.is_none(), "{:?}", end.pending);
}

#[test]
fn control_with_no_pinned_clock_the_clock_ask_goes_to_the_host() {
    let port = port();
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| port.clock());
    assert!(matches!(end.pending.as_slice(), [IoRequest::Clock]));
}

#[test]
fn a_random_ask_is_journaled_and_replayed_without_asking_again() {
    let port = port();
    let ask = IoRequest::Random { bytes: 4 };
    let recorded = vec![Exchange::new(ask, IoAnswer::Random(Ok((vec![1, 2, 3, 4]).into())))];
    let (bytes, end) = port.run_step_as(recorded.clone(), Default::default(), Default::default(), |port| port.random(4));
    assert_eq!(bytes, Ok(vec![1, 2, 3, 4]));
    assert!(end.pending.is_empty() && end.diverged.is_none());
    let (_, end) = port.run_step_as(recorded, Default::default(), Default::default(), |port| port.random(5));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
}

fn os_ask(op: OsOp, path: &str) -> IoRequest {
    IoRequest::Os { op, args: vec![Value::string(path.to_string())], key: None, site: None, principal: None, orbital: None }
}

fn os_ok() -> IoAnswer {
    IoAnswer::Os(Ok((Value::object(orbital_core_base::value::ValueMap::from_iter([(
        "data".into(),
        Value::bytes(b"hi".to_vec()),
    )]))).into()))
}

#[test]
fn an_os_ask_is_journaled_and_replayed_without_asking_again() {
    let port = port();
    let args = [Value::string("/a")];
    let recorded = vec![Exchange::new(os_ask(OsOp::ReadFile, "/a"), os_ok())];
    let (out, end) = port.run_step_as(recorded.clone(), Default::default(), Default::default(), |port| port.os(OsOp::ReadFile, &args, None, None, None));
    assert_eq!(out.map(|v| v.get_path("data").map(std::borrow::Cow::into_owned)), Ok(Some(Value::bytes(b"hi".to_vec()))));
    assert!(end.pending.is_empty() && end.diverged.is_none());
}

#[test]
fn a_changed_os_ask_is_diverged() {
    let port = port();
    let recorded = vec![Exchange::new(os_ask(OsOp::ReadFile, "/a"), os_ok())];
    let other_path = [Value::string("/b")];
    let (_, end) = port.run_step_as(recorded.clone(), Default::default(), Default::default(), |port| port.os(OsOp::ReadFile, &other_path, None, None, None));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
    let same_path = [Value::string("/a")];
    let (_, end) = port.run_step_as(recorded.clone(), Default::default(), Default::default(), |port| port.os(OsOp::WriteFile, &same_path, None, None, None));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
    let (_, end) = port.run_step_as(recorded, Default::default(), Default::default(), |port| port.os(OsOp::ReadFile, &same_path, Some("k"), None, None));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
}

#[test]
fn an_os_failure_answer_replays_as_the_same_failure() {
    let port = port();
    let failure = OsError::new(OsErrorKind::NotFound, "no such file");
    let recorded = vec![Exchange::new(os_ask(OsOp::Stat, "/gone"), IoAnswer::Os(Err(failure.clone())))];
    let (out, end) = port.run_step_as(recorded, Default::default(), Default::default(), |port| port.os(OsOp::Stat, &[Value::string("/gone")], None, None, None));
    assert_eq!(out, Err(failure));
    assert!(end.diverged.is_none());
}

#[test]
fn an_os_ask_is_answered_only_by_an_os_answer_or_a_cancel() {
    let ask = os_ask(OsOp::ReadFile, "/a");
    assert!(os_ok().answers(&ask));
    assert!(IoAnswer::ServiceCancelled.answers(&ask));
    assert!(!IoAnswer::Random(Ok((vec![1]).into())).answers(&ask));
    assert!(!IoAnswer::Clock(Ok(1)).answers(&ask));
    assert!(!os_ok().answers(&IoRequest::Random { bytes: 1 }));
    assert!(!os_ok().answers(&IoRequest::CancelCall { key: "k".into() }));
}

#[test]
fn only_a_streaming_os_ask_carries_the_call_site() {
    let port = port();
    let site = CallSite {
        orbital: None,
        trait_name: "T".into(),
        follow_on: false,
        entity_id: "singleton".to_string(),
        emit: CallRoutes::default(),
    };
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.set_call_site(Some(site.clone()));
        port.os(OsOp::ReadFile, &[Value::Null], None, None, None)
    });
    let [IoRequest::Os { site: asked, .. }] = end.pending.as_slice() else { panic!("expected a pending os ask") };
    assert!(asked.is_none());
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.set_call_site(Some(site.clone()));
        port.os(OsOp::StdinRead, &[], Some("k"), None, None)
    });
    let [IoRequest::Os { site, key, .. }] = end.pending.as_slice() else { panic!("expected a pending os ask") };
    assert_eq!(site.as_ref().map(|s| s.trait_name.clone()), Some("T".to_string()));
    assert_eq!(key.as_deref(), Some("k"));
}

fn routed_site() -> CallSite {
    CallSite {
        orbital: None,
        trait_name: "T".into(),
        follow_on: false,
        entity_id: "singleton".to_string(),
        emit: CallRoutes { success: Some("DONE".into()), failure: Some("FAILED".into()), ..CallRoutes::default() },
    }
}

fn wait_ask(key: Option<&str>, site: Option<CallSite>) -> IoRequest {
    IoRequest::Os { op: OsOp::Wait, args: vec![Value::Number(7.0)], key: key.map(str::to_string), site, principal: None, orbital: None }
}

#[test]
fn a_keyed_wait_under_a_completion_route_carries_the_call_site_and_the_controls_do_not() {
    let port = port();
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.set_call_site(Some(routed_site()));
        port.os(OsOp::Wait, &[Value::Number(7.0)], Some("k"), None, None)
    });
    let [IoRequest::Os { site, .. }] = end.pending.as_slice() else { panic!("expected a pending os ask") };
    assert_eq!(site.as_ref().map(|s| s.emit.success.clone()), Some(Some("DONE".to_string())));
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.set_call_site(Some(routed_site()));
        port.os(OsOp::Wait, &[Value::Number(7.0)], None, None, None)
    });
    let [IoRequest::Os { site, .. }] = end.pending.as_slice() else { panic!("expected a pending os ask") };
    assert!(site.is_none());
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.set_call_site(Some(routed_site()));
        port.os(OsOp::Stat, &[Value::Null], Some("k"), None, None)
    });
    let [IoRequest::Os { site, .. }] = end.pending.as_slice() else { panic!("expected a pending os ask") };
    assert_eq!(site.as_ref().map(|s| s.emit.success.clone()), Some(Some("DONE".to_string())));
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.set_call_site(Some(CallSite { emit: CallRoutes::default(), ..routed_site() }));
        port.os(OsOp::Wait, &[Value::Number(7.0)], Some("k"), None, None)
    });
    let [IoRequest::Os { site, .. }] = end.pending.as_slice() else { panic!("expected a pending os ask") };
    assert!(site.is_none());
}

#[test]
fn keyed_wait_and_finite_fs_with_a_call_site_may_be_answered_deferred() {
    let deferred = IoAnswer::ServiceDeferred;
    assert!(deferred.answers(&wait_ask(Some("k"), Some(routed_site()))));
    assert!(!deferred.answers(&wait_ask(None, Some(routed_site()))));
    assert!(!deferred.answers(&wait_ask(Some("k"), None)));
    let stat = IoRequest::Os { op: OsOp::Stat, args: vec![Value::Null], key: Some("k".into()), site: Some(routed_site()), principal: None, orbital: None };
    assert!(deferred.answers(&stat));
    let stat_without_site = IoRequest::Os { op: OsOp::Stat, args: vec![Value::Null], key: Some("k".into()), site: None, principal: None, orbital: None };
    assert!(!deferred.answers(&stat_without_site));
    let stat_without_key = IoRequest::Os { op: OsOp::Stat, args: vec![Value::Null], key: None, site: Some(routed_site()), principal: None, orbital: None };
    assert!(!deferred.answers(&stat_without_key));
    assert!(os_ok().answers(&wait_ask(None, None)));
}

#[test]
fn a_deferred_wait_returns_null_with_the_deferred_verdict_and_a_plain_answer_leaves_none() {
    let port = port();
    let ask = wait_ask(Some("k"), Some(routed_site()));
    let args = [Value::Number(7.0)];
    let ((out, verdict), end) = port.run_step_as(vec![Exchange::new(ask.clone(), IoAnswer::ServiceDeferred)], Default::default(), Default::default(), |port| {
        port.set_call_site(Some(routed_site()));
        let out = port.os(OsOp::Wait, &args, Some("k"), None, None);
        (out, port.take_call_verdict())
    });
    assert_eq!(out, Ok(Value::Null));
    assert_eq!(verdict, Some(CallVerdict::Deferred));
    assert!(end.pending.is_empty() && end.diverged.is_none());
    let ((out, verdict), _) = port.run_step_as(vec![Exchange::new(ask, os_ok())], Default::default(), Default::default(), |port| {
        port.set_call_site(Some(routed_site()));
        let out = port.os(OsOp::Wait, &args, Some("k"), None, None);
        (out, port.take_call_verdict())
    });
    assert!(out.is_ok_and(|v| v.get_path("data").is_some()));
    assert_eq!(verdict, None);
}

#[test]
fn the_native_answerer_is_reached_through_the_one_dispatch_point() {
    let ask = os_ask(OsOp::ReadFile, "/a");
    assert!(matches!(answer_ports(None, &ask), IoAnswer::Os(Err(OsError { kind: OsErrorKind::Unsupported, .. }))));
    assert!(!matches!(answer_ports(None, &IoRequest::CancelCall { key: "k".into() }), IoAnswer::Os(_)));
}

#[test]
fn a_secret_ask_for_another_principal_diverges_from_the_recorded_one() {
    let port = port();
    let recorded = vec![Exchange::new(
        IoRequest::Secret { name: "t".into(), principal: Some("u1".into()) },
        IoAnswer::Secret(Ok(Some("v".into()))),
    )];
    let (value, end) = port.run_step_as(recorded.clone(), Default::default(), Default::default(), |port| port.secret("t", Some("u1")));
    assert_eq!(value, Ok(Some(Secret::new("v".to_string()))));
    assert!(end.diverged.is_none());
    let (_, end) = port.run_step_as(recorded.clone(), Default::default(), Default::default(), |port| port.secret("t", Some("u2")));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
    let (_, end) = port.run_step_as(recorded, Default::default(), Default::default(), |port| port.secret("t", None));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
}

struct PerUser;

impl SecretSource for PerUser {
    fn secret(&self, _: &str) -> Result<Option<String>, String> {
        Ok(Some("app".to_string()))
    }
    fn secret_of(&self, name: &str, principal: Option<&str>) -> Result<Option<String>, String> {
        match principal {
            None => self.secret(name),
            Some("u1") => Ok(Some("mine".to_string())),
            Some(_) => Ok(None),
        }
    }
    fn forget_of(&self, _: &str, principal: Option<&str>) -> Result<(), String> {
        principal.map(|_| ()).ok_or_else(|| "no app-wide forget".to_string())
    }
}

#[test]
fn a_blocking_host_answers_credential_asks_per_principal() {
    let host = PortHost { secrets: &PerUser, os: None };
    let status = |principal: Option<&str>| {
        answer_ports(
            Some(&host),
            &IoRequest::CredentialStatus { name: "t".into(), principal: principal.map(str::to_string) },
        )
    };
    assert_eq!(status(Some("u1")), IoAnswer::CredentialStatus(Ok(crate::credential_admin::CredentialStanding::of(true))));
    assert_eq!(status(Some("u2")), IoAnswer::CredentialStatus(Ok(crate::credential_admin::CredentialStanding::of(false))));
    let forget = answer_ports(
        Some(&host),
        &IoRequest::CredentialForget { name: "t".into(), principal: Some("u1".into()) },
    );
    assert_eq!(forget, IoAnswer::CredentialForget(Ok(())));
    assert_eq!(
        answer_ports(None, &IoRequest::CredentialStatus { name: "t".into(), principal: None }),
        IoAnswer::CredentialStatus(Err(NO_PORT_HOST.to_string()))
    );
}

#[test]
fn a_default_secret_source_keeps_no_user_credentials() {
    let user = Vaulted.secret_of("t", Some("u1"));
    assert!(user.is_err(), "{user:?}");
    assert_eq!(Vaulted.secret_of("t", None), Ok(Some("sk-live-999".to_string())));
    assert!(Vaulted.forget_of("t", Some("u1")).is_err());
}

fn keyed(key: &str) -> IoRequest {
    IoRequest::CallService {
        service: "svc".into(),
        method: "go".into(),
        args: Value::Null,
        key: Some(key.into()),
        caller: None,
        record: None,
        site: None,
    }
}

fn answered(key: &str, text: &str) -> Exchange {
    Exchange::new(
        keyed(key),
        IoAnswer::Service(Ok(Value::string(text))),
    )
}

fn call_keyed(port: &IoPort, key: &str) -> Result<Value, String> {
    port.call("svc", "go", &Value::Null, Some(key), None)
}

fn call_unkeyed(port: &IoPort) -> Result<Value, String> {
    port.call("svc", "go", &Value::Null, None, None)
}

#[test]
fn keyed_calls_are_all_pending_in_issue_order_and_each_returns_the_deferred_value() {
    let port = port();
    let ((out, verdict), end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        (
            (call_keyed(&port, "a"), call_keyed(&port, "b"), call_keyed(&port, "c")),
            port.take_call_verdict(),
        )
    });
    assert_eq!(out, (Ok(Value::Null), Ok(Value::Null), Ok(Value::Null)));
    assert_eq!(end.pending.as_slice(), vec![keyed("a"), keyed("b"), keyed("c")].as_slice());
    assert!(end.diverged.is_none());
    assert_eq!(verdict, Some(CallVerdict::Deferred));
}

#[test]
fn control_an_unkeyed_ask_is_the_one_pending_request_and_withholds_every_later_ask() {
    let port = port();
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        (
            call_unkeyed(&port),
            call_keyed(&port, "a"),
            call_unkeyed(&port),
        )
    });
    assert_eq!(out.0, Err(AWAITING_HOST.to_string()));
    assert_eq!(out.1, Err(AWAITING_HOST.to_string()));
    assert_eq!(out.2, Err(AWAITING_HOST.to_string()));
    assert_eq!(end.pending.len(), 1);
    assert!(matches!(
        &end.pending[0],
        IoRequest::CallService { key: None, .. }
    ));
}

#[test]
fn control_an_unkeyed_ask_after_keyed_ones_is_withheld_and_not_recorded() {
    let port = port();
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        (
            call_keyed(&port, "a"),
            call_unkeyed(&port),
            call_keyed(&port, "b"),
        )
    });
    assert_eq!(out.0, Ok(Value::Null));
    assert_eq!(out.1, Err(AWAITING_HOST.to_string()));
    assert_eq!(out.2, Err(AWAITING_HOST.to_string()));
    assert_eq!(end.pending.as_slice(), vec![keyed("a")].as_slice());
}

#[test]
fn a_keyed_call_is_served_its_answer_by_key_whatever_order_the_journal_holds() {
    let port = port();
    let expected = (Ok(Value::string("A")), Ok(Value::string("B")));
    for journal in [
        vec![answered("a", "A"), answered("b", "B")],
        vec![answered("b", "B"), answered("a", "A")],
    ] {
        let (out, end) =
            port.run_step_as(journal, Default::default(), Default::default(), |port| (call_keyed(&port, "a"), call_keyed(&port, "b")));
        assert_eq!(out, expected);
        assert!(end.pending.is_empty() && end.diverged.is_none());
    }
}

#[test]
fn control_a_keyed_call_whose_request_changed_since_it_was_recorded_diverges() {
    let port = port();
    let (_, end) = port.run_step_as(vec![answered("a", "A")], Default::default(), Default::default(), |port| {
        port.call("svc", "go", &Value::Bool(true), Some("a"), None)
    });
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
    let (_, end) = port.run_step_as(vec![answered("a", "A")], Default::default(), Default::default(), |port| call_keyed(&port, "b"));
    assert!(end.diverged.is_none());
    assert_eq!(end.pending.as_slice(), vec![keyed("b")].as_slice());
}

#[test]
fn a_key_used_twice_in_one_step_is_a_visible_error_and_the_first_call_stands() {
    let port = port();
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        (call_keyed(&port, "a"), call_keyed(&port, "a"))
    });
    assert_eq!(out.0, Ok(Value::Null));
    assert!(
        out.1
            .as_ref()
            .is_err_and(|e| e.contains("already used by another call")),
        "{:?}",
        out.1
    );
    assert_eq!(end.pending.as_slice(), vec![keyed("a")].as_slice());
    let (out, end) = port.run_step_as(vec![answered("a", "A")], Default::default(), Default::default(), |port| {
        (call_keyed(&port, "a"), call_keyed(&port, "a"))
    });
    assert_eq!(out.0, Ok(Value::string("A")));
    assert!(
        out.1
            .as_ref()
            .is_err_and(|e| e.contains("already used by another call")),
        "{:?}",
        out.1
    );
    assert!(end.pending.is_empty());
}

#[test]
fn cancelling_a_pending_keyed_call_removes_only_that_request_and_the_cancel_asks_nothing() {
    let port = port();
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        let _ = call_keyed(&port, "a");
        let _ = call_keyed(&port, "b");
        let _ = call_keyed(&port, "c");
        port.cancel("b")
    });
    assert_eq!(out, Ok(()));
    assert_eq!(end.pending.as_slice(), vec![keyed("a"), keyed("c")].as_slice());
}

#[test]
fn control_cancelling_a_key_that_is_not_pending_in_the_step_is_an_ask_of_its_own() {
    let port = port();
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        let _ = call_keyed(&port, "a");
        port.cancel("zzz")
    });
    assert_eq!(out, Err(AWAITING_HOST.to_string()));
    assert_eq!(end.pending.as_slice(), vec![keyed("a")].as_slice());
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| port.cancel("zzz"));
    assert_eq!(out, Err(AWAITING_HOST.to_string()));
    assert_eq!(
        end.pending.as_slice(),
        [IoRequest::CancelCall { key: "zzz".into() }]
    );
}

#[test]
fn a_cancelled_call_replays_without_diverging_from_the_answers_of_the_others() {
    let port = port();
    let (out, end) = port.run_step_as(vec![answered("b", "B")], Default::default(), Default::default(), |port| {
        let _ = call_keyed(&port, "a");
        let kept = call_keyed(&port, "b");
        (kept, port.cancel("a"))
    });
    assert_eq!(out, (Ok(Value::string("B")), Ok(())));
    assert!(end.pending.is_empty() && end.diverged.is_none());
}

#[test]
fn replies_in_any_order_become_the_same_exchanges_in_issue_order() {
    let pending: Vec<PendingRequest> = ["a", "b", "c"]
        .iter()
        .enumerate()
        .map(|(i, key)| PendingRequest {
            id: RequestId::from_raw(i as u64),
            request: keyed(key),
        })
        .collect();
    let reply = |i: u64| IoReply {
        id: RequestId::from_raw(i),
        answer: IoAnswer::Service(Ok(Value::Number(i as f64))),
    };
    let in_order = accept_replies(&pending, vec![reply(0), reply(1), reply(2)], &|_, answer| answer).unwrap();
    for order in [[2, 1, 0], [1, 2, 0], [0, 2, 1], [2, 0, 1], [1, 0, 2]] {
        let got = accept_replies(&pending, order.iter().map(|i| reply(*i)).collect(), &|_, answer| answer).unwrap();
        assert_eq!(got.len(), in_order.len());
        for (g, e) in got.iter().zip(&in_order) {
            assert!(g.request == e.request && g.answer == e.answer);
        }
    }
}

#[test]
fn replies_that_do_not_fit_the_pending_requests_are_refused_by_kind() {
    let pending: Vec<PendingRequest> = ["a", "b"]
        .iter()
        .enumerate()
        .map(|(i, key)| PendingRequest {
            id: RequestId::from_raw(i as u64),
            request: keyed(key),
        })
        .collect();
    let reply = |i: u64| IoReply {
        id: RequestId::from_raw(i),
        answer: IoAnswer::Service(Ok(Value::Null)),
    };
    assert!(
        matches!(accept_replies(&pending, vec![reply(1)], &|_, answer| answer), Err(ResumeError::Unanswered(id)) if id.raw() == 0)
    );
    assert!(
        matches!(accept_replies(&pending, vec![reply(0), reply(1), reply(7)], &|_, answer| answer), Err(ResumeError::Unknown(id)) if id.raw() == 7)
    );
    assert!(
        matches!(accept_replies(&pending, vec![reply(0), reply(0), reply(1)], &|_, answer| answer), Err(ResumeError::Duplicate(id)) if id.raw() == 0)
    );
    assert!(accept_replies(&pending, vec![reply(1), reply(0)], &|_, answer| answer).is_ok());
}

#[test]
fn a_keyed_os_ask_may_be_left_pending_and_an_unkeyed_one_may_not() {
    let deferred = |request: IoRequest| {
        accept_replies(
            &[PendingRequest { id: RequestId::from_raw(0), request }],
            vec![IoReply { id: RequestId::from_raw(0), answer: IoAnswer::ServiceDeferred }],
            &|_, answer| answer,
        )
    };
    let os = |key: Option<&str>| IoRequest::Os {
        op: OsOp::Getenv,
        args: vec![Value::string("HOME")],
        key: key.map(str::to_string),
        site: None, principal: None, orbital: None
    };
    assert!(deferred(os(Some("home"))).is_ok(), "a keyed os/getenv may stay pending");
    assert!(
        matches!(deferred(os(None)), Err(ResumeError::WrongKind(_))),
        "control: an unkeyed os ask has nothing to answer it later"
    );
}

fn seed_of(byte: u8) -> [u8; 32] {
    let mut seed = [byte; 32];
    seed[0] = byte.wrapping_add(1);
    seed
}

fn ecdh_peer() -> String {
    let peer = p256::SecretKey::from_slice(&[7u8; 32]).expect("scalar").public_key();
    let point = p256::elliptic_curve::sec1::ToEncodedPoint::to_encoded_point(&peer, false);
    orbital_core_base::codec::base64_encode(point.as_bytes())
}

fn ecdh_compute(peer: &str, runs: Arc<AtomicUsize>) -> impl FnMut([u8; 32]) -> Value {
    let peer = orbital_core_base::codec::base64_decode(peer).expect("base64");
    move |seed| {
        runs.fetch_add(1, Ordering::SeqCst);
        match orbital_core_base::codec::ecdh_p256_ephemeral(&peer, seed) {
            Some(exchange) => Value::object(ValueMap::from_iter([
                ("public".into(), Value::string(orbital_core_base::codec::base64_encode(&exchange.public))),
                ("shared".into(), Value::string(orbital_core_base::codec::base64_encode(&exchange.shared))),
            ])),
            None => Value::Null,
        }
    }
}

fn sealed_args(peer: &str) -> Vec<Value> {
    vec![Value::string(peer.to_string())]
}

fn journal_text(journal: &[Exchange]) -> String {
    let mut text = format!("{journal:?}");
    for exchange in journal {
        if let IoRequest::Sealed { args, .. } = &exchange.request {
            text.push_str(&serde_json::to_string(args).expect("args json"));
        }
        if let IoAnswer::Sealed(Ok(value)) = &exchange.answer {
            text.push_str(&serde_json::to_string(value).expect("answer json"));
        }
    }
    text
}

fn forms_of(bytes: &[u8]) -> Vec<String> {
    vec![
        orbital_core_base::codec::hex(bytes),
        orbital_core_base::codec::base64_encode(bytes),
        format!("{bytes:?}"),
    ]
}

#[test]
fn a_sealed_operator_journals_its_output_only_and_a_replay_answers_without_running_it() {
    use p256::elliptic_curve::rand_core::SeedableRng;
    let peer = ecdh_peer();
    let seed = seed_of(0x40);
    let runs = Arc::new(AtomicUsize::new(0));
    let port = port().with_entropy(move || Ok(seed));
    let (first, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.sealed("ecdh/p256-ephemeral", &sealed_args(&peer), &mut ecdh_compute(&peer, Arc::clone(&runs)))
    });
    let first = first.expect("an exchange");
    assert!(end.pending.is_empty() && end.diverged.is_none());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(matches!(end.journal.as_slice(), [Exchange { request: IoRequest::Sealed { .. }, answer: IoAnswer::Sealed(Ok(_)), .. }]));

    let mut rng = rand_chacha::ChaCha20Rng::from_seed(seed);
    let scalar = p256::FieldBytes::from(p256::NonZeroScalar::random(&mut rng));
    let text = journal_text(&end.journal);
    for needle in forms_of(&seed).into_iter().chain(forms_of(scalar.as_slice())) {
        assert!(!text.contains(&needle), "the journal holds {needle}");
    }
    assert!(text.contains("ecdh/p256-ephemeral") && text.contains(&peer), "control: the operator and its operands are recorded");

    let replay_port = port_with_entropy_failing();
    let (again, end) = replay_port.run_step_as(end.journal, Default::default(), Default::default(), |port| {
        port.sealed("ecdh/p256-ephemeral", &sealed_args(&peer), &mut ecdh_compute(&peer, Arc::clone(&runs)))
    });
    assert_eq!(again.expect("replayed"), first, "a replay returns the recorded output");
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the operator is not run again");
    assert!(end.pending.is_empty() && end.diverged.is_none());
}

fn port_with_entropy_failing() -> IoPort {
    port().with_entropy(|| Err("a replay never draws entropy".to_string()))
}

#[test]
fn two_sealed_runs_outside_a_replay_draw_different_entropy() {
    let peer = ecdh_peer();
    let runs = Arc::new(AtomicUsize::new(0));
    let port = port();
    let run = || {
        port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
            port.sealed("ecdh/p256-ephemeral", &sealed_args(&peer), &mut ecdh_compute(&peer, Arc::clone(&runs)))
        })
        .0
        .expect("an exchange")
    };
    let (a, b) = (run(), run());
    assert_ne!(a, b, "fresh host entropy: the ephemeral key differs");
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    let direct = port.sealed("ecdh/p256-ephemeral", &sealed_args(&peer), &mut ecdh_compute(&peer, Arc::clone(&runs)));
    assert!(direct.is_ok(), "outside a step the operator runs in place");
}

#[test]
fn a_sealed_replay_whose_operands_changed_diverges_and_a_drawing_failure_is_an_error() {
    let peer = ecdh_peer();
    let runs = Arc::new(AtomicUsize::new(0));
    let recorded = {
        let port = port();
        port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
            port.sealed("ecdh/p256-ephemeral", &sealed_args(&peer), &mut ecdh_compute(&peer, Arc::clone(&runs)))
        })
        .1
        .journal
    };
    let port = port_with_entropy_failing();
    let (out, end) = port.run_step_as(recorded, Default::default(), Default::default(), |port| port.sealed("ecdh/p256-ephemeral", &sealed_args("AAAA"), &mut ecdh_compute(&peer, Arc::clone(&runs))));
    assert!(out.is_err() && matches!(end.diverged, Some(ResumeError::Diverged { .. })));
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| {
        port.sealed("ecdh/p256-ephemeral", &sealed_args(&peer), &mut ecdh_compute(&peer, Arc::clone(&runs)))
    });
    assert_eq!(out, Err("a replay never draws entropy".to_string()));
    assert!(end.journal.is_empty(), "nothing was recorded");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

fn recorded_service_call() -> Vec<Exchange> {
    let port = port();
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| call_unkeyed(&port));
    let request = end.pending[0].clone();
    vec![Exchange::new(request, IoAnswer::Service(Ok(Value::Null)))]
}

#[test]
fn g_orb_565_a_service_ask_that_diverges_names_the_divergence() {
    let port = port();
    let (out, end) = port.run_step_as(recorded_service_call(), Default::default(), Default::default(), |port| port.call("other", "go", &Value::Null, None, None));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
    let message = out.unwrap_err();
    assert!(message.contains("the replayed step asked for"), "{message}");
}

#[test]
fn g_orb_565_a_secret_ask_that_diverges_names_the_divergence_and_a_later_ask_repeats_it() {
    let port = port();
    let (out, end) = port.run_step_as(recorded_service_call(), Default::default(), Default::default(), |port| (port.secret("k", None), port.clock()));
    assert!(matches!(end.diverged, Some(ResumeError::Diverged { .. })));
    assert!(out.0.unwrap_err().contains("the replayed step asked for"));
    assert!(out.1.unwrap_err().contains("the replayed step asked for"));
}

#[test]
fn control_g_orb_565_a_withheld_ask_without_divergence_keeps_the_suspend_string() {
    let port = port();
    let (out, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| (call_unkeyed(&port), port.clock()));
    assert!(end.diverged.is_none());
    assert_eq!(out.0, Err(AWAITING_HOST.to_string()));
    assert_eq!(out.1, Err(AWAITING_HOST.to_string()));
}

#[test]
fn g_orb_565_a_sealed_replay_that_diverges_names_the_divergence() {
    let peer = ecdh_peer();
    let runs = Arc::new(AtomicUsize::new(0));
    let recorded = {
        let port = port();
        port.run_step_as(Vec::new(), Default::default(), Default::default(), |port| port.sealed("ecdh/p256-ephemeral", &sealed_args(&peer), &mut ecdh_compute(&peer, Arc::clone(&runs)))).1.journal
    };
    let port = port();
    let (out, _) = port.run_step_as(recorded, Default::default(), Default::default(), |port| port.sealed("ecdh/p256-ephemeral", &sealed_args("AAAA"), &mut ecdh_compute(&peer, Arc::clone(&runs))));
    assert!(out.unwrap_err().contains("the replayed step asked for"));
}

fn scoped_port() -> IoPort {
    port().with_scoped_keys()
}

fn step_key(port: &IoPort, owner: Option<(&str, &str)>) -> String {
    let step = StepHandle::mint(Vec::new(), Reads::default(), Asker::default());
    IoPort::stamp_step_owner(&step, owner);
    port.view(Some(step)).host_key_in(None, &run_scratch(), "list")
}

#[test]
fn a_keyed_ask_recorded_on_one_thread_keys_alike_when_replayed_on_another() {
    let port = scoped_port();
    let recorded = step_key(&port, Some(("MembersDevPersonas", "")));
    let replayed = std::thread::scope(|threads| threads.spawn(|| step_key(&port, Some(("MembersDevPersonas", "")))).join().unwrap());
    assert_eq!(recorded, replayed);
    assert_eq!(recorded, host_call_key(None, "MembersDevPersonas", "", "list"));
}

#[test]
fn control_a_step_stamped_for_another_owner_keys_apart() {
    let port = scoped_port();
    let recorded = step_key(&port, Some(("MembersDevPersonas", "")));
    let other = std::thread::scope(|threads| threads.spawn(|| step_key(&port, Some(("MembersInvite", "")))).join().unwrap());
    assert_ne!(recorded, other);
}

fn run_scratch() -> Arc<crate::kernel::run_scratch::RunScratch> {
    Arc::default()
}

#[test]
fn an_answerer_one_run_installs_is_not_seen_by_another_runs_asks_on_the_same_port() {
    let port = scoped_port();
    let (mine, other) = (run_scratch(), run_scratch());
    let _installed = port.answer_now_in(
        Arc::clone(&mine),
        Arc::new(|request: &IoRequest| matches!(request, IoRequest::Random { .. }).then(|| IoAnswer::Random(Ok(vec![9, 9, 9, 9].into())))),
    );
    assert_ne!(port.view_in(None, other).random(4), Ok(vec![9, 9, 9, 9]), "another run's answerer answered this run's ask");
}

#[test]
fn control_the_run_that_installed_the_answerer_is_answered_by_it_on_any_thread() {
    let port = scoped_port();
    let mine = run_scratch();
    let _installed = port.answer_now_in(
        Arc::clone(&mine),
        Arc::new(|request: &IoRequest| matches!(request, IoRequest::Random { .. }).then(|| IoAnswer::Random(Ok(vec![9, 9, 9, 9].into())))),
    );
    let answered = std::thread::scope(|threads| threads.spawn(|| port.view_in(None, mine).random(4)).join().unwrap());
    assert_eq!(answered, Ok(vec![9, 9, 9, 9]));
}

#[test]
fn call_facts_set_outside_a_step_on_one_run_are_not_another_runs() {
    let port = scoped_port();
    let (mine, other) = (run_scratch(), run_scratch());
    port.view_in(None, Arc::clone(&mine)).set_substrate_call(None, Some("k".to_string()));
    assert_eq!(port.view_in(None, other).scratch().substrate_key.lock().clone(), None, "another run's call facts leaked into this one's asks");
    assert_eq!(port.view_in(None, mine).scratch().substrate_key.lock().clone(), Some("k".to_string()));
}

#[test]
fn control_g_orbital_core_327_an_ask_before_the_owner_stamp_keys_apart_from_one_after_it() {
    let port = scoped_port();
    let unstamped = step_key(&port, None);
    let stamped = step_key(&port, Some(("MembersDevPersonas", "")));
    assert_ne!(unstamped, stamped, "dispatch stamps the owner before the entity read and guards so record and replay agree");
}

fn guest_commit_in(contained: bool) -> (Result<Option<Value>, String>, bool) {
    let port = scoped_port();
    let run = run_scratch();
    let _installed = port.answer_kernel_in(Arc::clone(&run), KernelRowChecks { program: Arc::new(orbital_core_base::sync::RwLock::new(Arc::new(Default::default()))), contained });
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&ran);
    let work = GuestWorkOnce::of(Box::new(move || {
        seen.store(true, Ordering::SeqCst);
        Ok(Value::Null)
    }));
    let step = StepHandle::mint(Vec::new(), Reads::default(), Asker::default());
    let out = port.view_in(Some(step), run).guest_work_at("kernel/submit", work, Vec::new(), None, None).map_err(|failure| failure.message);
    (out, ran.load(Ordering::SeqCst))
}

#[test]
fn a_commit_into_a_guest_from_a_guest_with_no_host_parks_for_its_drive() {
    let (out, ran) = guest_commit_in(true);
    assert_eq!(out, Err(AWAITING_HOST.to_string()));
    assert!(!ran, "the drive serves it, never the ask point");
}

#[test]
fn control_a_commit_into_a_guest_from_a_kernel_with_a_host_is_the_host_s_ask_and_parks() {
    let (out, ran) = guest_commit_in(false);
    assert_eq!(out, Err(AWAITING_HOST.to_string()));
    assert!(!ran);
}

fn delete_row() -> IoRequest {
    IoRequest::DeleteRow { entity_type: "T".to_string(), collection: "t".to_string(), id: "1".to_string() }
}

fn ask_delete(port: &IoPort) -> (bool, bool) {
    let _ = port.ask(delete_row);
    (port.answered_again(), port.ask_withheld())
}

#[test]
fn an_answer_an_earlier_run_of_the_step_claimed_is_answered_again() {
    let journal = vec![Exchange::new(delete_row(), IoAnswer::Deleted(Ok(())))];
    let (first, end) = port().run_step_as(journal, Default::default(), Default::default(), ask_delete);
    assert_eq!(first, (false, false), "control: the first claim is new");
    let (second, _) = port().run_step_as(end.journal, Default::default(), Default::default(), ask_delete);
    assert_eq!(second, (true, false));
}

#[test]
fn control_an_ask_with_no_answer_is_withheld_and_not_answered_again() {
    let (asked, _) = port().run_step_as(Vec::new(), Default::default(), Default::default(), ask_delete);
    assert_eq!(asked, (false, true));
}
