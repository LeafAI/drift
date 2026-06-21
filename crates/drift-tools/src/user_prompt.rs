//! ACP-agnostic seam for the `ask_user` tool: the prompter trait the LLM-facing
//! interception calls to put a question to the user mid-turn. The concrete
//! ACP-backed implementation lives in the `drift` binary crate.

#[async_trait::async_trait]
pub trait UserPrompter: Send + Sync {
    /// Presents `question` with `options` to the user and returns the selected
    /// option label, or `None` if cancelled or no interactive user is available.
    async fn ask_question(&self, question: &str, options: &[String]) -> Option<String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedPrompter(Option<String>);
    #[async_trait::async_trait]
    impl UserPrompter for FixedPrompter {
        async fn ask_question(&self, _q: &str, _o: &[String]) -> Option<String> {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn trait_object_returns_label() {
        let p: Box<dyn UserPrompter> = Box::new(FixedPrompter(Some("Yes".into())));
        assert_eq!(p.ask_question("q?", &["Yes".into(), "No".into()]).await, Some("Yes".into()));
    }
}
