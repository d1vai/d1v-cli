use std::fmt;
use std::fmt::{Display, Formatter};

use jiff::Timestamp;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::time::deserialize_optional_timestamp;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub slug: String,
    pub is_agent: bool,
    pub picture: String,
    #[serde(default)]
    pub is_onboarded: bool,
    #[serde(default)]
    pub is_admin: bool,
    #[serde(default)]
    pub is_super_admin: bool,
    #[serde(default)]
    pub is_company: bool,
    #[serde(default)]
    pub company_name: String,
    #[serde(default)]
    pub company_website: String,
    #[serde(default)]
    pub industry: String,
    #[serde(default)]
    pub invite_code: String,
    #[serde(default)]
    pub referral_code: String,
    #[serde(default)]
    pub sol_wallet: String,
    #[serde(default)]
    pub sui_wallet: String,
    #[serde(default)]
    pub evm_wallet: String,
    #[serde(default)]
    pub sub: String,
    pub email: Option<String>,
    pub last_login_type: Option<String>,
    pub stripe_customer_id: Option<String>,
}

impl Display for User {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.id)?;

        if !self.slug.is_empty() {
            write!(f, " ({})", self.slug)?;
        }

        if let Some(email) = &self.email
            && !email.is_empty()
        {
            write!(f, " <{email}>")?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptDailyActivity {
    pub start_date: String,
    pub end_date: String,
    pub days: i32,
    pub counts: Vec<DailyCount>,
}

impl Display for PromptDailyActivity {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ~ {} ({} days)",
            self.start_date, self.end_date, self.days
        )?;

        for entry in &self.counts {
            write!(f, "\n  {}: {}", entry.date, entry.count)?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyCount {
    pub date: String,
    pub count: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserApiKey {
    pub id: i64,
    pub name: String,
    pub key_prefix: String,
    #[serde(default, deserialize_with = "deserialize_optional_timestamp")]
    pub created_at: Option<Timestamp>,
    #[serde(default, deserialize_with = "deserialize_optional_timestamp")]
    pub last_used_at: Option<Timestamp>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreatedApiKey {
    pub api_key: SecretString,
    pub item: UserApiKey,
}

/// Plan limits; `workspace_seconds_per_month` is `None` when unlimited.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanLimits {
    pub max_projects: u64,
    pub workspace_seconds_per_month: Option<u64>,
    pub workspace_profile: String,
    pub workspace_storage_gib: u64,
}

/// Usage counted against the plan for the current calendar month (UTC).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanUsage {
    pub projects: u64,
    pub workspace_seconds: u64,
    pub period_start: String,
    pub period_end: String,
}

/// Current plan, limits and usage from `GET /api/user/membership`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Membership {
    pub is_member: bool,
    pub plan: String,
    /// Where the plan comes from: `free`, `subscription`, or `grant` (given by an admin).
    #[serde(default)]
    pub source: Option<String>,
    pub expires_at: Option<String>,
    #[serde(default)]
    pub enforced: bool,
    pub limits: PlanLimits,
    pub usage: PlanUsage,
    pub can_create_project: bool,
    pub can_use_cloud_workspace: bool,
}
