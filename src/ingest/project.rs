//! A session's project: the name of the git repository its folder is in.

use std::collections::HashMap;
use std::path::Path;

#[derive(Default)]
pub struct Resolver {
    cache: HashMap<String, Option<String>>,
}

impl Resolver {
    /// The repository's folder name. A worktree counts as its main repository,
    /// so `.claude-worktrees/app-fix` resolves to `app`. None outside a repo.
    pub fn resolve(&mut self, cwd: &str) -> Option<String> {
        if let Some(hit) = self.cache.get(cwd) {
            return hit.clone();
        }
        let found = repo_name(Path::new(cwd));
        self.cache.insert(cwd.to_string(), found.clone());
        found
    }
}

fn repo_name(cwd: &Path) -> Option<String> {
    for dir in cwd.ancestors() {
        let git = dir.join(".git");
        if git.is_dir() {
            return name(dir);
        }
        if git.is_file() {
            // A worktree's `.git` file reads `gitdir: <main>/.git/worktrees/<name>`.
            let text = std::fs::read_to_string(&git).ok()?;
            let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
            return match gitdir.split_once("/.git/") {
                Some((main, _)) => name(Path::new(main)),
                None => name(dir),
            };
        }
    }
    None
}

fn name(dir: &Path) -> Option<String> {
    dir.file_name().map(|n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_resolves_to_its_main_repo() {
        let root = std::env::temp_dir().join(format!("agent-tui-proj-{}", std::process::id()));
        let main = root.join("app");
        let wt = root.join("wt/app-fix/src");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            root.join("wt/app-fix/.git"),
            format!("gitdir: {}/.git/worktrees/app-fix\n", main.display()),
        )
        .unwrap();
        let mut r = Resolver::default();
        assert_eq!(r.resolve(main.join("sub").to_str().unwrap()).as_deref(), Some("app"));
        assert_eq!(r.resolve(wt.to_str().unwrap()).as_deref(), Some("app"));
        assert_eq!(r.resolve(root.to_str().unwrap()), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
