use super::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

type Broker = ApprovalBroker<String, String>;

/// A channel the test drives by hand: every request it is sent shows up on
/// `requests`, and the test decides if and when to answer it.
struct Probe {
    requests:
        mpsc::UnboundedSender<(ApprovalId, String, tokio::sync::oneshot::Sender<Option<String>>)>,
    withdrawn: Mutex<Vec<(ApprovalId, Withdrawal<String>)>>,
    sessions_seen: Mutex<Vec<String>>,
    /// Counts `ask` futures that were dropped while still waiting.
    dropped: Arc<std::sync::atomic::AtomicUsize>,
}

struct DropFlag(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

struct Handle {
    probe: Arc<Probe>,
    rx: mpsc::UnboundedReceiver<(ApprovalId, String, tokio::sync::oneshot::Sender<Option<String>>)>,
}

#[async_trait]
impl Channel<String, String> for Probe {
    async fn ask(&self, _session: &str, approval: ApprovalId, request: String) -> Option<String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.requests.send((approval, request, tx)).ok()?;
        let _guard = DropFlag(Arc::clone(&self.dropped));
        rx.await.ok().flatten()
    }
    fn withdraw(&self, session: &str, approval: &ApprovalId, reason: &Withdrawal<String>) {
        self.sessions_seen.lock().unwrap().push(session.to_string());
        self.withdrawn.lock().unwrap().push((approval.clone(), reason.clone()));
    }
}

impl Handle {
    fn new() -> Self {
        let (requests, rx) = mpsc::unbounded_channel();
        Self {
            probe: Arc::new(Probe {
                requests,
                withdrawn: Mutex::new(Vec::new()),
                sessions_seen: Mutex::new(Vec::new()),
                dropped: Arc::default(),
            }),
            rx,
        }
    }

    async fn next(&mut self) -> (ApprovalId, String, tokio::sync::oneshot::Sender<Option<String>>) {
        tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
            .await
            .expect("channel was never asked")
            .expect("probe dropped")
    }

    async fn expect_silence(&mut self) {
        let got = tokio::time::timeout(Duration::from_millis(150), self.rx.recv()).await;
        assert!(got.is_err(), "this channel must not have been asked");
    }

    fn withdrawals(&self) -> Vec<(ApprovalId, Withdrawal<String>)> {
        self.probe.withdrawn.lock().unwrap().clone()
    }

    async fn wait_withdrawn(&self) -> Withdrawal<String> {
        for _ in 0..200 {
            if let Some((_, w)) = self.withdrawals().first() {
                return w.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no withdrawal arrived");
    }
}

fn user(name: &str) -> Owner {
    Some(name.to_string())
}

fn attach(b: &Broker, session: &str, id: u64, owner: Owner, h: &Handle) -> Attached {
    b.attach(session, ChannelId::from_raw(id), owner, h.probe.clone())
}

fn fast() -> Broker {
    let b = Broker::new(Duration::from_millis(400));
    b.set_settle(Duration::from_millis(60));
    b
}

fn spawn_ask(
    b: &Broker,
    session: &str,
    req: &str,
    mode: AskMode,
) -> tokio::task::JoinHandle<Outcome<String>> {
    let (b, session, req) = (b.clone(), session.to_string(), req.to_string());
    tokio::spawn(async move { b.ask(&session, req, mode).await })
}

// ---- who gets asked -------------------------------------------------------

#[tokio::test]
async fn every_channel_of_the_owner_is_asked() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    attach(&b, "s", 2, user("alice"), &c);
    let task = spawn_ask(&b, "s", "rm -rf?", AskMode::Blocking);
    let (_, ra, _) = a.next().await;
    let (_, rc, _) = c.next().await;
    assert_eq!((ra.as_str(), rc.as_str()), ("rm -rf?", "rm -rf?"));
    task.abort();
}

#[tokio::test]
async fn a_different_users_channel_on_the_same_session_is_never_asked() {
    let b = fast();
    let (mut alice, mut mallory) = (Handle::new(), Handle::new());
    assert_eq!(attach(&b, "s", 1, user("alice"), &alice), Attached::Owner);
    assert_eq!(attach(&b, "s", 2, user("mallory"), &mallory), Attached::Foreign);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    alice.next().await;
    mallory.expect_silence().await;
    task.abort();
}

#[tokio::test]
async fn a_foreign_channel_that_attaches_mid_prompt_is_not_sent_it() {
    let b = fast();
    let (mut alice, mut mallory) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &alice);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    alice.next().await;
    attach(&b, "s", 2, user("mallory"), &mallory);
    mallory.expect_silence().await;
    task.abort();
}

#[tokio::test]
async fn the_first_channel_to_attach_owns_the_session_and_it_never_changes() {
    let b = fast();
    let (a, m) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    assert_eq!(b.owner_of("s"), Some(user("alice")));
    // The owner's channel leaving must not hand the session to whoever is next.
    b.detach(ChannelId::from_raw(1));
    attach(&b, "s", 2, user("mallory"), &m);
    assert_eq!(b.owner_of("s"), Some(user("alice")));
}

#[tokio::test]
async fn sessions_are_independent() {
    let b = fast();
    let (mut a, mut other) = (Handle::new(), Handle::new());
    attach(&b, "one", 1, user("alice"), &a);
    attach(&b, "two", 2, user("alice"), &other);
    let task = spawn_ask(&b, "one", "q", AskMode::Blocking);
    a.next().await;
    other.expect_silence().await;
    task.abort();
}

#[tokio::test]
async fn channels_without_login_are_one_principal() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, None, &a);
    attach(&b, "s", 2, None, &c);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    a.next().await;
    c.next().await;
    task.abort();
}

#[tokio::test]
async fn a_login_less_channel_cannot_join_a_session_a_user_owns() {
    let b = fast();
    let (a, anon) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    assert_eq!(attach(&b, "s", 2, None, &anon), Attached::Foreign);
}

// ---- one decision ---------------------------------------------------------

#[tokio::test]
async fn the_first_answer_wins_and_the_others_are_told() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    attach(&b, "s", 2, user("alice"), &c);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans_a) = a.next().await;
    let (_, _, ans_c) = c.next().await;

    ans_c.send(Some("allow".into())).unwrap();
    assert_eq!(task.await.unwrap(), Outcome::Answered("allow".to_string()));
    drop(ans_a);

    assert_eq!(a.wait_withdrawn().await, Withdrawal::Answered("allow".to_string()));
    assert!(c.withdrawals().is_empty(), "the channel that answered is not told it was withdrawn");
    assert_eq!(b.pending_count("s"), 0);
}

#[tokio::test]
async fn a_late_second_answer_changes_nothing() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    attach(&b, "s", 2, user("alice"), &c);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans_a) = a.next().await;
    let (_, _, ans_c) = c.next().await;
    ans_a.send(Some("allow".into())).unwrap();
    assert_eq!(task.await.unwrap(), Outcome::Answered("allow".to_string()));
    let _ = ans_c.send(Some("deny".into()));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(b.pending_count("s"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_answers_produce_exactly_one_winner() {
    // Repeated: a race would show up as two winners or a lost answer only some
    // of the time, so a single passing run proves little.
    for round in 0..150 {
        let b = fast();
        let mut handles: Vec<Handle> = (0..4).map(|_| Handle::new()).collect();
        for (i, h) in handles.iter().enumerate() {
            attach(&b, "s", i as u64 + 1, user("alice"), h);
        }
        let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
        let mut answers = Vec::new();
        for h in &mut handles {
            answers.push(h.next().await.2);
        }
        let barrier = Arc::new(tokio::sync::Barrier::new(answers.len()));
        let mut joins = Vec::new();
        for (i, tx) in answers.into_iter().enumerate() {
            let barrier = barrier.clone();
            joins.push(tokio::spawn(async move {
                barrier.wait().await;
                let _ = tx.send(Some(format!("ans-{i}")));
            }));
        }
        for j in joins {
            j.await.unwrap();
        }
        let Outcome::Answered(winner) = task.await.unwrap() else {
            panic!("round {round}: no answer")
        };

        // Every channel except the winner's must have been told, naming that winner.
        let winner_idx: usize = winner.strip_prefix("ans-").unwrap().parse().unwrap();
        for (i, h) in handles.iter().enumerate() {
            if i == winner_idx {
                assert!(h.withdrawals().is_empty(), "round {round}: winner was withdrawn");
                continue;
            }
            assert_eq!(
                h.wait_withdrawn().await,
                Withdrawal::Answered(winner.clone()),
                "round {round}: channel {i} was told about a different winner"
            );
            assert_eq!(h.withdrawals().len(), 1, "round {round}: told more than once");
        }
        assert_eq!(b.pending_count("s"), 0);
    }
}

#[tokio::test]
async fn an_answer_from_a_channel_that_was_never_asked_is_ignored() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (approval, _, _ans) = a.next().await;
    // A second user's channel forges an answer for alice's approval.
    b.resolve("s", &approval, ChannelId::from_raw(99), "allow".into());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(b.pending_count("s"), 1, "a forged answer must not resolve the approval");
    assert!(!task.is_finished());
    task.abort();
}

#[tokio::test]
async fn an_answer_for_another_sessions_approval_is_ignored() {
    let b = fast();
    let (mut a, mut other) = (Handle::new(), Handle::new());
    attach(&b, "one", 1, user("alice"), &a);
    attach(&b, "two", 2, user("alice"), &other);
    let task = spawn_ask(&b, "one", "q", AskMode::Blocking);
    let (approval, _, _ans) = a.next().await;
    b.resolve("two", &approval, ChannelId::from_raw(2), "allow".into());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(b.pending_count("one"), 1);
    other.expect_silence().await;
    task.abort();
}

// ---- channels come and go -------------------------------------------------

#[tokio::test]
async fn one_channel_leaving_does_not_end_the_approval_while_another_remains() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    attach(&b, "s", 2, user("alice"), &c);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans_a) = a.next().await;
    let (_, _, ans_c) = c.next().await;

    b.detach(ChannelId::from_raw(1));
    drop(ans_a); // its connection died
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!task.is_finished(), "the other channel can still answer");
    ans_c.send(Some("allow".into())).unwrap();
    assert_eq!(task.await.unwrap(), Outcome::Answered("allow".to_string()));
}

#[tokio::test]
async fn with_no_channel_at_all_a_blocking_ask_gives_up_after_the_grace_period() {
    let b = Broker::new(Duration::from_millis(200));
    let started = tokio::time::Instant::now();
    let out = b.ask("s", "q".into(), AskMode::Blocking).await;
    assert_eq!(out, Outcome::NoChannel);
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(180), "gave up before the grace period: {took:?}");
    assert!(took < Duration::from_secs(3), "waited far past the grace period: {took:?}");
    assert_eq!(b.pending_count("s"), 0);
}

#[tokio::test]
async fn a_prompt_that_was_shown_and_then_lost_gives_up_after_the_grace_period() {
    let b = Broker::new(Duration::from_millis(300));
    b.set_settle(Duration::from_millis(40));
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans) = a.next().await;
    drop(ans);
    b.detach(ChannelId::from_raw(1));
    let lost_at = tokio::time::Instant::now();
    assert_eq!(task.await.unwrap(), Outcome::NoChannel);
    let took = lost_at.elapsed();
    assert!(took >= Duration::from_millis(250), "gave up before the grace period: {took:?}");
    assert!(took < Duration::from_secs(3), "waited far past the grace period: {took:?}");
    assert_eq!(b.pending_count("s"), 0);
}

#[tokio::test]
async fn has_eligible_reflects_who_may_answer() {
    let b = fast();
    assert!(!b.has_eligible("s"));
    let (a, m) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    assert!(b.has_eligible("s"));
    b.detach(ChannelId::from_raw(1));
    assert!(!b.has_eligible("s"));
    // A foreign channel attached to alice's session does not count.
    attach(&b, "s", 2, user("mallory"), &m);
    assert!(!b.has_eligible("s"));
}

#[tokio::test]
async fn the_only_channel_dropping_mid_prompt_waits_for_a_reconnect() {
    let b = Broker::new(Duration::from_secs(5));
    b.set_settle(Duration::from_millis(40));
    let mut first = Handle::new();
    attach(&b, "s", 1, user("alice"), &first);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans) = first.next().await;

    // The connection fails its pending request, then is detached.
    drop(ans);
    b.detach(ChannelId::from_raw(1));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!task.is_finished(), "must wait for the user to come back, not deny at once");

    let mut second = Handle::new();
    attach(&b, "s", 2, user("alice"), &second);
    let (_, _, ans) = second.next().await;
    ans.send(Some("allow".into())).unwrap();
    assert_eq!(task.await.unwrap(), Outcome::Answered("allow".to_string()));
}

#[tokio::test]
async fn an_attached_channel_that_fails_to_answer_is_denied_without_the_full_grace() {
    // A client that is connected but cannot answer (it errors the request).
    // Waiting out the whole grace for it would stall the turn for nothing.
    let b = Broker::new(Duration::from_secs(30));
    b.set_settle(Duration::from_millis(80));
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans) = a.next().await;
    ans.send(None).unwrap();
    let started = tokio::time::Instant::now();
    assert_eq!(task.await.unwrap(), Outcome::NoChannel);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "waited the full grace for a broken client"
    );
}

#[tokio::test]
async fn a_foreign_channel_alone_does_not_keep_an_approval_alive_past_the_grace() {
    let b = Broker::new(Duration::from_millis(200));
    let m = Handle::new();
    attach(&b, "s", 1, user("alice"), &Handle::new());
    b.detach(ChannelId::from_raw(1));
    attach(&b, "s", 2, user("mallory"), &m);
    let started = tokio::time::Instant::now();
    assert_eq!(b.ask("s", "q".into(), AskMode::Blocking).await, Outcome::NoChannel);
    assert!(started.elapsed() < Duration::from_secs(3));
}

// ---- cancellation ---------------------------------------------------------

#[tokio::test]
async fn cancelling_the_turn_withdraws_the_prompt_everywhere() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    attach(&b, "s", 2, user("alice"), &c);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    a.next().await;
    c.next().await;
    task.abort();
    let _ = task.await;
    assert_eq!(a.wait_withdrawn().await, Withdrawal::Cancelled);
    assert_eq!(c.wait_withdrawn().await, Withdrawal::Cancelled);
    assert_eq!(b.pending_count("s"), 0, "a cancelled approval must not linger");
}

#[tokio::test]
async fn a_cancelled_approval_is_not_replayed_to_a_later_channel() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    a.next().await;
    task.abort();
    let _ = task.await;
    let mut late = Handle::new();
    attach(&b, "s", 2, user("alice"), &late);
    late.expect_silence().await;
}

// ---- replay and attach ----------------------------------------------------

#[tokio::test]
async fn re_attaching_the_same_channel_does_not_resend_the_prompt() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    a.next().await;
    // A connection registers itself again on every prompt it sends.
    attach(&b, "s", 1, user("alice"), &a);
    a.expect_silence().await;
    task.abort();
}

#[tokio::test]
async fn a_second_channel_attaching_mid_prompt_is_sent_it_once() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    a.next().await;
    attach(&b, "s", 2, user("alice"), &c);
    let (_, req, ans) = c.next().await;
    assert_eq!(req, "q");
    attach(&b, "s", 2, user("alice"), &c);
    c.expect_silence().await;
    ans.send(Some("allow".into())).unwrap();
    assert_eq!(task.await.unwrap(), Outcome::Answered("allow".to_string()));
}

#[tokio::test]
async fn several_open_approvals_are_each_replayed() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let t1 = spawn_ask(&b, "s", "first", AskMode::Blocking);
    let t2 = spawn_ask(&b, "s", "second", AskMode::Blocking);
    a.next().await;
    a.next().await;
    let mut late = Handle::new();
    attach(&b, "s", 2, user("alice"), &late);
    let mut seen = vec![late.next().await.1, late.next().await.1];
    seen.sort();
    assert_eq!(seen, vec!["first".to_string(), "second".to_string()]);
    t1.abort();
    t2.abort();
}

// ---- informational asks (auto_approve) ------------------------------------

#[tokio::test]
async fn an_informational_ask_with_nobody_attached_returns_at_once() {
    let b = Broker::new(Duration::from_secs(30));
    let started = tokio::time::Instant::now();
    assert_eq!(b.ask("s", "q".into(), AskMode::Informational).await, Outcome::NoChannel);
    assert!(started.elapsed() < Duration::from_secs(2), "an FYI must never wait for a reader");
}

#[tokio::test]
async fn an_informational_ask_is_broadcast_but_not_replayed() {
    let b = fast();
    let (mut a, mut late) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "fyi", AskMode::Informational);
    a.next().await;
    attach(&b, "s", 2, user("alice"), &late);
    late.expect_silence().await;
    task.abort();
}

#[tokio::test]
async fn an_informational_ask_ends_when_its_last_recipient_disconnects() {
    let b = Broker::new(Duration::from_secs(30));
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "fyi", AskMode::Informational);
    let (_, _, ans) = a.next().await;
    drop(ans);
    b.detach(ChannelId::from_raw(1));
    let out =
        tokio::time::timeout(Duration::from_secs(3), task).await.expect("must not wait").unwrap();
    assert_eq!(out, Outcome::NoChannel);
}

// ---- hygiene --------------------------------------------------------------

#[tokio::test]
async fn approval_ids_are_unique() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let t1 = spawn_ask(&b, "s", "1", AskMode::Blocking);
    let t2 = spawn_ask(&b, "s", "2", AskMode::Blocking);
    let (i1, ..) = a.next().await;
    let (i2, ..) = a.next().await;
    assert_ne!(i1, i2);
    t1.abort();
    t2.abort();
}

#[tokio::test]
async fn nothing_is_left_behind_after_a_normal_round_trip() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans) = a.next().await;
    ans.send(Some("ok".into())).unwrap();
    task.await.unwrap();
    assert_eq!(b.pending_count("s"), 0);
}

#[test]
fn channel_ids_are_distinct() {
    let ids: std::collections::HashSet<_> = (0..1000).map(|_| ChannelId::fresh()).collect();
    assert_eq!(ids.len(), 1000);
}

// ---- claiming -------------------------------------------------------------

#[tokio::test]
async fn a_session_can_be_claimed_before_anyone_attaches() {
    let b = fast();
    assert!(b.claim("s", &user("alice")));
    assert_eq!(b.owner_of("s"), Some(user("alice")));
    // Someone else attaching first-after-creation does not get to take it.
    let m = Handle::new();
    assert_eq!(attach(&b, "s", 1, user("mallory"), &m), Attached::Foreign);
    assert_eq!(b.owner_of("s"), Some(user("alice")));
}

#[tokio::test]
async fn claiming_an_owned_session_reports_whether_you_are_the_owner() {
    let b = fast();
    assert!(b.claim("s", &user("alice")));
    assert!(b.claim("s", &user("alice")), "the owner claiming again is still the owner");
    assert!(!b.claim("s", &user("mallory")));
    assert!(!b.claim("s", &None));
    assert_eq!(b.owner_of("s"), Some(user("alice")));
}

#[tokio::test]
async fn forgetting_a_session_withdraws_its_prompts_and_clears_its_owner() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    a.next().await;
    b.forget("s");
    assert_eq!(a.wait_withdrawn().await, Withdrawal::Cancelled);
    assert_eq!(b.owner_of("s"), None);
    assert_eq!(task.await.unwrap(), Outcome::NoChannel);
}

// ---- the broker stops waiting on channels once an approval is over -----------

#[tokio::test]
async fn a_decided_approval_drops_the_losing_channels_pending_request() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    attach(&b, "s", 1, user("alice"), &a);
    attach(&b, "s", 2, user("alice"), &c);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans_a) = a.next().await;
    let (_, _, _ans_c) = c.next().await; // never answers
    ans_a.send(Some("allow".into())).unwrap();
    task.await.unwrap();
    for _ in 0..100 {
        if c.probe.dropped.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the loser's request was left waiting after the approval was decided");
}

#[tokio::test]
async fn cancelling_also_drops_every_channels_pending_request() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, _ans) = a.next().await;
    task.abort();
    let _ = task.await;
    for _ in 0..100 {
        if a.probe.dropped.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("a cancelled approval left a request parked on its channel");
}

#[tokio::test]
async fn withdrawals_name_the_session_they_belong_to() {
    let b = fast();
    let (mut a, mut c) = (Handle::new(), Handle::new());
    // The same two connections are attached to two sessions.
    attach(&b, "one", 1, user("alice"), &a);
    attach(&b, "one", 2, user("alice"), &c);
    attach(&b, "two", 1, user("alice"), &a);
    attach(&b, "two", 2, user("alice"), &c);
    let task = spawn_ask(&b, "two", "q", AskMode::Blocking);
    let (_, _, ans) = a.next().await;
    c.next().await;
    ans.send(Some("allow".into())).unwrap();
    task.await.unwrap();
    c.wait_withdrawn().await;
    assert_eq!(c.probe.sessions_seen.lock().unwrap().as_slice(), ["two".to_string()]);
}

// ---- tests added after mutation checks showed these rules were unpinned -----

#[tokio::test]
async fn a_channel_that_attaches_during_the_grace_period_is_asked_and_can_answer() {
    let b = Broker::new(Duration::from_secs(5));
    // Somebody was shown the prompt, then went away: the case the grace period
    // exists for (a page reload), as opposed to a prompt nobody ever saw.
    let mut first = Handle::new();
    attach(&b, "s", 1, None, &first);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, ans) = first.next().await;
    drop(ans);
    b.detach(ChannelId::from_raw(1));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!task.is_finished(), "must still be waiting for the user to come back");

    let mut late = Handle::new();
    attach(&b, "s", 2, None, &late);
    let (_, req, ans) = late.next().await;
    assert_eq!(req, "q");
    ans.send(Some("allow".into())).unwrap();
    assert_eq!(task.await.unwrap(), Outcome::Answered("allow".to_string()));
}

#[tokio::test]
async fn an_ask_with_nobody_ever_attached_waits_out_the_grace_for_a_first_connection() {
    let b = Broker::new(Duration::from_secs(5));
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!task.is_finished(), "grace must apply even before any channel has ever attached");
    let mut late = Handle::new();
    attach(&b, "s", 1, None, &late);
    let (_, _, ans) = late.next().await;
    ans.send(Some("allow".into())).unwrap();
    assert_eq!(task.await.unwrap(), Outcome::Answered("allow".to_string()));
}

#[tokio::test]
async fn detaching_a_channel_that_never_replied_still_frees_the_approval() {
    // A channel can vanish without its pending request ever failing (a peer that
    // simply stops answering). `detach` is then the only thing that can tell the
    // broker it is gone, so it must itself remove the channel from open prompts.
    let b = Broker::new(Duration::from_millis(300));
    b.set_settle(Duration::from_millis(30));
    let mut hung = Handle::new();
    attach(&b, "s", 1, user("alice"), &hung);
    let task = spawn_ask(&b, "s", "q", AskMode::Blocking);
    let (_, _, _never_answered) = hung.next().await; // held open: never replies, never fails
    b.detach(ChannelId::from_raw(1));
    let out = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the approval waited forever on a channel that had been detached")
        .unwrap();
    assert_eq!(out, Outcome::NoChannel);
}

#[tokio::test]
async fn a_stray_answer_for_a_settled_approval_cannot_settle_a_different_open_one() {
    let b = fast();
    let mut a = Handle::new();
    attach(&b, "s", 1, user("alice"), &a);
    let first = spawn_ask(&b, "s", "first", AskMode::Blocking);
    let (first_id, _, first_ans) = a.next().await;
    let second = spawn_ask(&b, "s", "second", AskMode::Blocking);
    let (_second_id, _, _second_ans) = a.next().await;

    first_ans.send(Some("allow".into())).unwrap();
    assert_eq!(first.await.unwrap(), Outcome::Answered("allow".to_string()));

    // A duplicate answer for the first approval arrives late. It must be
    // discarded -- not applied to whatever else happens to be open.
    b.resolve("s", &first_id, ChannelId::from_raw(1), "deny".into());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(b.pending_count("s"), 1, "the second approval must still be open");
    assert!(!second.is_finished(), "a duplicate answer settled an unrelated approval");
    second.abort();
}
