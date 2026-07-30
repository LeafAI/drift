//! ACP-agnostic seam for the `ask_user` tool: the prompter trait the LLM-facing
//! interception calls to put a question to the user mid-turn. The concrete
//! ACP-backed implementation lives in the `drift` binary crate.

/// The user's answer to an `ask_user` question: the selected option's label,
/// plus optional free-text the user chose to add alongside it (e.g. "2 but
/// keep the budget under $500"). Mirrors the free-text `reason` a permission
/// prompt's `Reject*` decisions already carry -- same underlying mechanism
/// (a client-supplied `_meta.prompt` string on the ACP side, or trailing text
/// after the option number in the terminal prompter), just for a selected
/// answer instead of a denial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAnswer {
    pub label: String,
    pub extra: Option<String>,
}

#[async_trait::async_trait]
pub trait UserPrompter: Send + Sync {
    /// Presents `question` with `options` to the user and returns their
    /// answer, or `None` if cancelled or no interactive user is available.
    async fn ask_question(&self, question: &str, options: &[String]) -> Option<UserAnswer>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedPrompter(Option<UserAnswer>);
    #[async_trait::async_trait]
    impl UserPrompter for FixedPrompter {
        async fn ask_question(&self, _q: &str, _o: &[String]) -> Option<UserAnswer> {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn trait_object_returns_label() {
        let p: Box<dyn UserPrompter> =
            Box::new(FixedPrompter(Some(UserAnswer { label: "Yes".into(), extra: None })));
        assert_eq!(
            p.ask_question("q?", &["Yes".into(), "No".into()]).await,
            Some(UserAnswer { label: "Yes".into(), extra: None })
        );
    }

    #[tokio::test]
    async fn trait_object_returns_label_with_extra() {
        let p: Box<dyn UserPrompter> = Box::new(FixedPrompter(Some(UserAnswer {
            label: "Yes".into(),
            extra: Some("but keep it under $500".into()),
        })));
        assert_eq!(
            p.ask_question("q?", &["Yes".into(), "No".into()]).await,
            Some(UserAnswer { label: "Yes".into(), extra: Some("but keep it under $500".into()) })
        );
    }
}
