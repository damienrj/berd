//! Filesystem boundary for the user-owned memory store.
//!
//! Renderer IPC is not a trust boundary. Memory UI code knows which paths it
//! intends to touch, but accepting an arbitrary absolute path in a Tauri
//! command turns a compromised renderer into an unrestricted file writer.
//! Every memory mutation resolves against the canonical `~/.me` root here,
//! follows symlinks for existing ancestors, and rejects anything that escapes.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// The canonical memory-store root for this machine.
pub fn memory_store_root() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "Could not determine home directory".to_string())?;
    Ok(home.join(".me"))
}

/// Resolve a renderer-supplied path and prove it stays inside `~/.me`.
///
/// Existing paths are canonicalized directly. For a path that does not exist
/// yet, the nearest existing ancestor is canonicalized and the remaining
/// normal components are appended. That catches symlink escapes without
/// requiring the target file or its immediate parent to exist first.
pub fn validate_memory_path(path: &str) -> Result<PathBuf, String> {
    validate_memory_path_against_root(path, &memory_store_root()?)
}

fn validate_memory_path_against_root(path: &str, root: &Path) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Memory path cannot be empty".to_string());
    }
    let supplied = PathBuf::from(trimmed);
    if !supplied.is_absolute() {
        return Err("Memory path must be absolute".to_string());
    }
    if supplied
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err("Memory path cannot contain traversal components".to_string());
    }

    let canonical_home = root
        .parent()
        .ok_or_else(|| "Memory root has no parent".to_string())?
        .canonicalize()
        .map_err(|error| format!("Could not resolve home directory: {error}"))?;
    let canonical_root = canonical_home.join(".me");

    let resolved = canonicalize_with_missing_tail(&supplied)?;
    if resolved != canonical_root && !resolved.starts_with(&canonical_root) {
        return Err(format!(
            "Path is outside the memory store: {}",
            supplied.display()
        ));
    }
    Ok(resolved)
}

fn canonicalize_with_missing_tail(path: &Path) -> Result<PathBuf, String> {
    let mut ancestor = path;
    let mut tail = Vec::new();
    while !ancestor.exists() {
        let name = ancestor
            .file_name()
            .ok_or_else(|| format!("Could not resolve path: {}", path.display()))?;
        tail.push(name.to_os_string());
        ancestor = ancestor
            .parent()
            .ok_or_else(|| format!("Could not resolve path: {}", path.display()))?;
    }
    let mut resolved = ancestor
        .canonicalize()
        .map_err(|error| format!("Could not resolve '{}': {error}", ancestor.display()))?;
    for component in tail.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

/// Create a UTF-8 memory file without overwriting existing content.
#[tauri::command]
pub fn create_memory_text_file(path: String, contents: String) -> Result<(), String> {
    let target = validate_memory_path(&path)?;
    if target.exists() {
        return Err(format!("File already exists: {}", target.display()));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create '{}': {error}", parent.display()))?;
    }
    fs::write(&target, contents)
        .map_err(|error| format!("Failed to write '{}': {error}", target.display()))
}

/// Overwrite a UTF-8 memory file, creating parent directories as needed.
#[tauri::command]
pub fn write_memory_text_file(path: String, contents: String) -> Result<(), String> {
    let target = validate_memory_path(&path)?;
    if target.is_dir() {
        return Err(format!("Path is a directory: {}", target.display()));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create '{}': {error}", parent.display()))?;
    }
    fs::write(&target, contents)
        .map_err(|error| format!("Failed to write '{}': {error}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(root: &Path, path: &Path) -> Result<PathBuf, String> {
        validate_memory_path_against_root(path.to_str().unwrap(), root)
    }

    #[test]
    fn accepts_files_under_the_store() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".me");
        let path = root.join("topics/travel.md");
        let resolved = validate(&root, &path).unwrap();
        assert!(resolved.ends_with(".me/topics/travel.md"));
    }

    #[test]
    fn rejects_paths_outside_the_store() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".me");
        let path = temp.path().join("Documents/notes.md");
        assert!(validate(&root, &path).is_err());
    }

    #[test]
    fn rejects_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".me");
        let path = root.join("../secrets.md");
        assert!(validate(&root, &path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_escape() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".me");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("escaped")).unwrap();
        assert!(validate(&root, &root.join("escaped/secret.md")).is_err());
    }
    #[test]
    fn projection_preserves_content_outside_berds_markers() {
        let existing = format!("before\n\n{PROJECTION_BEGIN}\nold\n{PROJECTION_END}\n\nafter\n");
        let next = splice_projection(&existing, Some("new block")).unwrap();
        assert!(next.contains("before"));
        assert!(next.contains("after"));
        assert!(next.contains("new block"));
        assert!(!next.contains("old"));
    }

    #[test]
    fn projection_removal_keeps_the_users_content() {
        let existing = format!("rules\n\n{PROJECTION_BEGIN}\nmemory\n{PROJECTION_END}\n");
        let next = splice_projection(&existing, None).unwrap();
        assert_eq!(next, "rules\n\n");
    }
}

const PROJECTION_BEGIN: &str =
    "<!-- BEGIN Berd managed block (from ~/.me/me.md — do not edit here; edit via your me file) -->";
const PROJECTION_END: &str = "<!-- END Berd managed block -->";

fn splice_projection(existing: &str, block: Option<&str>) -> Option<String> {
    let begin = existing.find(PROJECTION_BEGIN);
    let end = existing.find(PROJECTION_END);
    if let (Some(begin), Some(end)) = (begin, end) {
        if end > begin {
            let before = &existing[..begin];
            let after = &existing[end + PROJECTION_END.len()..];
            let next = match block {
                Some(block) => format!("{before}{block}{after}"),
                None => format!("{before}{}", after.trim_start_matches('\n')),
            };
            return (next != existing).then_some(next);
        }
    }
    let Some(block) = block else { return None };
    if existing.trim().is_empty() {
        Some(format!("{block}\n"))
    } else {
        Some(format!("{}\n\n{block}\n", existing.trim_end()))
    }
}

/// Publish/remove Berd's managed memory projection at the one sanctioned
/// app-agnostic target. The renderer cannot choose another file.
#[tauri::command]
pub fn write_memory_agents_projection(block: Option<String>) -> Result<(), String> {
    let home = dirs::home_dir().ok_or_else(|| "Could not determine home directory".to_string())?;
    let path = home.join(".agents/AGENTS.md");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let Some(next) = splice_projection(&existing, block.as_deref()) else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create '{}': {error}", parent.display()))?;
    }
    fs::write(&path, next).map_err(|error| format!("Failed to write '{}': {error}", path.display()))
}
