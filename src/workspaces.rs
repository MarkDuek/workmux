//! Local workspace registrations and optional Git worktree discovery.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::projects::{self, Project};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub project_id: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub excluded: bool,
}

pub fn root() -> Result<PathBuf> {
    Ok(crate::xdg::lodge_state_dir()?.join("workspaces"))
}

fn records(root: &Path) -> Result<Vec<Workspace>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            result.push(
                serde_json::from_slice(&fs::read(&path)?)
                    .with_context(|| format!("Invalid workspace record {}", path.display()))?,
            );
        }
    }
    Ok(result)
}

fn project(projects_root: &Path, id: &str) -> Result<Project> {
    let path = projects::path_for(projects_root, id)?;
    let project: Project = serde_json::from_slice(&fs::read(path).context("Project not found")?)?;
    if project.id != id {
        bail!("Project record ID does not match filename");
    }
    Ok(project)
}

fn save(root: &Path, workspace: &Workspace) -> Result<()> {
    fs::create_dir_all(root)?;
    crate::util::write_atomic_durable(
        &projects::path_for(root, &workspace.id)?,
        &serde_json::to_vec_pretty(workspace)?,
    )
}

fn canonical_dir(path: &Path) -> Result<PathBuf> {
    let expanded = if path == Path::new("~") {
        home::home_dir().context("Could not determine home directory")?
    } else if let Ok(rest) = path.strip_prefix("~/") {
        home::home_dir()
            .context("Could not determine home directory")?
            .join(rest)
    } else {
        path.to_path_buf()
    };
    let path = expanded
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", expanded.display()))?;
    if !path.is_dir() {
        bail!("Workspace must be a directory");
    }
    Ok(path)
}

fn register_locked(
    root: &Path,
    project_id: &str,
    path: PathBuf,
    branch: Option<String>,
) -> Result<Workspace> {
    let existing = records(root)?
        .into_iter()
        .find(|entry| entry.project_id == project_id && entry.path == path);
    let mut workspace = match existing {
        Some(workspace) => workspace,
        None => {
            let id = loop {
                let id = format!("{:016x}", getrandom::u64()?);
                if !projects::path_for(root, &id)?.exists() {
                    break id;
                }
            };
            Workspace {
                id,
                project_id: project_id.into(),
                path,
                git_branch: None,
                excluded: false,
            }
        }
    };
    workspace.excluded = false;
    if branch.is_some() {
        workspace.git_branch = branch;
    }
    save(root, &workspace)?;
    Ok(workspace)
}

pub fn add(projects_root: &Path, root: &Path, project_id: &str, path: &Path) -> Result<Workspace> {
    let _lock = projects::lock(projects_root)?;
    project(projects_root, project_id)?;
    register_locked(root, project_id, canonical_dir(path)?, None)
}

pub fn list(projects_root: &Path, root: &Path, project_id: &str) -> Result<Vec<Workspace>> {
    project(projects_root, project_id)?;
    let mut entries: Vec<_> = records(root)?
        .into_iter()
        .filter(|entry| entry.project_id == project_id && !entry.excluded)
        .collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Scan for checkouts without following symlinked directories or traversing .git.
/// Git's own worktree list supplies branches and linked checkouts.
pub fn discover(projects_root: &Path, root: &Path, project_id: &str) -> Result<Vec<Workspace>> {
    let initial_project = project(projects_root, project_id)?;
    let project_root = canonical_dir(&initial_project.root)?;
    let mut candidates = Vec::new();
    let mut repos = HashSet::new();
    let walker = ignore::WalkBuilder::new(&project_root)
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in walker {
        let entry = entry.context("Could not scan project directory")?;
        if !entry.file_type().is_some_and(|kind| kind.is_dir())
            || !entry.path().join(".git").exists()
        {
            continue;
        }
        let key = crate::git::get_repository_key_in(Some(entry.path()))?;
        if !repos.insert(key) {
            continue;
        }
        for (path, branch) in crate::git::list_worktrees_in(Some(entry.path()))? {
            if let Ok(path) = path.canonicalize()
                && path.starts_with(&project_root)
                && path.is_dir()
            {
                candidates.push((path, branch));
            }
        }
    }
    let _lock = projects::lock(projects_root)?;
    let current = project(projects_root, project_id)?;
    if current.root != initial_project.root {
        bail!("Project root changed during discovery; retry");
    }
    let mut existing = records(root)?;
    // ponytail: linear lookup per worktree; index by path if projects grow large.
    for (path, branch) in candidates {
        if let Some(entry) = existing
            .iter_mut()
            .find(|entry| entry.project_id == project_id && entry.path == path)
        {
            if !entry.excluded && entry.git_branch.as_deref() != Some(&branch) {
                entry.git_branch = Some(branch);
                save(root, entry)?;
            }
        } else {
            let entry = register_locked(root, project_id, path, Some(branch))?;
            existing.push(entry);
        }
    }
    list(projects_root, root, project_id)
}

pub fn remove(projects_root: &Path, root: &Path, project_id: &str, id: &str) -> Result<()> {
    let _lock = projects::lock(projects_root)?;
    let mut project = project(projects_root, project_id)?;
    let path = projects::path_for(root, id)?;
    let mut workspace: Workspace =
        serde_json::from_slice(&fs::read(&path).context("Workspace not found")?)?;
    if workspace.id != id || workspace.project_id != project_id || workspace.excluded {
        bail!("Workspace not found in project");
    }
    if project.default_workspace.as_deref() == Some(id) {
        project.default_workspace = None;
        crate::util::write_atomic_durable(
            &projects::path_for(projects_root, project_id)?,
            &serde_json::to_vec_pretty(&project)?,
        )?;
    }
    // Keep the ID and exclusion so discovery cannot silently recreate the row.
    workspace.excluded = true;
    save(root, &workspace)
}

pub fn set_default(projects_root: &Path, root: &Path, project_id: &str, id: &str) -> Result<()> {
    let _lock = projects::lock(projects_root)?;
    let mut project = project(projects_root, project_id)?;
    if !list(projects_root, root, project_id)?
        .iter()
        .any(|workspace| workspace.id == id)
    {
        bail!("Workspace not found in project");
    }
    project.default_workspace = Some(id.into());
    crate::util::write_atomic_durable(
        &projects::path_for(projects_root, project_id)?,
        &serde_json::to_vec_pretty(&project)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_preserves_ids_exclusions_defaults_and_external_directories() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let projects = base.join("state/projects");
        let registry = base.join("state/workspaces");
        let project_dir = base.join("project");
        let main = project_dir.join("worktrees/main");
        let dev = project_dir.join("worktrees/dev");
        let nested = project_dir.join("worktrees/feat/feat-a");
        let outside_worktree = base.join("outside-worktree");
        let outside = base.join("outside");
        fs::create_dir_all(&main).unwrap();
        fs::create_dir(&outside).unwrap();
        crate::test_support::init_repo(&main);
        crate::test_support::run_git(
            &main,
            &["worktree", "add", "-b", "dev", dev.to_str().unwrap()],
        );
        crate::test_support::run_git(
            &main,
            &["worktree", "add", "-b", "feature", nested.to_str().unwrap()],
        );
        crate::test_support::run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "outside",
                outside_worktree.to_str().unwrap(),
            ],
        );
        let project = projects::add(&projects, "Project", &project_dir).unwrap();
        let rows = discover(&projects, &registry, &project.id).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|entry| entry.path == entry_path(&nested)));
        assert!(
            !rows
                .iter()
                .any(|entry| entry.path == entry_path(&outside_worktree))
        );
        let entry = rows
            .iter()
            .find(|entry| entry.path == dev.canonicalize().unwrap())
            .unwrap();
        let id = entry.id.clone();
        assert_eq!(entry.git_branch.as_deref(), Some("dev"));
        assert_eq!(
            discover(&projects, &registry, &project.id)
                .unwrap()
                .iter()
                .find(|entry| entry.path == entry_path(&dev))
                .unwrap()
                .id,
            id
        );
        let external = add(&projects, &registry, &project.id, &outside).unwrap();
        let second_dir = base.join("second-project");
        fs::create_dir(&second_dir).unwrap();
        let second = projects::add(&projects, "Second", &second_dir).unwrap();
        let second_workspace = add(&projects, &registry, &second.id, &outside).unwrap();
        set_default(&projects, &registry, &second.id, &second_workspace.id).unwrap();
        set_default(&projects, &registry, &project.id, &id).unwrap();
        assert_eq!(
            project_from(&projects, &project.id)
                .default_workspace
                .as_deref(),
            Some(id.as_str())
        );
        remove(&projects, &registry, &project.id, &id).unwrap();
        assert_eq!(project_from(&projects, &project.id).default_workspace, None);
        assert_eq!(
            project_from(&projects, &second.id)
                .default_workspace
                .as_deref(),
            Some(second_workspace.id.as_str())
        );
        assert!(
            !discover(&projects, &registry, &project.id)
                .unwrap()
                .iter()
                .any(|entry| entry.id == id)
        );
        assert!(dev.is_dir());
        assert_eq!(add(&projects, &registry, &project.id, &dev).unwrap().id, id);
        assert!(
            list(&projects, &registry, &project.id)
                .unwrap()
                .iter()
                .any(|entry| entry.id == external.id)
        );
        assert!(set_default(&projects, &registry, &project.id, "bad").is_err());
    }

    fn project_from(root: &Path, id: &str) -> Project {
        project(root, id).unwrap()
    }

    fn entry_path(path: &Path) -> PathBuf {
        path.canonicalize().unwrap()
    }
}
