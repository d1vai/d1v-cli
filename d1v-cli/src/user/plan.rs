use d1v_api::Membership;

use crate::Context;
use crate::error::Result;
use crate::text::{Field, Fields, Line, Render, RenderContext, Span, Text};
use crate::theme;

/// Formats seconds as hours with one decimal, e.g. `1.5 h`.
fn hours(seconds: u64) -> String {
    format!("{:.1} h", seconds as f64 / 3600.0)
}

/// Returns the first ten characters (the date) of an ISO timestamp.
fn date(value: &str) -> &str {
    value.get(..10).unwrap_or(value)
}

fn workspace_usage(membership: &Membership) -> String {
    let used = hours(membership.usage.workspace_seconds);
    match membership.limits.workspace_seconds_per_month {
        Some(limit) => format!("{used} / {}", hours(limit)),
        None => format!("{used} / unlimited"),
    }
}

struct PlanView<'a>(&'a Membership);

impl Render for PlanView<'_> {
    fn render(&self, ctx: &mut RenderContext<'_>) -> std::io::Result<()> {
        let membership = self.0;
        Text::new()
            .line(Line::styled(
                format!("Plan: {}", membership.plan),
                theme::ansi::success(),
            ))
            .render(ctx)?;
        let field = |label: &'static str, value: String| {
            Field::new(
                Span::styled(label, theme::ansi::label()),
                Line::styled(value, theme::ansi::value()),
            )
        };
        let source = match membership.source.as_deref() {
            Some("subscription") => "subscription",
            Some("grant") => "granted by d1v",
            _ => "-",
        };
        Fields::new([
            field("Source", source.to_string()),
            field(
                "Renews / expires",
                membership
                    .expires_at
                    .as_deref()
                    .map_or_else(|| "-".to_string(), |value| date(value).to_string()),
            ),
            field(
                "Projects",
                format!(
                    "{} / {}",
                    membership.usage.projects, membership.limits.max_projects
                ),
            ),
            field("Cloud workspace this month", workspace_usage(membership)),
            field(
                "Usage resets",
                date(&membership.usage.period_end).to_string(),
            ),
            field(
                "Container performance",
                membership.limits.workspace_profile.clone(),
            ),
            field(
                "Workspace storage",
                format!("{} GiB", membership.limits.workspace_storage_gib),
            ),
        ])
        .indent(2)
        .render(ctx)?;
        if !membership.can_create_project || !membership.can_use_cloud_workspace {
            writeln!(ctx.writer)?;
            let mut text = Text::new();
            if !membership.can_create_project {
                text = text.line(Line::styled(
                    "Project limit reached: upgrade your plan to create more projects.".to_string(),
                    theme::ansi::warning(),
                ));
            }
            if !membership.can_use_cloud_workspace {
                text = text.line(Line::styled(
                    "Cloud workspace hours are used up for this month. Local development and `d1v deploy` keep working."
                        .to_string(),
                    theme::ansi::warning(),
                ));
            }
            text.render(ctx)?;
        }
        Ok(())
    }
}

pub async fn run(ctx: &Context) -> Result {
    let membership = ctx.client.user().membership().await?;
    ctx.present(PlanView(&membership), &membership)
}

#[cfg(test)]
mod tests {
    use super::*;
    use d1v_api::{PlanLimits, PlanUsage};

    fn membership(limit: Option<u64>) -> Membership {
        Membership {
            is_member: limit.is_none(),
            plan: "free".to_string(),
            source: None,
            expires_at: None,
            enforced: false,
            limits: PlanLimits {
                max_projects: 10,
                workspace_seconds_per_month: limit,
                workspace_profile: "basic".to_string(),
                workspace_storage_gib: 5,
            },
            usage: PlanUsage {
                projects: 3,
                workspace_seconds: 5400,
                period_start: "2026-12-01T00:00:00".to_string(),
                period_end: "2027-01-01T00:00:00".to_string(),
            },
            can_create_project: true,
            can_use_cloud_workspace: true,
        }
    }

    #[test]
    fn formats_workspace_usage_with_and_without_limit() {
        assert_eq!(workspace_usage(&membership(Some(10800))), "1.5 h / 3.0 h");
        assert_eq!(workspace_usage(&membership(None)), "1.5 h / unlimited");
    }

    #[test]
    fn date_keeps_only_the_day() {
        assert_eq!(date("2027-01-01T00:00:00"), "2027-01-01");
        assert_eq!(date("short"), "short");
    }
}
