use anyhow::{bail, Context, Result};
use std::{fs, path::Path, path::PathBuf, process::Command};

pub(crate) fn repository_root(project: &Path) -> Result<PathBuf> {
    let output =
        Command::new("git").arg("-C").arg(project).args(["rev-parse", "--show-toplevel"]).output()?;
    if !output.status.success() {
        bail!("Project is outside a Git worktree");
    }
    let path = String::from_utf8(output.stdout)?;
    Ok(fs::canonicalize(path.trim_end_matches(['\r', '\n']))?)
}

pub(crate) fn worktree_project_root(project: &Path, worktree: &Path) -> Result<PathBuf> {
    let project = fs::canonicalize(project)?;
    let repository = repository_root(&project)?;
    let subdirectory = project.strip_prefix(&repository)?;
    let worktree = fs::canonicalize(worktree).context("This thread's worktree is missing")?;
    let root = fs::canonicalize(worktree.join(subdirectory))
        .context("The project directory is missing from this thread's worktree")?;
    if !root.is_dir() || !root.starts_with(worktree) {
        bail!("Invalid project directory in this thread's worktree");
    }
    Ok(root)
}
