//! The behaviour every [`SessionBackend`] must have.
//!
//! A backend proves itself by passing [`run_all`]: each case gets a fresh
//! backend and is run on its own task, so one failure is reported by name
//! together with the rest instead of hiding them. The cases describe what the
//! session manager relies on -- not how any backend happens to store things --
//! so they hold for a directory tree, a database, or a map in memory alike.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::{AssistantMessage, Message, UserMessage};
use chrono::{DateTime, Utc};
use serde_json::json;

use super::{LoadedMessages, SessionBackend, SessionStorage};
use crate::persistence::{SessionMetadata, SessionStatus, StoredMessage, TrajectoryEvent};
use crate::plan::{PlanItem, PlanItemStatus};

type Backend = Arc<dyn SessionBackend>;
type Case = fn(Backend) -> Pin<Box<dyn Future<Output = ()> + Send>>;

macro_rules! cases {
    ($($name:ident),* $(,)?) => {
        vec![$((stringify!($name), (|b| Box::pin($name(b))) as Case)),*]
    };
}

/// Runs every case, each against `make()`'s fresh backend (and whatever guard
/// keeps it alive, e.g. a temp directory). Panics listing every failed case.
pub async fn run_all<G, F>(make: F)
where
    F: Fn() -> (Backend, G),
{
    let mut failures = Vec::new();
    for (name, case) in all_cases() {
        let (backend, _guard) = make();
        if let Err(e) = tokio::spawn(case(backend)).await {
            let why = match e.try_into_panic() {
                Ok(p) => p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "panicked".to_string()),
                Err(e) => e.to_string(),
            };
            failures.push(format!("  {name}: {why}"));
        }
    }
    assert!(failures.is_empty(), "storage conformance failures:\n{}", failures.join("\n"));
}

/// The names of all cases, so a backend's own tests can assert none were dropped.
pub fn case_names() -> Vec<&'static str> {
    all_cases().into_iter().map(|(n, _)| n).collect()
}

fn all_cases() -> Vec<(&'static str, Case)> {
    cases![
        a_created_session_can_be_looked_up_with_its_metadata,
        a_lookup_miss_is_none_and_leaves_nothing_behind,
        a_session_is_found_even_when_the_hint_names_another_project,
        the_hinted_project_wins_when_it_has_the_session,
        creating_again_replaces_metadata_and_keeps_the_rest,
        a_fresh_session_has_empty_history_plan_trajectory_and_changes,
        messages_round_trip_with_their_flags_and_times,
        saving_messages_replaces_the_whole_history,
        the_plan_round_trips_and_is_replaced_not_merged,
        trajectory_events_come_back_in_the_order_they_were_appended,
        changes_come_back_oldest_first,
        last_activity_is_known_after_creation_and_moves_forward_on_save,
        sessions_do_not_see_each_others_data,
        list_reports_counts_and_the_last_user_message,
        list_can_be_narrowed_to_one_project,
        a_session_without_messages_lists_with_zero_count,
        delete_removes_the_session_and_says_whether_it_existed,
        delete_finds_a_session_filed_under_another_project,
        unsafe_ids_and_projects_are_refused,
        a_child_session_is_separate_from_its_parent_and_not_listed,
        concurrent_appends_are_all_kept,
    ]
}

// ---- helpers -------------------------------------------------------------

fn meta(project: &str, id: &str, name: &str) -> SessionMetadata {
    SessionMetadata {
        id: id.to_string(),
        name: name.to_string(),
        created_at: "2026-01-02T03:04:05+00:00".to_string(),
        model: Some("m".to_string()),
        status: SessionStatus::Active,
        project_name: project.to_string(),
        mode: Some("ask".to_string()),
        config: [("k".to_string(), "v".to_string())].into_iter().collect(),
        cwd: Some("/work/x".to_string()),
        project_id: None,
        owner: None,
    }
}

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + secs, 123_456_789).expect("valid timestamp")
}

fn user(text: &str) -> Message {
    Message::User(UserMessage::new(text))
}

fn assistant(text: &str) -> Message {
    Message::Assistant(AssistantMessage::new(
        LanguageModelResponseContentType::Text(text.to_string()),
        None,
    ))
}

fn history(items: &[(Message, bool)]) -> LoadedMessages {
    LoadedMessages {
        messages: items.iter().map(|(m, _)| m.clone()).collect(),
        compactable: items.iter().map(|(_, c)| *c).collect(),
        times: (0..items.len() as i64).map(at).collect(),
    }
}

/// Messages compared by what is stored for them (`Message` has no equality).
fn shape(m: &[Message]) -> Vec<serde_json::Value> {
    m.iter().map(|m| serde_json::to_value(StoredMessage::from(m)).expect("serialises")).collect()
}

async fn create(b: &Backend, project: &str, id: &str) -> Arc<dyn SessionStorage> {
    b.create(project, id, &meta(project, id, id)).await.expect("create succeeds")
}

fn user_event(text: &str) -> TrajectoryEvent {
    TrajectoryEvent::User { timestamp: "t".to_string(), content: text.to_string() }
}

fn content_of(e: &TrajectoryEvent) -> String {
    match e {
        TrajectoryEvent::User { content, .. } => content.clone(),
        other => panic!("unexpected event {other:?}"),
    }
}

// ---- cases ---------------------------------------------------------------

async fn a_created_session_can_be_looked_up_with_its_metadata(b: Backend) {
    create(&b, "proj", "s1").await;
    let found = b.lookup("proj", "s1").await.unwrap().expect("found");
    let m = found.load_metadata().await.unwrap();
    assert_eq!(m.id, "s1");
    assert_eq!(m.project_name, "proj");
    assert_eq!(m.model.as_deref(), Some("m"));
    assert_eq!(m.mode.as_deref(), Some("ask"));
    assert_eq!(m.cwd.as_deref(), Some("/work/x"));
    assert_eq!(m.config.get("k").map(String::as_str), Some("v"));
    assert_eq!(m.status, SessionStatus::Active);
}

async fn a_lookup_miss_is_none_and_leaves_nothing_behind(b: Backend) {
    assert!(b.lookup("proj", "ghost").await.unwrap().is_none());
    assert!(b.lookup("other", "ghost").await.unwrap().is_none());
    assert!(
        b.list(None).await.unwrap().is_empty(),
        "looking for a session that does not exist must not create one"
    );
    assert!(!b.delete("proj", "ghost").await.unwrap(), "nothing to delete");
    assert!(b.list(None).await.unwrap().is_empty());
}

async fn a_session_is_found_even_when_the_hint_names_another_project(b: Backend) {
    create(&b, "proj-a", "s1").await;
    let found = b.lookup("proj-b", "s1").await.unwrap().expect("found via the other project");
    assert_eq!(found.load_metadata().await.unwrap().project_name, "proj-a");
}

async fn the_hinted_project_wins_when_it_has_the_session(b: Backend) {
    b.create("proj-a", "dup", &meta("proj-a", "dup", "from a")).await.unwrap();
    b.create("proj-b", "dup", &meta("proj-b", "dup", "from b")).await.unwrap();
    let from_b = b.lookup("proj-b", "dup").await.unwrap().unwrap();
    assert_eq!(from_b.load_metadata().await.unwrap().name, "from b");
    let from_a = b.lookup("proj-a", "dup").await.unwrap().unwrap();
    assert_eq!(from_a.load_metadata().await.unwrap().name, "from a");
}

async fn creating_again_replaces_metadata_and_keeps_the_rest(b: Backend) {
    let first = create(&b, "proj", "s1").await;
    first.save_messages(history(&[(user("keep me"), true)])).await.unwrap();
    let again = b.create("proj", "s1", &meta("proj", "s1", "renamed")).await.unwrap();
    assert_eq!(again.load_metadata().await.unwrap().name, "renamed");
    assert_eq!(again.load_messages().await.unwrap().messages.len(), 1, "history survives");
}

async fn a_fresh_session_has_empty_history_plan_trajectory_and_changes(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    let m = s.load_messages().await.unwrap();
    assert!(m.messages.is_empty() && m.compactable.is_empty() && m.times.is_empty());
    assert!(s.load_plan().await.unwrap().is_empty());
    assert!(s.load_trajectory().await.unwrap().is_empty());
    assert!(s.load_changes().await.is_empty());
}

async fn messages_round_trip_with_their_flags_and_times(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    let h =
        history(&[(user("hello"), true), (assistant("hi there"), false), (user("again"), true)]);
    s.save_messages(h.clone()).await.unwrap();
    let back = b.lookup("proj", "s1").await.unwrap().unwrap().load_messages().await.unwrap();
    assert_eq!(shape(&back.messages), shape(&h.messages));
    assert_eq!(back.compactable, vec![true, false, true]);
    assert_eq!(back.times, h.times, "timestamps keep their full precision");
}

async fn saving_messages_replaces_the_whole_history(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    s.save_messages(history(&[(user("one"), true), (user("two"), true), (user("three"), true)]))
        .await
        .unwrap();
    s.save_messages(history(&[(user("only"), false)])).await.unwrap();
    let back = s.load_messages().await.unwrap();
    assert_eq!(back.messages.len(), 1);
    assert_eq!(back.compactable, vec![false]);
    s.save_messages(LoadedMessages::default()).await.unwrap();
    assert!(s.load_messages().await.unwrap().messages.is_empty(), "an empty save empties it");
}

async fn the_plan_round_trips_and_is_replaced_not_merged(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    let item = |id, order, status| PlanItem { id, order, content: format!("step {id}"), status };
    let plan = vec![item(1, 0, PlanItemStatus::Closed), item(2, 1, PlanItemStatus::InProgress)];
    s.save_plan(plan.clone()).await.unwrap();
    assert_eq!(s.load_plan().await.unwrap(), plan);
    let next = vec![item(9, 0, PlanItemStatus::Open)];
    s.save_plan(next.clone()).await.unwrap();
    assert_eq!(s.load_plan().await.unwrap(), next);
    s.save_plan(Vec::new()).await.unwrap();
    assert!(s.load_plan().await.unwrap().is_empty());
}

async fn trajectory_events_come_back_in_the_order_they_were_appended(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    for i in 0..5 {
        s.append_event(user_event(&format!("e{i}"))).await.unwrap();
    }
    let got: Vec<String> = s.load_trajectory().await.unwrap().iter().map(content_of).collect();
    assert_eq!(got, ["e0", "e1", "e2", "e3", "e4"]);
}

async fn changes_come_back_oldest_first(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    for i in 0..4 {
        s.append_change(json!({"n": i, "path": format!("f{i}")})).await.unwrap();
    }
    let got: Vec<i64> =
        s.load_changes().await.iter().map(|c| c["n"].as_i64().expect("n")).collect();
    assert_eq!(got, [0, 1, 2, 3]);
}

async fn last_activity_is_known_after_creation_and_moves_forward_on_save(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    let created = s.last_activity_at().await.expect("known right after creation");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    s.save_messages(history(&[(user("x"), true)])).await.unwrap();
    let saved = s.last_activity_at().await.expect("known after a save");
    assert!(saved > created, "a save is activity: {saved} should be after {created}");
}

async fn sessions_do_not_see_each_others_data(b: Backend) {
    let a = create(&b, "proj", "a").await;
    let c = create(&b, "proj", "c").await;
    a.save_messages(history(&[(user("a's"), true)])).await.unwrap();
    a.append_event(user_event("a's event")).await.unwrap();
    a.append_change(json!({"who": "a"})).await.unwrap();
    a.save_plan(vec![PlanItem {
        id: 1,
        order: 0,
        content: "a's".to_string(),
        status: PlanItemStatus::Open,
    }])
    .await
    .unwrap();
    assert!(c.load_messages().await.unwrap().messages.is_empty());
    assert!(c.load_trajectory().await.unwrap().is_empty());
    assert!(c.load_changes().await.is_empty());
    assert!(c.load_plan().await.unwrap().is_empty());
}

async fn list_reports_counts_and_the_last_user_message(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    // The last message is the assistant's: "last user message" must skip it.
    s.save_messages(history(&[
        (user("q1"), true),
        (assistant("a1"), true),
        (user("q2"), true),
        (assistant("a2"), true),
    ]))
    .await
    .unwrap();
    let entries = b.list(None).await.unwrap();
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e.metadata.id, "s1");
    assert_eq!(e.message_count, 4);
    assert_eq!(
        e.last_user_message_at,
        Some(at(2)),
        "the second user message, not the last message"
    );
    assert!(e.last_activity_at.is_some());
}

async fn list_can_be_narrowed_to_one_project(b: Backend) {
    create(&b, "proj-a", "a1").await;
    create(&b, "proj-a", "a2").await;
    create(&b, "proj-b", "b1").await;
    let ids = |v: Vec<crate::persistence::SessionListEntry>| {
        let mut ids: Vec<String> = v.into_iter().map(|e| e.metadata.id).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(b.list(None).await.unwrap()), ["a1", "a2", "b1"]);
    assert_eq!(ids(b.list(Some("proj-a")).await.unwrap()), ["a1", "a2"]);
    assert_eq!(ids(b.list(Some("proj-b")).await.unwrap()), ["b1"]);
    assert!(b.list(Some("nope")).await.unwrap().is_empty());
}

async fn a_session_without_messages_lists_with_zero_count(b: Backend) {
    create(&b, "proj", "s1").await;
    let e = b.list(None).await.unwrap().remove(0);
    assert_eq!(e.message_count, 0);
    assert_eq!(e.last_user_message_at, None);
}

async fn delete_removes_the_session_and_says_whether_it_existed(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    s.save_messages(history(&[(user("x"), true)])).await.unwrap();
    create(&b, "proj", "keep").await;
    assert!(b.delete("proj", "s1").await.unwrap(), "it existed");
    assert!(b.lookup("proj", "s1").await.unwrap().is_none());
    assert!(!b.delete("proj", "s1").await.unwrap(), "already gone");
    let left: Vec<String> =
        b.list(None).await.unwrap().into_iter().map(|e| e.metadata.id).collect();
    assert_eq!(left, ["keep"], "only the deleted session went");
    // A new session under the same id starts empty: nothing of the old one lingers.
    let again = create(&b, "proj", "s1").await;
    assert!(again.load_messages().await.unwrap().messages.is_empty());
}

async fn delete_finds_a_session_filed_under_another_project(b: Backend) {
    create(&b, "proj-a", "s1").await;
    assert!(b.delete("proj-b", "s1").await.unwrap());
    assert!(b.lookup("proj-a", "s1").await.unwrap().is_none());
}

async fn unsafe_ids_and_projects_are_refused(b: Backend) {
    for bad in ["../escape", "a/b", "", ".", ".."] {
        assert!(b.create("proj", bad, &meta("proj", bad, "x")).await.is_err(), "id {bad:?}");
        assert!(b.create(bad, "s1", &meta(bad, "s1", "x")).await.is_err(), "project {bad:?}");
        assert!(b.lookup("proj", bad).await.unwrap().is_none(), "lookup {bad:?}");
        assert!(!b.delete("proj", bad).await.unwrap(), "delete {bad:?}");
    }
    assert!(b.list(None).await.unwrap().is_empty(), "nothing was created along the way");
}

async fn a_child_session_is_separate_from_its_parent_and_not_listed(b: Backend) {
    let parent = create(&b, "proj", "parent").await;
    parent.save_messages(history(&[(user("parent's"), true)])).await.unwrap();
    let child = b
        .create_child(parent.as_ref(), "1", &meta("parent/delegations", "1", "child"))
        .await
        .unwrap();
    child.save_messages(history(&[(user("c1"), true), (assistant("c2"), true)])).await.unwrap();
    child.append_event(user_event("child event")).await.unwrap();

    assert_eq!(child.load_metadata().await.unwrap().name, "child");
    assert_eq!(parent.load_messages().await.unwrap().messages.len(), 1, "parent untouched");
    assert!(parent.load_trajectory().await.unwrap().is_empty());
    let listed: Vec<String> =
        b.list(None).await.unwrap().into_iter().map(|e| e.metadata.id).collect();
    assert_eq!(listed, ["parent"], "a delegation is not a top-level session");
    assert!(b.lookup("proj", "1").await.unwrap().is_none(), "nor findable by id");
}

async fn concurrent_appends_are_all_kept(b: Backend) {
    let s = create(&b, "proj", "s1").await;
    let mut tasks = Vec::new();
    for i in 0..40 {
        let s = s.clone();
        tasks.push(tokio::spawn(async move {
            s.append_event(user_event(&format!("e{i}"))).await.unwrap();
            s.append_change(json!({"n": i})).await.unwrap();
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let mut events: Vec<String> =
        s.load_trajectory().await.unwrap().iter().map(content_of).collect();
    events.sort();
    let mut want: Vec<String> = (0..40).map(|i| format!("e{i}")).collect();
    want.sort();
    assert_eq!(events, want, "no event lost or torn");
    assert_eq!(s.load_changes().await.len(), 40);
}
