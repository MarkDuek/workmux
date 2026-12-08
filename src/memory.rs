//! User-reviewed memory proposals.
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub agent: String,
    pub session: String,
    pub project: Option<String>,
    pub scope: String,
    pub target: PathBuf,
    pub base_hash: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<u64>,
}

fn hash(content: Option<&str>) -> String {
    let mut digest = Sha256::new();
    match content {
        Some(content) => {
            digest.update(b"present\0");
            digest.update(content.as_bytes());
        }
        None => digest.update(b"missing\0"),
    }
    format!("{:x}", digest.finalize())
}

fn read_memory(path: &Path) -> Result<Option<String>> {
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => {
            let mut content = Vec::new();
            file.take(16 * 1024 + 1).read_to_end(&mut content)?;
            if content.len() > 16 * 1024 {
                bail!("Memory exceeds 16 KiB");
            }
            Ok(Some(
                String::from_utf8(content).context("Memory is not UTF-8")?,
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "Memory file {} is a symlink; update its target manually",
                path.display()
            )
        }
        Err(error) => Err(error).with_context(|| format!("Reading {}", path.display())),
    }
}

fn proposal_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("memory-proposals");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let metadata = fs::symlink_metadata(&dir)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        bail!(
            "Proposal directory {} must be private (mode 0700)",
            dir.display()
        );
    }
    Ok(dir)
}

fn save(root: &Path, proposal: &Proposal) -> Result<()> {
    let path = crate::projects::path_for(&proposal_dir(root)?, &proposal.id)?;
    crate::util::write_atomic_durable(&path, &serde_json::to_vec_pretty(proposal)?)
}

pub fn create(
    root: &Path,
    agents: &Path,
    agent: &str,
    session: &str,
    project: Option<String>,
    scope: &str,
    after: String,
) -> Result<Proposal> {
    crate::agent_homes::read_identity(agents, agent)?;
    if after.len() > 16 * 1024 || after.trim().is_empty() {
        bail!("Proposed memory must be non-empty and at most 16 KiB");
    }
    let memory = agents.join(agent).join("memory");
    let target = match scope {
        "global" => memory.join("global.md"),
        "project" => crate::agent_homes::project_memory_path(
            &memory,
            project
                .as_deref()
                .context("Project memory requires a project")?,
        )?,
        _ => bail!("Scope must be global or project"),
    };
    let before = read_memory(&target)?;
    if before.as_deref() == Some(after.as_str()) {
        bail!("Proposal does not change memory");
    }
    let proposal = Proposal {
        id: format!("{:016x}", getrandom::u64()?),
        agent: agent.into(),
        session: session.into(),
        project,
        scope: scope.into(),
        target,
        base_hash: hash(before.as_deref()),
        before,
        after: Some(after),
        status: "pending".into(),
        resolved_at: None,
    };
    let path = crate::projects::path_for(&proposal_dir(root)?, &proposal.id)?;
    if path.exists() {
        bail!("Proposal ID collision; retry");
    }
    save(root, &proposal)?;
    Ok(proposal)
}

pub fn list(root: &Path) -> Result<Vec<Proposal>> {
    let mut proposals = Vec::new();
    for entry in fs::read_dir(proposal_dir(root)?)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let mut proposal: Proposal = serde_json::from_slice(&fs::read(&path)?)?;
            reconcile(root, &mut proposal)?;
            if proposal.status == "pending" || proposal.status == "uncertain" {
                proposals.push(proposal);
            }
        }
    }
    proposals.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(proposals)
}

fn mark_approved(proposal: &mut Proposal) {
    proposal.status = "approved".into();
    proposal.before = None;
    proposal.after = None;
}

fn reconcile(root: &Path, proposal: &mut Proposal) -> Result<()> {
    if proposal.status != "applying" {
        return Ok(());
    }
    let current = read_memory(&proposal.target).map(|content| hash(content.as_deref()));
    match current {
        Ok(current) if proposal.after.is_some() && current == hash(proposal.after.as_deref()) => {
            mark_approved(proposal)
        }
        Ok(current) if current == proposal.base_hash => {
            proposal.status = "pending".into();
            proposal.resolved_at = None;
        }
        _ => proposal.status = "uncertain".into(),
    }
    save(root, proposal)
}

pub fn update(root: &Path, id: &str, action: &str, text: Option<String>) -> Result<()> {
    let path = crate::projects::path_for(&proposal_dir(root)?, id)?;
    let mut proposal: Proposal = serde_json::from_slice(&fs::read(path)?)?;
    reconcile(root, &mut proposal)?;
    if proposal.status != "pending" && !(proposal.status == "uncertain" && action == "reject") {
        bail!("Proposal is no longer pending");
    }
    match action {
        "edit" => {
            let text = text.context("Missing proposed content")?;
            if text.trim().is_empty() || text.len() > 16 * 1024 {
                bail!("Proposed memory must be non-empty and at most 16 KiB");
            }
            proposal.after = Some(text);
        }
        "approve" => {
            if text.as_deref() != proposal.after.as_deref() {
                bail!("Proposal changed since review; review it again");
            }
            if proposal.scope == "project" {
                let memory_dir = proposal
                    .target
                    .parent()
                    .and_then(Path::parent)
                    .context("Invalid project memory path")?;
                let current = crate::agent_homes::project_memory_path(
                    memory_dir,
                    proposal.project.as_deref().context("Missing project ID")?,
                )?;
                if current != proposal.target {
                    bail!("Project memory path changed since the proposal");
                }
            }
            if hash(read_memory(&proposal.target)?.as_deref()) != proposal.base_hash {
                bail!("Memory changed since the proposal; create a new proposal");
            }
            let parent = proposal.target.parent().context("Invalid memory path")?;
            fs::create_dir_all(parent)?;
            proposal.status = "applying".into();
            proposal.resolved_at = Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs(),
            );
            save(root, &proposal)?;
            crate::util::write_atomic_durable(
                &proposal.target,
                proposal
                    .after
                    .as_deref()
                    .context("Missing proposed content")?
                    .as_bytes(),
            )?;
            mark_approved(&mut proposal);
        }
        "reject" => {
            proposal.status = "rejected".into();
            proposal.resolved_at = Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs(),
            );
            proposal.before = None;
            proposal.after = None;
        }
        _ => bail!("Unknown proposal action"),
    }
    save(root, &proposal)
}

pub fn approve_reviewed(root: &Path, id: &str, expected: &str, revised: String) -> Result<()> {
    let path = crate::projects::path_for(&proposal_dir(root)?, id)?;
    let proposal: Proposal = serde_json::from_slice(&fs::read(path)?)?;
    if proposal.status != "pending" || proposal.after.as_deref() != Some(expected) {
        bail!("Proposal changed since review; review it again");
    }
    if revised != expected {
        update(root, id, "edit", Some(revised.clone()))?;
    }
    update(root, id, "approve", Some(revised))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_approvals_reconcile_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let agents = tmp.path().join("agents");
        crate::agent_homes::create(&agents, "alice").unwrap();
        let target = agents.join("alice/memory/global.md");
        let mut proposal = create(
            &root,
            &agents,
            "alice",
            "session",
            None,
            "global",
            "approved text".into(),
        )
        .unwrap();
        proposal.status = "applying".into();
        proposal.resolved_at = Some(123);
        save(&root, &proposal).unwrap();
        let pending = list(&root).unwrap();
        assert_eq!(pending[0].status, "pending");
        assert!(pending[0].resolved_at.is_none());

        proposal.status = "applying".into();
        proposal.resolved_at = Some(123);
        save(&root, &proposal).unwrap();
        fs::write(&target, "approved text").unwrap();
        assert!(list(&root).unwrap().is_empty());
        let audit: Proposal = serde_json::from_slice(
            &fs::read(
                crate::projects::path_for(&root.join("memory-proposals"), &proposal.id).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(audit.status, "approved");
        assert!(audit.before.is_none() && audit.after.is_none());

        let mut second = create(
            &root,
            &agents,
            "alice",
            "session",
            None,
            "global",
            "new text".into(),
        )
        .unwrap();
        second.status = "applying".into();
        save(&root, &second).unwrap();
        fs::write(&target, "external edit").unwrap();
        assert_eq!(list(&root).unwrap()[0].status, "uncertain");
        assert!(update(&root, &second.id, "approve", Some("new text".into())).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "external edit");
    }

    #[test]
    fn refuses_symlinked_memory_without_replacing_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let agents = tmp.path().join("agents");
        crate::agent_homes::create(&agents, "alice").unwrap();
        let target = agents.join("alice/memory/global.md");
        let proposal = create(
            &root,
            &agents,
            "alice",
            "session",
            None,
            "global",
            "updated".into(),
        )
        .unwrap();
        let external = tmp.path().join("external");
        fs::write(&external, "# Global memory\n").unwrap();
        fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&external, &target).unwrap();
        let error = update(&root, &proposal.id, "approve", Some("updated".into())).unwrap_err();
        assert!(format!("{error:#}").contains("symlink"));
        assert!(
            fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(external).unwrap(), "# Global memory\n");
    }

    #[test]
    fn review_conflicts_and_audit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let agents = tmp.path().join("agents");
        crate::agent_homes::create(&agents, "alice").unwrap();
        let memory = agents.join("alice/memory/global.md");
        let proposal = create(
            &root,
            &agents,
            "alice",
            "session",
            None,
            "global",
            "new memory".into(),
        )
        .unwrap();
        assert_eq!(list(&root).unwrap().len(), 1);
        update(&root, &proposal.id, "edit", Some("edited memory".into())).unwrap();
        assert!(update(&root, &proposal.id, "approve", Some("new memory".into())).is_err());
        fs::write(&memory, "concurrent edit").unwrap();
        assert!(update(&root, &proposal.id, "approve", Some("edited memory".into())).is_err());
        assert_eq!(fs::read_to_string(&memory).unwrap(), "concurrent edit");
        update(&root, &proposal.id, "reject", None).unwrap();
        let record: Proposal = serde_json::from_slice(
            &fs::read(
                crate::projects::path_for(&root.join("memory-proposals"), &proposal.id).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(record.status, "rejected");
        assert!(record.before.is_none() && record.after.is_none());
        let approved = create(
            &root,
            &agents,
            "alice",
            "session",
            None,
            "global",
            "approved memory".into(),
        )
        .unwrap();
        update(
            &root,
            &approved.id,
            "approve",
            Some("approved memory".into()),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&memory).unwrap(), "approved memory");
        assert!(list(&root).unwrap().is_empty());
    }

    #[test]
    fn project_target_stays_bound_and_rejects_a_new_matching_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let agents = tmp.path().join("agents");
        crate::agent_homes::create(&agents, "alice").unwrap();
        crate::agent_homes::create(&agents, "bob").unwrap();
        let id = "0123456789abcdef";
        let proposal = create(
            &root,
            &agents,
            "alice",
            "session",
            Some(id.into()),
            "project",
            "project fact".into(),
        )
        .unwrap();
        assert!(proposal.target.starts_with(agents.join("alice")));
        fs::write(
            agents
                .join("alice/memory/projects")
                .join(format!("renamed--{id}.md")),
            "other",
        )
        .unwrap();
        assert!(update(&root, &proposal.id, "approve", Some("project fact".into())).is_err());
        assert!(
            !agents
                .join("bob/memory/projects")
                .join(format!("{id}.md"))
                .exists()
        );
    }

    #[test]
    fn edited_review_cannot_overwrite_a_changed_proposal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let agents = tmp.path().join("agents");
        crate::agent_homes::create(&agents, "alice").unwrap();
        let proposal = create(
            &root,
            &agents,
            "alice",
            "session",
            None,
            "global",
            "original".into(),
        )
        .unwrap();
        update(
            &root,
            &proposal.id,
            "edit",
            Some("someone else's edit".into()),
        )
        .unwrap();
        assert!(approve_reviewed(&root, &proposal.id, "original", "my edit".into()).is_err());
        assert_eq!(
            list(&root).unwrap()[0].after.as_deref(),
            Some("someone else's edit")
        );
        approve_reviewed(
            &root,
            &proposal.id,
            "someone else's edit",
            "approved edit".into(),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(agents.join("alice/memory/global.md")).unwrap(),
            "approved edit"
        );
    }
}
