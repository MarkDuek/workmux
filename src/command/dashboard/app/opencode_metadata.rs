//! Read-only OpenCode metadata for live dashboard panes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;

use crate::agent_display::strip_oc_title_prefix;
use crate::agent_identity::{AgentKind, classify_agent_kind};
use crate::multiplexer::AgentPane;

#[derive(Debug, Deserialize)]
struct Page {
    data: Vec<Session>,
}

#[derive(Debug, Deserialize)]
struct Session {
    #[serde(default)]
    id: Option<String>,
    title: Option<String>,
    agent: Option<String>,
    model: Option<Model>,
    location: Location,
}

#[derive(Debug, Deserialize)]
struct Model {
    id: String,
}

#[derive(Debug, Deserialize)]
struct Location {
    directory: PathBuf,
}

#[derive(Debug)]
pub struct SessionInfo {
    id: Option<String>,
    title: String,
    pub agent: Option<String>,
    pub model: Option<String>,
}

pub type Metadata = HashMap<PathBuf, Vec<SessionInfo>>;

pub fn harness(agent: &AgentPane) -> Option<String> {
    if agent
        .pane_title
        .as_deref()
        .is_some_and(|title| title.trim_start().starts_with("OC |"))
    {
        return Some("OpenCode".into());
    }
    let classified =
        classify_agent_kind(agent.agent_command.as_deref(), agent.pane_title.as_deref());
    agent
        .agent_kind
        .as_deref()
        .or(classified.as_deref())
        .map(|name| {
            AgentKind::from_str(name)
                .map_or_else(|| name.to_string(), |kind| kind.default_label().into())
        })
}

pub fn for_pane<'a>(agent: &AgentPane, metadata: &'a Metadata) -> Option<&'a SessionInfo> {
    for_pane_or_session(agent, metadata, None)
}

pub fn for_pane_or_session<'a>(
    agent: &AgentPane,
    metadata: &'a Metadata,
    session_id: Option<&str>,
) -> Option<&'a SessionInfo> {
    if agent.remote.is_some() || harness(agent).as_deref() != Some("OpenCode") {
        return None;
    }
    let sessions = metadata.get(&agent.path)?;
    if let Some(session_id) = session_id
        && let Some(session) = sessions
            .iter()
            .find(|session| session.id.as_deref() == Some(session_id))
    {
        return Some(session);
    }
    let title = strip_oc_title_prefix(agent.pane_title.as_deref()?).trim();
    let title = title.strip_prefix("... ").unwrap_or(title);
    let mut matches = sessions.iter().filter(|session| session.title == title);
    let session = matches.next()?;
    matches.next().is_none().then_some(session)
}

/// Fetch only the directories of locally running OpenCode panes. No saved
/// session is added to the dashboard; titles only join metadata to live panes.
pub fn fetch(paths: Vec<PathBuf>) -> Metadata {
    let mut metadata = HashMap::new();
    for path in paths {
        let path_text = path.to_string_lossy();
        let encoded = utf8_percent_encode(&path_text, NON_ALPHANUMERIC);
        let url = format!("/api/session?directory={encoded}&parentID=null&limit=50");
        let Ok(output) = Command::new("opencode").args(["api", "get", &url]).output() else {
            break;
        };
        if !output.status.success() {
            continue;
        }
        if let Ok(page) = serde_json::from_slice::<Page>(&output.stdout) {
            metadata.insert(
                path.clone(),
                page.data
                    .into_iter()
                    .filter(|session| session.location.directory == path)
                    .filter_map(|session| {
                        Some(SessionInfo {
                            id: session.id,
                            title: session.title?,
                            agent: session.agent,
                            model: session.model.map(|model| model.id),
                        })
                    })
                    .collect(),
            );
        }
    }
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unique_titles_can_supply_model_and_agent() {
        let agent = AgentPane {
            session: "project".into(),
            window_name: "shell".into(),
            pane_id: "%1".into(),
            window_id: String::new(),
            window_index: None,
            path: "/code/project".into(),
            pane_title: Some("OC | Investigation".into()),
            status: None,
            status_ts: None,
            activity_ts: None,
            updated_ts: None,
            window_cmd: None,
            agent_command: Some("opencode".into()),
            agent_kind: Some("opencode".into()),
            prompt: None,
            remote: None,
        };
        let mut metadata = Metadata::from([(
            agent.path.clone(),
            vec![SessionInfo {
                id: Some("ses_1".into()),
                title: "Investigation".into(),
                agent: Some("build".into()),
                model: Some("gpt-6-sol".into()),
            }],
        )]);
        let session = for_pane(&agent, &metadata).unwrap();
        assert_eq!(session.agent.as_deref(), Some("build"));
        assert_eq!(session.model.as_deref(), Some("gpt-6-sol"));
        metadata.get_mut(&agent.path).unwrap().push(SessionInfo {
            id: Some("ses_2".into()),
            title: "Investigation".into(),
            agent: Some("plan".into()),
            model: None,
        });
        assert!(for_pane(&agent, &metadata).is_none());
        let exact = for_pane_or_session(&agent, &metadata, Some("ses_2")).unwrap();
        assert_eq!(exact.agent.as_deref(), Some("plan"));
    }

    #[test]
    fn parses_opencode_session_model_and_profile() {
        let page: Page = serde_json::from_str(
            r#"{"data":[{"title":"Investigation","agent":"build","model":{"id":"gpt-6-sol"},"location":{"directory":"/code/project"}}]}"#,
        )
        .unwrap();
        assert_eq!(page.data[0].agent.as_deref(), Some("build"));
        assert_eq!(
            page.data[0].model.as_ref().map(|model| model.id.as_str()),
            Some("gpt-6-sol")
        );
    }
}
