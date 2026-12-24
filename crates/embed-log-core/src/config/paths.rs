//! Shared config-relative path resolution.

use std::path::{Path, PathBuf};

/// Resolve the logs root directory: an absolute `logs_dir` passes through
/// unchanged; a relative one resolves against the config file's parent
/// directory.
pub fn resolve_logs_root(config_path: &Path, logs_dir: &str) -> PathBuf {
    resolve_relative_to_config(config_path, logs_dir)
}

/// Resolve a config-relative path (e.g. `parser.database` for zephyr-dict).
pub fn resolve_relative_to_config(config_path: &Path, rel: &str) -> PathBuf {
    let path = PathBuf::from(rel);
    if path.is_absolute() {
        path
    } else {
        let joined = config_path.parent().unwrap_or(Path::new(".")).join(path);
        joined.canonicalize().unwrap_or(joined)
    }
}

const MAX_DICTIONARIES_IN_FOLDER: usize = 512;
const MAX_FOLDER_DEPTH: usize = 8;

/// Find `log_dictionary*.json` files below `dir`, newest build first (ties by path).
/// Symlinked folders are not followed, so a link cycle cannot loop.
pub fn discover_dictionaries(dir: &Path) -> Result<Vec<String>, String> {
    fn walk(
        dir: &Path,
        depth: usize,
        found: &mut Vec<(std::time::SystemTime, String)>,
    ) -> Result<(), String> {
        for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() {
                if depth < MAX_FOLDER_DEPTH {
                    walk(&path, depth + 1, found)?;
                }
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("log_dictionary") && name.ends_with(".json") {
                // A symlink to a file is followed here; a failed stat sorts last.
                let modified = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                found.push((modified, path.display().to_string()));
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk(dir, 0, &mut found)?;
    if found.len() > MAX_DICTIONARIES_IN_FOLDER {
        return Err(format!(
            "{} holds more than {MAX_DICTIONARIES_IN_FOLDER} dictionaries; point at a narrower folder",
            dir.display()
        ));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(found.into_iter().map(|(_, path)| path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_resolves_against_config_dir() {
        assert_eq!(
            resolve_logs_root(Path::new("/etc/app/embed-log.yml"), "logs/"),
            PathBuf::from("/etc/app/logs/")
        );
    }

    #[test]
    fn absolute_passes_through() {
        let abs = if cfg!(windows) {
            r"C:\var\logs"
        } else {
            "/var/logs"
        };
        assert_eq!(
            resolve_logs_root(Path::new("/etc/app/embed-log.yml"), abs),
            PathBuf::from(abs)
        );
    }

    #[test]
    fn bare_filename_config_resolves_relative_to_cwd() {
        // parent() of a bare filename is Some(""), so the join yields "logs".
        assert_eq!(
            resolve_logs_root(Path::new("embed-log.yml"), "logs"),
            PathBuf::from("logs")
        );
    }
}
