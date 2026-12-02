// Preview environments: ephemeral branch environments (Phase 15.1).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::id::{AppId, JobId, PreviewId};
use crate::domain::timestamp::Timestamp;
use crate::domain::failure::FailureReport;
use crate::error::AppError;

/// Source that triggered the preview environment creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum PreviewSource {
    Webhook,
    Cli,
}

impl PreviewSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Cli => "cli",
        }
    }
}

/// Lifecycle status of a preview environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum PreviewStatus {
    Pending,
    Building,
    Live,
    Failed,
    Destroying,
    Destroyed,
}

impl PreviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Building => "building",
            Self::Live => "live",
            Self::Failed => "failed",
            Self::Destroying => "destroying",
            Self::Destroyed => "destroyed",
        }
    }

    pub fn is_open(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Building | Self::Live | Self::Failed | Self::Destroying
        )
    }

    pub fn is_live(self) -> bool {
        matches!(self, Self::Pending | Self::Building | Self::Live)
    }

    /// States that consume a logical preview slot. `destroying` is excluded
    /// because the requested desired state is already absent; `failed` is
    /// included because a failed shadow may still retain a container/domain
    /// until TTL cleanup succeeds.
    pub fn occupies_capacity(self) -> bool {
        matches!(self, Self::Pending | Self::Building | Self::Live | Self::Failed)
    }
}

/// A single row in the `preview_environment` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewEnvironment {
    pub id: PreviewId,
    pub base_app_id: AppId,
    pub shadow_app_id: Option<AppId>,
    pub source: PreviewSource,
    pub repo: Option<String>,
    pub pr_number: Option<u32>,
    pub branch: String,
    pub commit_sha: Option<String>,
    /// Exact source revision represented by image_ref; may lag commit_sha during synchronize.
    #[serde(default)]
    pub built_commit_sha: Option<String>,
    pub hostname: String,
    pub status: PreviewStatus,
    pub image_ref: Option<String>,
    pub url: Option<String>,
    pub job_id: Option<JobId>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub expires_at: Option<Timestamp>,
    /// Explicit per-preview opt-in to copying active source-app secrets.
    #[serde(default)]
    pub with_secrets: bool,
    /// Structured, operator-safe failure report retained for `preview list`.
    #[serde(default)]
    pub failure: Option<FailureReport>,
}

impl<'r> sqlx::FromRow<'r, sqlx::sqlite::SqliteRow> for PreviewEnvironment {
    fn from_row(row: &'r sqlx::sqlite::SqliteRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        let failure_json: Option<String> = row.try_get("failure_json")?;
        let failure = match failure_json {
            Some(raw) => Some(serde_json::from_str::<FailureReport>(&raw)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?),
            None => None,
        };
        Ok(Self {
            id: row.try_get("id")?,
            base_app_id: row.try_get("base_app_id")?,
            shadow_app_id: row.try_get("shadow_app_id")?,
            source: row.try_get("source")?,
            repo: row.try_get("repo")?,
            pr_number: row.try_get::<Option<i64>, _>("pr_number")?.map(|n| n as u32),
            branch: row.try_get("branch")?,
            commit_sha: row.try_get("commit_sha")?,
            built_commit_sha: row.try_get("built_commit_sha")?,
            hostname: row.try_get("hostname")?,
            status: row.try_get("status")?,
            image_ref: row.try_get("image_ref")?,
            url: row.try_get("url")?,
            job_id: row.try_get("job_id")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            expires_at: row.try_get("expires_at")?,
            with_secrets: row.try_get::<i64, _>("with_secrets")? != 0,
            failure,
        })
    }
}

/// Policy governing preview creation for an application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct PreviewPolicy {
    pub app_id: AppId,
    pub enabled: bool,
    pub domain_suffix: String,
    pub max_live: u32,
    pub ttl_hours: u32,
    pub with_secrets: bool,
    pub updated_at: Timestamp,
}

impl Default for PreviewPolicy {
    fn default() -> Self {
        Self {
            app_id: AppId::new(),
            enabled: false,
            domain_suffix: String::new(),
            max_live: 3,
            ttl_hours: 72,
            with_secrets: false,
            updated_at: Timestamp::now(),
        }
    }
}

/// Generate a DNS-compliant shadow app name for a preview.
///
/// `<base>-pr-<n>` for a PR; `<base>-pr-<slug>-<hash4>` for a branch.
/// Total length ≤ 63; the base is truncated, never the suffix, because
/// the suffix is what disambiguates two long-named apps.
pub fn preview_app_name(base: &str, branch: &str, pr: Option<u32>) -> String {
    let suffix = match pr {
        Some(n) => format!("-pr-{n}"),
        None => {
            // Slugify the branch: keep alphanumeric, replace others with '-'
            let mut slug = String::new();
            let mut last_dash = false;
            for c in branch.chars() {
                if c.is_ascii_alphanumeric() {
                    slug.push(c.to_ascii_lowercase());
                    last_dash = false;
                } else if !last_dash {
                    slug.push('-');
                    last_dash = true;
                }
            }
            let slug = slug.trim_matches('-');
            // Cap slug length to 20 chars
            let slug_capped: String = slug.chars().take(20).collect();
            let slug_clean = slug_capped.trim_end_matches('-');

            // 4-character hex hash from sha256 of the branch string
            let mut hasher = Sha256::new();
            hasher.update(branch.as_bytes());
            let hash = hasher.finalize();
            let hash4 = format!("{:02x}{:02x}", hash[0], hash[1]);

            if slug_clean.is_empty() {
                format!("-pr-{hash4}")
            } else {
                format!("-pr-{slug_clean}-{hash4}")
            }
        }
    };

    let max_base_len = 63usize.saturating_sub(suffix.len());
    let mut base_clean: String = base
        .chars()
        .take(max_base_len)
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    while base_clean.ends_with('-') {
        base_clean.pop();
    }
    if base_clean.is_empty() {
        base_clean = "app".to_string();
    }

    let candidate = format!("{base_clean}{suffix}");
    if candidate.len() > 63 {
        candidate.chars().take(63).collect()
    } else {
        candidate
    }
}

/// Compute and validate a preview hostname from the app name and configured suffix.
///
/// Rejects a suffix that is not a DNS suffix, uppercase characters,
/// consecutive dots, or a hostname exceeding 253 characters.
pub fn preview_hostname(app_name: &str, suffix: &str) -> Result<String, AppError> {
    let suffix_trimmed = suffix.trim().trim_matches('.');
    if suffix_trimmed.is_empty() {
        return Err(AppError::validation("domain suffix must not be empty"));
    }

    if suffix.chars().any(|c| c.is_ascii_uppercase()) {
        return Err(AppError::validation("domain suffix must not contain uppercase characters"));
    }

    if suffix.contains("..") {
        return Err(AppError::validation("domain suffix must not contain consecutive dots"));
    }

    if !suffix_trimmed.contains('.') {
        return Err(AppError::validation("domain suffix must be a valid DNS domain with at least one dot"));
    }

    // Enforce the DNS LDH label grammar, not merely an allowed character set.
    // Every label is 1..=63 ASCII octets, starts/ends alphanumeric, and uses
    // only letters, digits, or hyphens. This rejects `-bad`, `bad-`, empty
    // labels, and oversized individual labels before any row is inserted.
    fn valid_label(label: &str) -> bool {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }
    if !valid_label(app_name) {
        return Err(AppError::validation("preview app name is not a valid DNS label"));
    }
    if !suffix_trimmed.split('.').all(valid_label) {
        return Err(AppError::validation(format!("domain suffix `{suffix}` contains an invalid DNS label")));
    }

    let hostname = format!("{app_name}.{suffix_trimmed}");
    if hostname.len() > 253 {
        return Err(AppError::validation(format!(
            "hostname `{hostname}` exceeds maximum length of 253 characters (got {})",
            hostname.len()
        )));
    }

    Ok(hostname)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_app_name_pr() {
        let name = preview_app_name("my-app", "feature-branch", Some(42));
        assert_eq!(name, "my-app-pr-42");
        assert!(name.len() <= 63);
    }

    #[test]
    fn preview_app_name_is_a_dns_label_with_63_byte_truncation() {
        let very_long_base = "a".repeat(100);
        let name = preview_app_name(&very_long_base, "main", Some(123));
        assert!(name.len() <= 63, "length must be <= 63, got {}", name.len());
        assert!(name.ends_with("-pr-123"));
    }

    #[test]
    fn preview_app_name_branch_with_unicode_and_slashes() {
        let name = preview_app_name("web", "feat/cool-feature-🚀-v2", None);
        assert!(name.len() <= 63);
        assert!(name.starts_with("web-pr-feat-cool-feature-"));
        for c in name.chars() {
            assert!(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        }
    }

    #[test]
    fn preview_hostname_rejects_bad_suffixes() {
        // consecutive dots
        assert!(preview_hostname("my-app", "previews..example.com").is_err());
        // uppercase
        assert!(preview_hostname("my-app", "Previews.Example.Com").is_err());
        // no dot
        assert!(preview_hostname("my-app", "localhost").is_err());
        // too long (> 253)
        let long_suffix = format!("{}.com", "a".repeat(260));
        assert!(preview_hostname("app", &long_suffix).is_err());
    }

    #[test]
    fn preview_hostname_rejects_invalid_dns_labels() {
        for suffix in ["-bad.example.com", "bad-.example.com", "bad..example.com", "toolonglabel012345678901234567890123456789012345678901234567890.example.com"] {
            assert!(preview_hostname("api-pr-42", suffix).is_err(), "accepted {suffix}");
        }
        assert!(preview_hostname("-api-pr-42", "previews.example.com").is_err());
    }

    #[test]
    fn preview_hostname_valid() {
        let host = preview_hostname("my-app-pr-42", "previews.example.com").unwrap();
        assert_eq!(host, "my-app-pr-42.previews.example.com");
    }
}
