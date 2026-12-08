//! Local registrations; project directories remain user-owned.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_workspace: Option<String>,
}

pub fn root() -> Result<PathBuf> {
    Ok(crate::xdg::lodge_state_dir()?.join("projects"))
}

pub(crate) fn lock(root: &Path) -> Result<Flock<File>> {
    fs::create_dir_all(root)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".lock"))?;
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, error)| error.into())
}

pub fn list(root: &Path) -> Result<Vec<Project>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut projects = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let content = fs::read(&path).with_context(|| format!("Reading {}", path.display()))?;
            projects.push(
                serde_json::from_slice::<Project>(&content)
                    .with_context(|| format!("Invalid project record {}", path.display()))?,
            );
        }
    }
    projects.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    Ok(projects)
}

pub(crate) fn path_for(root: &Path, id: &str) -> Result<PathBuf> {
    if id.len() != 16
        || !id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        bail!("Invalid project ID");
    }
    Ok(root.join(format!("{id}.json")))
}

fn validate(root: &Path, id: Option<&str>, name: &str, directory: &Path) -> Result<PathBuf> {
    if name.trim().is_empty() {
        bail!("Project name cannot be empty");
    }
    let expanded = if directory == Path::new("~") {
        home::home_dir().context("Could not determine home directory")?
    } else if let Ok(rest) = directory.strip_prefix("~/") {
        home::home_dir()
            .context("Could not determine home directory")?
            .join(rest)
    } else {
        directory.to_path_buf()
    };
    let directory = expanded
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", directory.display()))?;
    if !directory.is_dir() {
        bail!("Project root must be a directory");
    }
    for project in list(root)? {
        if Some(project.id.as_str()) != id && project.root == directory {
            bail!(
                "Directory is already registered as '{}' ({})",
                project.name,
                project.id
            );
        }
    }
    Ok(directory)
}

pub fn add(root: &Path, name: &str, directory: &Path) -> Result<Project> {
    let _lock = lock(root)?;
    let directory = validate(root, None, name, directory)?;
    let id = loop {
        let id = format!("{:016x}", getrandom::u64()?);
        if !path_for(root, &id)?.exists() {
            break id;
        }
    };
    let project = Project {
        id,
        name: name.trim().into(),
        root: directory,
        default_workspace: None,
    };
    crate::util::write_atomic_durable(
        &path_for(root, &project.id)?,
        &serde_json::to_vec_pretty(&project)?,
    )?;
    Ok(project)
}

pub fn edit(root: &Path, id: &str, name: &str, directory: &Path) -> Result<Project> {
    let _lock = lock(root)?;
    let path = path_for(root, id)?;
    let old: Project = serde_json::from_slice(&fs::read(&path).context("Project not found")?)?;
    if old.id != id {
        bail!("Project record ID does not match filename");
    }
    let directory = validate(root, Some(id), name, directory)?;
    let project = Project {
        id: id.into(),
        name: name.trim().into(),
        root: directory,
        default_workspace: old.default_workspace,
    };
    crate::util::write_atomic_durable(&path, &serde_json::to_vec_pretty(&project)?)?;
    Ok(project)
}

pub fn remove(root: &Path, id: &str) -> Result<()> {
    let _lock = lock(root)?;
    fs::remove_file(path_for(root, id)?).context("Could not unregister project")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registrations_persist_reject_duplicates_and_never_delete_projects() {
        let temp = tempfile::tempdir().unwrap();
        let registry = temp.path().join("state/projects");
        let project_dir = temp.path().join("project");
        fs::create_dir(&project_dir).unwrap();
        fs::write(project_dir.join("keep"), "data").unwrap();
        let project = add(&registry, "Research", &project_dir).unwrap();
        assert_eq!(list(&registry).unwrap(), [project.clone()]);
        assert!(add(&registry, "duplicate", &project_dir).is_err());
        let edited = edit(&registry, &project.id, "Renamed", &project_dir).unwrap();
        assert_eq!(edited.id, project.id);
        assert_eq!(list(&registry).unwrap()[0].name, "Renamed");
        assert!(add(&registry, "missing", &temp.path().join("missing")).is_err());
        assert!(remove(&registry, "../escape").is_err());
        remove(&registry, &project.id).unwrap();
        assert!(list(&registry).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(project_dir.join("keep")).unwrap(),
            "data"
        );
    }
}
