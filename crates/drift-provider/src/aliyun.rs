//! Alibaba Cloud Model Studio (Bailian / DashScope, the Qwen models) over its OpenAI-compatible API.
//!
//! The wire format is the OpenAI chat-completions one, so a provider of this type is built exactly
//! like `openai-compatible`; what is specific to Aliyun is where the endpoint is. Mainland China
//! uses one shared host and needs no workspace. The international sites give every workspace its own
//! host, `https://{workspace_id}.{region}.maas.aliyuncs.com`, except `us-virginia`, which is shared.
//!
//! The rules (and their error cases) are those of the governance monitor that already calls this API
//! in production, checked there against real keys.

use std::fmt;

/// The shared mainland-China host. Used when no region is given.
pub const MAINLAND_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";

/// The environment variable Aliyun's own tools and SDKs read the key from.
pub const API_KEY_ENV: &str = "DASHSCOPE_API_KEY";

/// The model used when the configuration names none.
pub const DEFAULT_MODEL: &str = "qwen-plus";

/// Why an endpoint could not be built from a region and workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointError {
    /// A region this code does not know. Carries the supported list for the message.
    UnknownRegion { region: String, supported: Vec<&'static str> },
    /// The region gives each workspace its own host, and none was configured.
    WorkspaceRequired { region: String },
    /// The workspace id would not make a safe host name.
    BadWorkspace { workspace_id: String },
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownRegion { region, supported } => write!(
                f,
                "unknown Aliyun region {region:?}; supported: {} (or leave region empty for mainland China)",
                supported.join(", ")
            ),
            Self::WorkspaceRequired { region } => write!(
                f,
                "Aliyun region {region:?} needs a workspace_id (see the workspace's details page in the Model Studio console)"
            ),
            Self::BadWorkspace { workspace_id } => write!(
                f,
                "workspace_id {workspace_id:?} is not a valid host label (letters, digits and '-' only)"
            ),
        }
    }
}

impl std::error::Error for EndpointError {}

/// How a region forms its host.
enum RegionHost {
    /// One host for everyone in the region.
    Shared(&'static str),
    /// `https://{workspace_id}.{region}.maas.aliyuncs.com/compatible-mode/v1`.
    PerWorkspace,
}

const REGIONS: &[(&str, RegionHost)] = &[
    ("cn-beijing", RegionHost::PerWorkspace),
    ("us-virginia", RegionHost::Shared("https://dashscope-us.aliyuncs.com/compatible-mode/v1")),
    ("ap-southeast-1", RegionHost::PerWorkspace),
    ("ap-northeast-1", RegionHost::PerWorkspace),
];

/// The regions that can be named, in the order they are listed in errors.
pub fn supported_regions() -> Vec<&'static str> {
    let mut names: Vec<_> = REGIONS.iter().map(|(name, _)| *name).collect();
    names.sort_unstable();
    names
}

/// A workspace id becomes part of a host name, so it must be one DNS label: otherwise a stray `/`,
/// `.` or `@` would send the request (and the key) to a different host than the one configured.
fn is_host_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The base URL (ending in `/compatible-mode/v1`) for `region` and `workspace_id`.
///
/// An empty or missing region is mainland China, which ignores the workspace: its endpoint has no
/// place for one. A named region is an international site.
pub fn base_url(region: Option<&str>, workspace_id: Option<&str>) -> Result<String, EndpointError> {
    let region = region.map(str::trim).filter(|r| !r.is_empty());
    let Some(region) = region else {
        return Ok(MAINLAND_BASE_URL.to_string());
    };
    let Some((_, host)) = REGIONS.iter().find(|(name, _)| *name == region) else {
        return Err(EndpointError::UnknownRegion {
            region: region.to_string(),
            supported: supported_regions(),
        });
    };
    match host {
        RegionHost::Shared(url) => Ok((*url).to_string()),
        RegionHost::PerWorkspace => {
            let workspace = workspace_id.map(str::trim).filter(|w| !w.is_empty());
            let Some(workspace) = workspace else {
                return Err(EndpointError::WorkspaceRequired { region: region.to_string() });
            };
            if !is_host_label(workspace) {
                return Err(EndpointError::BadWorkspace { workspace_id: workspace.to_string() });
            }
            Ok(format!("https://{workspace}.{region}.maas.aliyuncs.com/compatible-mode/v1"))
        }
    }
}

/// The provider-type names that select this provider.
pub fn is_aliyun_type(provider_type: &str) -> bool {
    matches!(provider_type, "aliyun" | "dashscope" | "qwen")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_region_is_mainland_china_and_ignores_any_workspace() {
        assert_eq!(base_url(None, None).unwrap(), MAINLAND_BASE_URL);
        assert_eq!(base_url(Some(""), Some("ws-1")).unwrap(), MAINLAND_BASE_URL);
        assert_eq!(base_url(Some("   "), None).unwrap(), MAINLAND_BASE_URL);
    }

    #[test]
    fn each_international_region_builds_its_documented_host() {
        assert_eq!(
            base_url(Some("ap-southeast-1"), Some("llm-abc123")).unwrap(),
            "https://llm-abc123.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            base_url(Some("cn-beijing"), Some("ws9")).unwrap(),
            "https://ws9.cn-beijing.maas.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            base_url(Some("ap-northeast-1"), Some("ws9")).unwrap(),
            "https://ws9.ap-northeast-1.maas.aliyuncs.com/compatible-mode/v1"
        );
    }

    #[test]
    fn cn_beijing_named_explicitly_is_not_the_mainland_host() {
        assert_ne!(base_url(Some("cn-beijing"), Some("ws9")).unwrap(), MAINLAND_BASE_URL);
    }

    #[test]
    fn us_virginia_is_shared_and_needs_no_workspace() {
        let want = "https://dashscope-us.aliyuncs.com/compatible-mode/v1";
        assert_eq!(base_url(Some("us-virginia"), None).unwrap(), want);
        assert_eq!(base_url(Some("us-virginia"), Some("ignored")).unwrap(), want);
    }

    #[test]
    fn a_per_workspace_region_without_a_workspace_is_an_error_that_names_the_region() {
        for ws in [None, Some(""), Some("  ")] {
            let err = base_url(Some("ap-southeast-1"), ws).unwrap_err();
            assert_eq!(err, EndpointError::WorkspaceRequired { region: "ap-southeast-1".into() });
            assert!(err.to_string().contains("ap-southeast-1"), "{err}");
        }
    }

    #[test]
    fn an_unknown_region_lists_the_ones_that_exist() {
        let err = base_url(Some("eu-west-9"), Some("ws")).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("eu-west-9"), "{text}");
        for known in ["ap-northeast-1", "ap-southeast-1", "cn-beijing", "us-virginia"] {
            assert!(text.contains(known), "{text}");
        }
        assert!(text.contains("mainland"), "{text}");
    }

    #[test]
    fn surrounding_whitespace_is_ignored() {
        assert_eq!(
            base_url(Some(" ap-southeast-1 "), Some(" ws1 ")).unwrap(),
            "https://ws1.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"
        );
    }

    #[test]
    fn a_workspace_that_would_change_the_host_is_refused() {
        // Each of these would send the request (and the API key) somewhere other than Aliyun.
        for bad in
            ["evil.com/x", "a.b", "ws@evil.com", "ws:443", "-ws", "ws-", "ws/../", "a b", "ws#"]
        {
            let err = base_url(Some("ap-southeast-1"), Some(bad)).unwrap_err();
            assert!(matches!(err, EndpointError::BadWorkspace { .. }), "{bad:?}: {err:?}");
        }
        let too_long = "a".repeat(64);
        assert!(base_url(Some("cn-beijing"), Some(&too_long)).is_err());
        assert!(base_url(Some("cn-beijing"), Some(&"a".repeat(63))).is_ok());
    }

    #[test]
    fn a_workspace_with_digits_and_inner_dashes_is_accepted() {
        assert!(base_url(Some("ap-southeast-1"), Some("llm-0example0id0000")).is_ok());
        assert!(base_url(Some("ap-southeast-1"), Some("A1")).is_ok());
    }

    #[test]
    fn the_names_that_select_this_provider() {
        for name in ["aliyun", "dashscope", "qwen"] {
            assert!(is_aliyun_type(name), "{name}");
        }
        for name in ["openai-compatible", "openai", "alibaba", ""] {
            assert!(!is_aliyun_type(name), "{name}");
        }
    }

    #[test]
    fn every_returned_url_is_https_and_ends_at_the_compatible_mode_root() {
        for (region, ws) in [
            (None, None),
            (Some("us-virginia"), None),
            (Some("ap-southeast-1"), Some("w")),
            (Some("cn-beijing"), Some("w")),
            (Some("ap-northeast-1"), Some("w")),
        ] {
            let url = base_url(region, ws).unwrap();
            assert!(url.starts_with("https://"), "{url}");
            assert!(url.ends_with("/compatible-mode/v1"), "{url}");
        }
    }
}
