//! Your Own AI: a conversation can work in a copy of the project, a linked worktree the app made for it.
//! To the person it is still the project: what they allowed there holds in the copy, and what they allow
//! in the copy is allowed in the project. The app names the project when it starts the helper in a copy.
//! Any other worktree keeps a list of its own.

use std::path::{Path, PathBuf};

/// The project a session's folder is a copy of, set by the app.
const COPY_OF: &str = "YOUR_OWN_AI_BUILD_COPY_OF";

/// The folder whose permissions count in `root`: `root` itself, unless it is a copy of the named project.
pub(super) fn scope_of(root: PathBuf) -> PathBuf {
    match std::env::var_os(COPY_OF) {
        Some(project) => scope_in(root, Path::new(&project)),
        None => root,
    }
}

fn scope_in(root: PathBuf, project: &Path) -> PathBuf {
    project_root(&root, project).unwrap_or(root)
}

/// The project's root, spelled the way a session in the project spells it, when `root` is a worktree of it.
fn project_root(root: &Path, project: &Path) -> Option<PathBuf> {
    let copy = git2::Repository::open(root).ok()?;
    if !copy.is_worktree() {
        return None;
    }
    let of = xai_grok_agent::repo::RepoDirChain::resolve(project).git_root?;
    let whole = git2::Repository::open(&of).ok()?;
    let same = dunce::canonicalize(copy.commondir()).ok()?
        == dunce::canonicalize(whole.commondir()).ok()?;
    same.then(|| of.components().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(at: &Path) -> git2::Repository {
        let repo = git2::Repository::init(at).unwrap();
        {
            let tree = repo
                .find_tree(repo.index().unwrap().write_tree().unwrap())
                .unwrap();
            let sig = git2::Signature::now("t", "t@example.com").unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        repo
    }

    #[test]
    fn a_copy_of_the_project_counts_as_the_project_and_nothing_else_does() {
        let tmp = tempfile::tempdir().unwrap();
        let top = dunce::canonicalize(tmp.path()).unwrap();
        let (project, other, copy) = (top.join("project"), top.join("other"), top.join("copy"));
        let whole = repo(&project);
        repo(&other);
        whole.worktree("copy", &copy, None).unwrap();
        let inside = project.join("app");
        std::fs::create_dir_all(&inside).unwrap();

        assert_eq!(scope_in(copy.clone(), &project), project);
        // The project may be a folder inside the repository.
        assert_eq!(scope_in(copy.clone(), &inside), project);
        // The project itself, another repository, and a copy of something else keep their own.
        assert_eq!(scope_in(project.clone(), &project), project);
        assert_eq!(scope_in(other.clone(), &project), other);
        assert_eq!(scope_in(copy.clone(), &other), copy);
        assert_eq!(scope_in(copy.clone(), &top.join("gone")), copy);
    }
}
