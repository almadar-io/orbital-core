use orbital_core_base::json_value::from_json_value;
use super::*;

fn port() -> IoPort {
    IoPort::new(Arc::new(HostAnswered), None, None)
}

fn row(id: &str) -> Value {
    from_json_value(&(serde_json::json!({ "id": id }))).unwrap()
}

fn read(id: &str) -> IoRequest {
    IoRequest::ReadRow { entity_type: "T".to_string(), id: id.to_string(), collection: "T".to_string() }
}

fn read_answer(id: &str) -> Exchange {
    Exchange::new(read(id), IoAnswer::Row(Ok(row(id))))
}

#[test]
fn a_row_read_twice_in_a_dispatch_is_asked_once() {
    let port = port();
    let (found, end) = port.run_step_as(vec![read_answer("1")], Default::default(), Default::default(), |port| (port.find("T", "1"), port.find("T", "1")));
    assert!(matches!(&found, (Ok(Some(_)), Ok(Some(_)))), "{found:?}");
    assert!(end.pending.is_empty() && end.diverged.is_none());
}

#[test]
fn a_later_step_reads_what_an_earlier_one_was_answered_and_asks_only_for_a_new_row() {
    let port = port();
    let (_, first) = port.run_step_as(vec![read_answer("1")], Default::default(), Default::default(), |port| port.find("T", "1"));
    let (_, second) = port.run_step_as(Vec::new(), first.reads, Default::default(), |port| (port.find("T", "1"), port.find("T", "2")));
    assert_eq!(second.pending.as_slice(), &[read("2")]);
}

#[test]
fn control_a_write_to_the_entity_makes_the_next_read_ask_again() {
    let port = port();
    let write = Exchange::new(
        IoRequest::WriteRow { entity_type: "T".to_string(), id: "1".to_string(), data: row("1"), collection: "T".to_string() },
        IoAnswer::Row(Ok(row("1"))),
    );
    let (_, end) = port.run_step_as(vec![read_answer("1"), write], Default::default(), Default::default(), |port| {
        port.find("T", "1").unwrap();
        port.write("T", "1", &row("1")).unwrap();
        port.find("T", "1")
    });
    assert_eq!(end.pending.as_slice(), &[read("1")]);
}

#[test]
fn a_step_that_stops_for_the_host_keeps_none_of_its_reads() {
    let port = port();
    let (_, end) = port.run_step_as(vec![read_answer("1")], Default::default(), Default::default(), |port| (port.find("T", "1"), port.find("T", "2")));
    assert_eq!(end.pending.as_slice(), &[read("2")]);
    assert!(end.reads.is_empty(), "{:?}", end.reads.keys().collect::<Vec<_>>());
}

#[test]
fn an_ask_from_another_thread_during_a_step_is_not_journaled_into_it() {
    let port = port();
    let (_, end) = port.run_step_as(vec![read_answer("1")], Default::default(), Default::default(), |step| {
        std::thread::scope(|scope| {
            scope.spawn(|| port.find("T", "2")).join().unwrap().ok();
        });
        step.find("T", "1")
    });
    assert!(end.pending.is_empty() && end.diverged.is_none(), "{:?}", end.pending);
    assert_eq!(end.journal.len(), 1);
}

#[test]
fn control_the_steps_own_ask_is_journaled_into_it() {
    let port = port();
    let (_, end) = port.run_step_as(Vec::new(), Default::default(), Default::default(), |step| step.find("T", "2"));
    assert_eq!(end.pending.as_slice(), &[read("2")]);
}

#[test]
fn two_steps_of_two_ports_driven_on_one_thread_alternately_journal_into_their_own_ledgers() {
    let (first, second) = (port(), port());
    let (_, first_end) = first.run_step_as(vec![read_answer("1")], Default::default(), Default::default(), |first_step| {
        first_step.find("T", "1").unwrap();
        let (_, second_end) = second.run_step_as(vec![read_answer("2")], Default::default(), Default::default(), |second_step| {
            second_step.find("T", "2").unwrap();
            first_step.find("T", "3").ok();
            second_step.find("T", "4").ok();
        });
        assert_eq!(second_end.pending.as_slice(), &[read("4")]);
        assert_eq!(second_end.journal.len(), 1);
    });
    assert_eq!(first_end.pending.as_slice(), &[read("3")]);
    assert_eq!(first_end.journal.len(), 1);
    assert!(first_end.diverged.is_none());
}

#[test]
fn control_one_step_asking_twice_keeps_both_in_its_ledger() {
    let port = port();
    let (_, end) = port.run_step_as(vec![read_answer("1")], Default::default(), Default::default(), |step| {
        step.find("T", "1").unwrap();
        step.find("T", "3").ok();
    });
    assert_eq!(end.pending.as_slice(), &[read("3")]);
    assert_eq!(end.journal.len(), 1);
}
