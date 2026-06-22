//! Ordered per-session task plan: data model and pure mutation helpers.
//!
//! These helpers operate on a `&mut Vec<PlanItem>` and carry no I/O or async,
//! so they are unit-testable in isolation. Persistence and session wiring live
//! in `session.rs` / `persistence.rs`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanItemStatus {
    Open,
    InProgress,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub id: u32,
    pub order: u32,
    pub content: String,
    pub status: PlanItemStatus,
}

/// A single mutation requested via the `plan` tool. `List` is a read and
/// leaves the plan unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanOp {
    Add { content: String, order: Option<u32> },
    Update { id: u32, content: Option<String>, order: Option<u32>, status: Option<PlanItemStatus> },
    Close { id: u32 },
    List,
}

/// Next monotonically increasing id (max existing id + 1, or 1 when empty).
pub fn next_id(items: &[PlanItem]) -> u32 {
    items.iter().map(|i| i.id).max().map(|m| m + 1).unwrap_or(1)
}

/// Applies one op in place. Returns Err with a human-readable message when an
/// `Update`/`Close` references an unknown id. `Add` defaults `order` to the
/// current append position; `List` is a no-op.
pub fn apply(items: &mut Vec<PlanItem>, op: PlanOp) -> Result<(), String> {
    match op {
        PlanOp::Add { content, order } => {
            let id = next_id(items);
            let order = order.unwrap_or(items.len() as u32);
            items.push(PlanItem { id, order, content, status: PlanItemStatus::Open });
            Ok(())
        }
        PlanOp::Update { id, content, order, status } => {
            let item = items
                .iter_mut()
                .find(|i| i.id == id)
                .ok_or_else(|| format!("no plan item with id {}", id))?;
            if let Some(c) = content {
                item.content = c;
            }
            if let Some(o) = order {
                item.order = o;
            }
            if let Some(s) = status {
                item.status = s;
            }
            Ok(())
        }
        PlanOp::Close { id } => {
            let item = items
                .iter_mut()
                .find(|i| i.id == id)
                .ok_or_else(|| format!("no plan item with id {}", id))?;
            item.status = PlanItemStatus::Closed;
            Ok(())
        }
        PlanOp::List => Ok(()),
    }
}

/// Returns a clone of `items` sorted by `order`, then `id` as a tiebreak.
pub fn sorted(items: &[PlanItem]) -> Vec<PlanItem> {
    let mut out = items.to_vec();
    out.sort_by(|a, b| a.order.cmp(&b.order).then(a.id.cmp(&b.id)));
    out
}

/// Whether any item is not yet `Closed`.
pub fn has_open(items: &[PlanItem]) -> bool {
    items.iter().any(|i| i.status != PlanItemStatus::Closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_appends_with_monotonic_id_and_default_order() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "first".into(), order: None }).unwrap();
        apply(&mut items, PlanOp::Add { content: "second".into(), order: None }).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, 1);
        assert_eq!(items[0].order, 0);
        assert_eq!(items[1].id, 2);
        assert_eq!(items[1].order, 1);
        assert_eq!(items[0].status, PlanItemStatus::Open);
    }

    #[test]
    fn add_honors_explicit_order() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: Some(5) }).unwrap();
        assert_eq!(items[0].order, 5);
    }

    #[test]
    fn update_changes_content_status_and_order() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: None }).unwrap();
        apply(
            &mut items,
            PlanOp::Update {
                id: 1,
                content: Some("a2".into()),
                order: Some(9),
                status: Some(PlanItemStatus::InProgress),
            },
        )
        .unwrap();
        assert_eq!(items[0].content, "a2");
        assert_eq!(items[0].order, 9);
        assert_eq!(items[0].status, PlanItemStatus::InProgress);
    }

    #[test]
    fn update_unknown_id_is_err() {
        let mut items = Vec::new();
        let err =
            apply(&mut items, PlanOp::Update { id: 42, content: None, order: None, status: None })
                .unwrap_err();
        assert!(err.contains("42"));
    }

    #[test]
    fn close_sets_status_closed() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: None }).unwrap();
        apply(&mut items, PlanOp::Close { id: 1 }).unwrap();
        assert_eq!(items[0].status, PlanItemStatus::Closed);
    }

    #[test]
    fn close_unknown_id_is_err() {
        let mut items = Vec::new();
        assert!(apply(&mut items, PlanOp::Close { id: 7 }).is_err());
    }

    #[test]
    fn sorted_orders_by_order_then_id() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: Some(2) }).unwrap();
        apply(&mut items, PlanOp::Add { content: "b".into(), order: Some(1) }).unwrap();
        let s = sorted(&items);
        assert_eq!(s[0].content, "b");
        assert_eq!(s[1].content, "a");
    }

    #[test]
    fn has_open_true_until_all_closed() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: None }).unwrap();
        assert!(has_open(&items));
        apply(&mut items, PlanOp::Close { id: 1 }).unwrap();
        assert!(!has_open(&items));
    }

    #[test]
    fn has_open_counts_in_progress_as_open() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: None }).unwrap();
        apply(
            &mut items,
            PlanOp::Update {
                id: 1,
                content: None,
                order: None,
                status: Some(PlanItemStatus::InProgress),
            },
        )
        .unwrap();
        assert!(has_open(&items));
    }
}
