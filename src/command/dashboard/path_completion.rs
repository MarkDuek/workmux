//! Directory completion for dashboard path inputs.

use std::path::{Path, PathBuf};

/// Cycle through directory matches for the original typed prefix.
pub fn complete(input: &mut String, prefix: &mut Option<String>) {
    let typed = prefix.get_or_insert_with(|| input.clone());
    let (parent, name) = typed.rsplit_once('/').unwrap_or(("", typed.as_str()));
    let display_parent = if typed.contains('/') {
        format!("{parent}/")
    } else {
        String::new()
    };
    let directory = if display_parent == "~/" {
        home::home_dir()
    } else if let Some(rest) = display_parent.strip_prefix("~/") {
        home::home_dir().map(|home| home.join(rest))
    } else if display_parent.is_empty() {
        Some(PathBuf::from("."))
    } else {
        Some(Path::new(&display_parent).to_path_buf())
    };
    let Some(entries) = directory.and_then(|path| std::fs::read_dir(path).ok()) else {
        return;
    };
    let mut matches: Vec<String> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let filename = entry.file_name().into_string().ok()?;
            if filename.starts_with(name)
                && (name.starts_with('.') || !filename.starts_with('.'))
                && entry.path().is_dir()
            {
                Some(format!("{display_parent}{filename}/"))
            } else {
                None
            }
        })
        .collect();
    matches.sort();
    if !matches.is_empty() {
        let index = matches
            .iter()
            .position(|candidate| candidate == input)
            .map_or(0, |index| (index + 1) % matches.len());
        *input = matches.swap_remove(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_directories_and_preserves_typed_prefix() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("project-a")).unwrap();
        std::fs::create_dir(temp.path().join("project-b")).unwrap();
        std::fs::write(temp.path().join("project-file"), "").unwrap();
        let mut input = format!("{}/proj", temp.path().display());
        let mut prefix = None;
        complete(&mut input, &mut prefix);
        assert!(input.ends_with("/project-a/"));
        complete(&mut input, &mut prefix);
        assert!(input.ends_with("/project-b/"));
        complete(&mut input, &mut prefix);
        assert!(input.ends_with("/project-a/"));
        input.push('x');
        prefix = None;
        let unchanged = input.clone();
        complete(&mut input, &mut prefix);
        assert_eq!(input, unchanged);
    }
}
