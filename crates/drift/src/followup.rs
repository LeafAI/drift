//! Claims pending background reports only after the caller acquires the session turn guard.

use drift_core::{SessionId, SessionManager};

pub(crate) fn claim(manager: &SessionManager, session_id: &SessionId) -> bool {
    manager.take_pending_followup(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued_claim(manager: SessionManager, session: SessionId) -> tokio::task::JoinHandle<bool> {
        tokio::spawn(async move {
            let lock = manager.turn_guard(&session).await;
            let _guard = lock.lock().await;
            claim(&manager, &session)
        })
    }

    #[tokio::test]
    async fn two_queued_reports_generate_once() {
        let manager = SessionManager::new();
        let session = manager.create_session("reports".into()).await;
        let lock = manager.turn_guard(&session.id).await;
        let held = lock.lock().await;
        manager.mark_pending_followup(&session.id);
        let first = queued_claim(manager.clone(), session.id.clone());
        manager.clone().mark_pending_followup(&session.id);
        let second = queued_claim(manager.clone(), session.id.clone());
        drop(held);

        let generations = usize::from(first.await.unwrap()) + usize::from(second.await.unwrap());
        assert_eq!(generations, 1);
    }

    #[tokio::test]
    async fn report_during_followup_generates_another_turn() {
        let manager = SessionManager::new();
        let session = manager.create_session("reports".into()).await;
        manager.mark_pending_followup(&session.id);
        let lock = manager.turn_guard(&session.id).await;
        let held = lock.lock().await;
        assert!(claim(&manager, &session.id));

        manager.clone().mark_pending_followup(&session.id);
        let next = queued_claim(manager.clone(), session.id.clone());
        drop(held);
        assert!(next.await.unwrap());
        let _guard = lock.lock().await;
        assert!(!claim(&manager, &session.id));
    }

    #[tokio::test]
    async fn a_human_generation_consumes_old_reports_but_not_reports_arriving_after_its_snapshot() {
        let manager = SessionManager::new();
        let sid = manager.create_session("human turn".into()).await.id;
        manager.mark_pending_followup(&sid);
        manager.messages_for_generation(&sid).await.unwrap();
        assert!(!claim(&manager, &sid), "the human turn already read this report batch");
        manager.mark_pending_followup(&sid);
        assert!(claim(&manager, &sid), "a report arriving after the snapshot is still pending");
    }

    #[tokio::test]
    async fn a_report_is_either_in_the_generation_snapshot_or_still_pending() {
        for _ in 0..200 {
            let manager = SessionManager::new();
            let sid = manager.create_session("race".into()).await.id;
            let reader = {
                let (manager, sid) = (manager.clone(), sid.clone());
                tokio::spawn(async move { manager.messages_for_generation(&sid).await.unwrap() })
            };
            let writer = {
                let (manager, sid) = (manager.clone(), sid.clone());
                tokio::spawn(async move {
                    manager
                        .add_background_report(&sid, aisdk::core::Message::User("report".into()))
                        .await
                        .unwrap();
                })
            };
            let snapshot = reader.await.unwrap();
            writer.await.unwrap();
            let seen = snapshot
                .iter()
                .any(|m| matches!(m, aisdk::core::Message::User(u) if u.content == "report"));
            assert_eq!(
                !seen,
                claim(&manager, &sid),
                "unseen report must stay pending; seen must not"
            );
        }
    }

    #[test]
    fn pending_reports_are_isolated_by_session_and_manager() {
        let manager = SessionManager::new();
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        manager.mark_pending_followup(&first);
        assert!(!claim(&manager, &second));
        assert!(!claim(&SessionManager::new(), &first));
        assert!(claim(&manager, &first));
    }

    #[test]
    fn delayed_duplicate_cannot_generate_after_another_waiter_consumes_reports() {
        let manager = SessionManager::new();
        let session = SessionId("reports".into());
        manager.mark_pending_followup(&session);
        manager.mark_pending_followup(&session);
        assert!(claim(&manager, &session));
        manager.mark_pending_followup(&session);
        assert!(claim(&manager, &session));
        assert!(!claim(&manager, &session));
    }
}
