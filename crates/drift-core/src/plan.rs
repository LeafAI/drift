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

/// What [`apply`] hands back to the caller: a single affected item for
/// `Add`/`Update`/`Close` (the tool call only ever touches one item, so only
/// that item — full content/title included — needs echoing back), or the
/// full sorted plan for `List` (a genuine read of everything).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanOpResult {
    Item(PlanItem),
    List(Vec<PlanItem>),
}

/// Applies one op in place. Returns Err with a human-readable message when an
/// `Update`/`Close` references an unknown id. `Add` defaults `order` to the
/// current append position. On success, returns the single item that was
/// added/updated/closed, or the full sorted plan for `List`.
pub fn apply(items: &mut Vec<PlanItem>, op: PlanOp) -> Result<PlanOpResult, String> {
    match op {
        PlanOp::Add { content, order } => {
            let id = next_id(items);
            let order = order.unwrap_or(items.len() as u32);
            let item = PlanItem { id, order, content, status: PlanItemStatus::Open };
            items.push(item.clone());
            Ok(PlanOpResult::Item(item))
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
            Ok(PlanOpResult::Item(item.clone()))
        }
        PlanOp::Close { id } => {
            let item = items
                .iter_mut()
                .find(|i| i.id == id)
                .ok_or_else(|| format!("no plan item with id {}", id))?;
            item.status = PlanItemStatus::Closed;
            Ok(PlanOpResult::Item(item.clone()))
        }
        PlanOp::List => Ok(PlanOpResult::List(sorted(items))),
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
    fn add_returns_only_the_new_item_not_the_whole_plan() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "first".into(), order: None }).unwrap();
        let result =
            apply(&mut items, PlanOp::Add { content: "second".into(), order: None }).unwrap();
        match result {
            PlanOpResult::Item(item) => {
                assert_eq!(item.id, 2);
                assert_eq!(item.content, "second");
                assert_eq!(item.status, PlanItemStatus::Open);
            }
            PlanOpResult::List(_) => panic!("Add must return a single Item, not a List"),
        }
    }

    #[test]
    fn update_returns_the_full_updated_item_including_content() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: None }).unwrap();
        let result = apply(
            &mut items,
            PlanOp::Update {
                id: 1,
                content: Some("a2".into()),
                order: None,
                status: Some(PlanItemStatus::InProgress),
            },
        )
        .unwrap();
        match result {
            PlanOpResult::Item(item) => {
                assert_eq!(item.id, 1);
                assert_eq!(item.content, "a2", "returned item must carry the updated content");
                assert_eq!(item.status, PlanItemStatus::InProgress);
            }
            PlanOpResult::List(_) => panic!("Update must return a single Item, not a List"),
        }
    }

    #[test]
    fn close_returns_the_closed_item_with_its_content() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "finish the report".into(), order: None })
            .unwrap();
        let result = apply(&mut items, PlanOp::Close { id: 1 }).unwrap();
        match result {
            PlanOpResult::Item(item) => {
                assert_eq!(item.content, "finish the report");
                assert_eq!(item.status, PlanItemStatus::Closed);
            }
            PlanOpResult::List(_) => panic!("Close must return a single Item, not a List"),
        }
    }

    #[test]
    fn list_returns_the_full_sorted_plan() {
        let mut items = Vec::new();
        apply(&mut items, PlanOp::Add { content: "a".into(), order: Some(2) }).unwrap();
        apply(&mut items, PlanOp::Add { content: "b".into(), order: Some(1) }).unwrap();
        let result = apply(&mut items, PlanOp::List).unwrap();
        match result {
            PlanOpResult::List(list) => {
                assert_eq!(list.len(), 2);
                assert_eq!(list[0].content, "b", "List must still be order-sorted");
                assert_eq!(list[1].content, "a");
            }
            PlanOpResult::Item(_) => panic!("List must return a List, not a single Item"),
        }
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
