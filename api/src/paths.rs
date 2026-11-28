//! Path helpers that mirror Node's `path.resolve` / `dirname` and `findRepoRoot.ts`.

use std::path::{Component, Path, PathBuf};

const MARKERS: [&str; 3] = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock"];

/// `path.resolve(base, target)`: purely lexical, never touches the file system.
pub fn resolve(base: &Path, target: &str) -> PathBuf {
    if target.starts_with('/') {
        normalize(Path::new(target))
    } else {
        normalize(&base.join(target))
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(_) => {}
                None => out.push(".."),
            },
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// `path.dirname`.
pub fn dirname(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => PathBuf::from("."),
        Some(parent) => parent.to_path_buf(),
        None => path.to_path_buf(),
    }
}

/// Walks up from `start` (at most 12 levels) looking for a lockfile that marks the workspace.
pub fn find_repo_root_from(start: &Path) -> Option<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut dir = resolve(&cwd, &start.to_string_lossy());
    if dir.exists() && !dir.is_dir() {
        dir = dirname(&dir);
    }
    for _ in 0..12 {
        if MARKERS.iter().any(|marker| dir.join(marker).exists()) {
            return Some(dir);
        }
        let parent = dirname(&dir);
        if parent == dir {
            break;
        }
        dir = parent;
    }
    None
}

/// The repository root used to resolve `.env` and relative data paths: the nearest ancestor of
/// the executable holding a lockfile, else the working directory.
pub fn find_repo_root() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| find_repo_root_from(&exe))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_matches_node() {
        let base = Path::new("/srv/app");
        assert_eq!(
            resolve(base, "./data/x.db"),
            Path::new("/srv/app/data/x.db")
        );
        assert_eq!(resolve(base, "/data/x.db"), Path::new("/data/x.db"));
        assert_eq!(resolve(base, "../x"), Path::new("/srv/x"));
        assert_eq!(resolve(base, "a//b/./c/"), Path::new("/srv/app/a/b/c"));
        assert_eq!(resolve(base, "/../.."), Path::new("/"));
        assert_eq!(resolve(base, "/a/b/../../.."), Path::new("/"));
    }

    #[test]
    fn dirname_matches_node() {
        assert_eq!(dirname(Path::new("/data/expenses.db")), Path::new("/data"));
        assert_eq!(dirname(Path::new("/expenses.db")), Path::new("/"));
        assert_eq!(dirname(Path::new("/")), Path::new("/"));
        assert_eq!(dirname(Path::new("expenses.db")), Path::new("."));
    }

    #[test]
    fn finds_the_lockfile_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.path().join("package-lock.json"), "{}").unwrap();
        let exe = nested.join("expenses-api");
        std::fs::write(&exe, "").unwrap();
        assert_eq!(find_repo_root_from(&exe).as_deref(), Some(dir.path()));
        assert_eq!(find_repo_root_from(&nested).as_deref(), Some(dir.path()));
    }

    #[test]
    fn stops_without_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_repo_root_from(&dir.path().join("missing")), None);
    }
}
