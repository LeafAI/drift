//! Account-level subscription limits, independent of model generation.

mod model;
mod transport;

use async_trait::async_trait;

use crate::DriftProviderConfig;
pub use model::{UsageSnapshot, UsageWindow};

#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("usage limits are not available for this provider/authentication type")]
    Unsupported,
    #[error("could not load usage credentials; check this provider's authentication configuration")]
    Credentials,
    #[error("could not connect to the usage service; check network and proxy settings")]
    Transport,
    #[error("usage service returned HTTP {0}")]
    Http(u16),
    #[error("usage service returned an invalid or unsupported response")]
    Response,
    #[error("usage endpoint must use HTTPS (HTTP is allowed only on loopback for testing)")]
    Endpoint,
}

/// Add an adapter here without changing text generation or CLI rendering.
#[async_trait]
pub trait UsageAdapter: Send + Sync {
    fn supports(&self, config: &DriftProviderConfig) -> bool;
    async fn query(
        &self,
        name: &str,
        config: &DriftProviderConfig,
    ) -> Result<UsageSnapshot, UsageError>;
}

pub struct UsageRegistry {
    adapters: Vec<Box<dyn UsageAdapter>>,
}

impl Default for UsageRegistry {
    fn default() -> Self {
        Self::new(vec![Box::new(transport::Claude), Box::new(transport::ChatGpt)])
    }
}

impl UsageRegistry {
    pub fn new(adapters: Vec<Box<dyn UsageAdapter>>) -> Self {
        Self { adapters }
    }

    pub async fn query(
        &self,
        name: &str,
        config: &DriftProviderConfig,
    ) -> Result<UsageSnapshot, UsageError> {
        let adapter =
            self.adapters.iter().find(|a| a.supports(config)).ok_or(UsageError::Unsupported)?;
        adapter.query(name, config).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Extra;

    #[async_trait]
    impl UsageAdapter for Extra {
        fn supports(&self, c: &DriftProviderConfig) -> bool {
            c.provider_type == "extra"
        }
        async fn query(
            &self,
            name: &str,
            _: &DriftProviderConfig,
        ) -> Result<UsageSnapshot, UsageError> {
            Ok(UsageSnapshot { provider: name.into(), plan: None, windows: vec![], credits: None })
        }
    }

    #[tokio::test]
    async fn another_provider_is_added_without_changing_the_cli_or_generation() {
        let registry = UsageRegistry::new(vec![Box::new(Extra)]);
        let result =
            registry.query("mine", &DriftProviderConfig::new("extra", "unused")).await.unwrap();
        assert_eq!(result.provider, "mine");
        assert!(matches!(
            registry.query("other", &DriftProviderConfig::new("unknown", "unused")).await,
            Err(UsageError::Unsupported)
        ));
    }
}
