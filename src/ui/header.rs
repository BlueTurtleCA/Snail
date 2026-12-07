//! The header bar: agent identity, session, workspace and usage meter.

use std::path::Path;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::acp::UsageCost;

/// The header's data source.
#[derive(Debug, Clone, PartialEq)]
pub struct HeaderInfo {
    /// Agent name (e.g. `"Terrapin"`).
    pub agent_name: String,
    /// Agent version (e.g. `"1.0.0"`).
    pub agent_version: String,
    /// Negotiated protocol version.
    pub protocol_version: u32,
    /// The current session id (shown truncated).
    pub session_id: String,
    /// The workspace root.
    pub workspace: std::path::PathBuf,
    /// Token usage (used, size) from the latest `usage_update`, if any.
    pub usage: Option<(u64, u64)>,
    /// Cumulative session cost from the latest `usage_update`, if any.
    pub cost: Option<UsageCost>,
}

/// Renders the header line. The title is truncated to `width` (minus the
/// usage span) so the whole line fits; the caller's layout does not clip.
pub fn header_line(info: &HeaderInfo, width: usize) -> Line<'static> {
    let session_short = shorten_session(&info.session_id);
    let workspace = info.workspace.display().to_string();
    let mut usage = match info.usage {
        Some((used, size)) if size > 0 => {
            let pct = (used as f64) / (size as f64) * 100.0;
            format!("{used}/{size} tok ({pct:.0}%)")
        }
        _ => "-".to_string(),
    };
    if let Some(cost) = &info.cost {
        usage.push_str(" | ");
        usage.push_str(&format_cost(cost));
    }

    let usage_width = usage.chars().count() + 2; // trailing separator
    let title_width = width.saturating_sub(usage_width);

    let full_title = format!(
        "{} v{} | protocol v{} | sess {} | {}",
        info.agent_name, info.agent_version, info.protocol_version, session_short, workspace
    );

    let title = truncate_str(&full_title, title_width);

    Line::from(vec![
        Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ", Style::default().fg(Color::DarkGray)),
        Span::styled(usage, Style::default().fg(Color::Yellow)),
    ])
}

/// Formats a cumulative session cost: `$0.05` for USD, `0.05 credits` for
/// anything else (the spec allows non-currency units).
pub fn format_cost(cost: &UsageCost) -> String {
    if cost.currency.eq_ignore_ascii_case("usd") {
        format!("${:.2}", cost.amount)
    } else {
        format!("{:.2} {}", cost.amount, cost.currency)
    }
}

/// Shortens a session id for display (first 8 chars).
pub fn shorten_session(session_id: &str) -> &str {
    if session_id.len() > 8 {
        &session_id[..8]
    } else {
        session_id
    }
}

/// Truncates a string to at most `width` chars, adding an ellipsis when cut.
fn truncate_str(s: &str, width: usize) -> String {
    let len = s.chars().count();
    if len <= width {
        return s.to_string();
    }
    if width <= 1 {
        return ".".to_string();
    }
    let mut out: String = s.chars().take(width - 1).collect();
    out.push('.');
    out
}

/// Convenience: build the header info from a session + client-side state.
pub fn new_info(
    agent_name: &str,
    agent_version: &str,
    protocol_version: u32,
    session_id: &str,
    workspace: &Path,
    usage: Option<(u64, u64)>,
    cost: Option<UsageCost>,
) -> HeaderInfo {
    HeaderInfo {
        agent_name: agent_name.to_string(),
        agent_version: agent_version.to_string(),
        protocol_version,
        session_id: session_id.to_string(),
        workspace: workspace.to_path_buf(),
        usage,
        cost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_session_truncates() {
        assert_eq!(shorten_session("abcdefgh12345678"), "abcdefgh");
        assert_eq!(shorten_session("short"), "short");
    }

    #[test]
    fn header_renders_usage() {
        let info = new_info(
            "Terrapin",
            "1.0.0",
            1,
            "sess-1234567",
            Path::new("/ws"),
            Some((1500, 16000)),
            None,
        );
        let line = header_line(&info, 200);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("Terrapin"), "missing agent name: {text}");
        assert!(text.contains("1500/16000"), "missing usage: {text}");
    }

    #[test]
    fn header_renders_cost() {
        let info = new_info(
            "Terrapin",
            "1.0.0",
            1,
            "sess-1234567",
            Path::new("/ws"),
            Some((1500, 16000)),
            Some(UsageCost {
                amount: 0.045,
                currency: "USD".to_string(),
            }),
        );
        let line = header_line(&info, 200);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.contains("$0.05") || text.contains("$0.04"),
            "missing cost: {text}"
        );

        let credits = new_info(
            "Terrapin",
            "1.0.0",
            1,
            "sess",
            Path::new("/ws"),
            Some((1, 100)),
            Some(UsageCost {
                amount: 12.5,
                currency: "credits".to_string(),
            }),
        );
        let line = header_line(&credits, 200);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.contains("12.50 credits"),
            "missing credit cost: {text}"
        );
    }

    #[test]
    fn header_renders_without_usage() {
        let info = new_info("Terrapin", "1.0.0", 1, "sess", Path::new("/ws"), None, None);
        let line = header_line(&info, 200);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("-"), "missing placeholder usage: {text}");
    }

    #[test]
    fn header_truncates_to_width() {
        let info = new_info(
            "Terrapin",
            "1.0.0",
            1,
            "sess-1234567",
            Path::new("/some/very/long/workspace/path/that/wont/fit"),
            None,
            None,
        );
        let line = header_line(&info, 40);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.chars().count() <= 42, "line too wide: {text:?}");
    }
}
