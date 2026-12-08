//! Persistent agent homes, independent of projects and harnesses.

use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

pub fn root() -> Result<PathBuf> {
    Ok(home::home_dir()
        .context("Could not determine home directory")?
        .join(".lodge"))
}

pub fn create(root: &Path, name: &str) -> Result<PathBuf> {
    create_with_skills(root, name, "", &[])
}

pub fn skills(root: &Path) -> Result<Vec<String>> {
    let dir = root.join("skills");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry.path().join("SKILL.md").is_file()
            && let Some(name) = entry.file_name().to_str()
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

pub fn create_skill(root: &Path, name: &str, description: &str) -> Result<PathBuf> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        || !name.as_bytes()[0].is_ascii_alphanumeric()
    {
        bail!(
            "Skill name must start with a lowercase letter or digit and contain only lowercase letters, digits, and hyphens"
        );
    }
    if description.trim().is_empty() {
        bail!("Skill description cannot be empty");
    }
    let skills = root.join("skills");
    fs::create_dir_all(&skills)?;
    let dir = skills.join(name);
    fs::create_dir(&dir).with_context(|| format!("Could not create skill {}", dir.display()))?;
    let path = dir.join("SKILL.md");
    let description = serde_json::to_string(description.trim())?;
    fs::write(
        &path,
        format!("---\nname: {name}\ndescription: {description}\n---\n\n"),
    )?;
    Ok(path)
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        || !name.as_bytes()[0].is_ascii_alphanumeric()
    {
        bail!(
            "Agent name must start with a lowercase letter or digit and contain only lowercase letters, digits, and hyphens"
        );
    }
    if name == "skills" {
        bail!("The name 'skills' is reserved for the shared skill library");
    }
    Ok(())
}

pub fn read_identity(root: &Path, name: &str) -> Result<String> {
    validate_name(name)?;
    let path = root.join(name).join("identity.md");
    let content = fs::read_to_string(&path).with_context(|| {
        format!(
            "Could not read agent '{name}' identity at {}",
            path.display()
        )
    })?;
    if content.trim().is_empty() {
        bail!("Agent '{name}' has an empty identity.md");
    }
    Ok(content)
}

pub fn create_with_skills(
    root: &Path,
    name: &str,
    role: &str,
    selected: &[String],
) -> Result<PathBuf> {
    validate_name(name)?;
    let available = skills(root)?;
    if selected.iter().any(|skill| !available.contains(skill)) {
        bail!("A selected skill is no longer available");
    }
    fs::create_dir_all(root)?;
    let dir = root.join(name);
    fs::create_dir(&dir).with_context(|| format!("Could not create agent {}", dir.display()))?;
    fs::create_dir_all(dir.join("memory/projects"))?;
    fs::create_dir(dir.join("skills"))?;
    fs::write(
        dir.join("identity.md"),
        format!("# {name}\n\n{}\n", role.trim()),
    )?;
    fs::write(dir.join("memory/global.md"), "# Global memory\n")?;
    for skill in selected {
        std::os::unix::fs::symlink(
            Path::new("../../skills").join(skill),
            dir.join("skills").join(skill),
        )?;
    }
    Ok(dir)
}

pub fn list(root: &Path) -> Result<Vec<String>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry.path().join("identity.md").is_file()
            && let Some(name) = entry.file_name().to_str()
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_lists_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agents");
        assert!(list(&root).unwrap().is_empty());
        let alice = create(&root, "alice").unwrap();
        fs::write(alice.join("identity.md"), "personal identity").unwrap();
        assert!(create(&root, "alice").is_err());
        assert!(create(&root, "../escape").is_err());
        assert_eq!(
            fs::read_to_string(alice.join("identity.md")).unwrap(),
            "personal identity"
        );
        assert!(alice.join("memory/global.md").is_file());
        assert!(alice.join("memory/projects").is_dir());
        assert_eq!(list(&root).unwrap(), ["alice"]);
    }

    #[test]
    fn assigns_shared_skills_without_copying() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("skills/review")).unwrap();
        fs::write(root.join("skills/review/SKILL.md"), "review").unwrap();
        let dir = create_with_skills(root, "bob", "Reviewer", &["review".into()]).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("skills/review/SKILL.md")).unwrap(),
            "review"
        );
        assert!(
            fs::read_to_string(dir.join("identity.md"))
                .unwrap()
                .contains("Reviewer")
        );
        assert!(create(root, "skills").is_err());
    }

    #[test]
    fn creates_shared_skill_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(create_skill(root, "../bad", "description").is_err());
        assert!(create_skill(root, "review", "").is_err());
        let path = create_skill(root, "review", "Review: safely").unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("description: \"Review: safely\"")
        );
        assert!(create_skill(root, "review", "different").is_err());
        assert_eq!(skills(root).unwrap(), ["review"]);
    }

    #[test]
    fn reads_and_validates_agent_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(read_identity(root, "../escape").is_err());
        assert!(read_identity(root, "skills").is_err());
        assert!(read_identity(root, "missing").is_err());

        create_with_skills(root, "alice", "Security reviewer", &[]).unwrap();
        let content = read_identity(root, "alice").unwrap();
        assert!(content.contains("Security reviewer"));

        fs::write(root.join("alice/identity.md"), "  \n ").unwrap();
        assert!(read_identity(root, "alice").is_err());
    }
}
