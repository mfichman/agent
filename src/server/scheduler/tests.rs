use super::*;
use crate::workspace::worktree_project_root;

#[test]
fn worktrees_keep_the_project_subdirectory_and_survive_reused_thread_ids() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let repository = fixture.path().join("repo");
    let project = repository.join("projects").join("nested project");
    fs::create_dir_all(&project)?;
    assert!(create_worktree(&project, 1).is_none(), "not a git repository yet");
    let run = |args: &[&str]| {
        let output = Command::new("git").arg("-C").arg(&repository).args(args).output()?;
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        Ok::<(), anyhow::Error>(())
    };
    run(&["init"])?;
    run(&["config", "user.email", "test@example.com"])?;
    run(&["config", "user.name", "Test"])?;
    fs::write(repository.join("root.txt"), "root")?;
    fs::write(project.join("file.txt"), "hello")?;
    run(&["add", "."])?;
    run(&["commit", "-m", "initial"])?;
    let worktree = create_worktree(&project, 9).expect("worktree created in a git repo");
    assert_eq!(
        worktree.parent(),
        Some(fs::canonicalize(fixture.path())?.join("repo.agent-worktrees").as_path())
    );
    let root = worktree_project_root(&project, &worktree)?;
    assert!(root.join("file.txt").is_file());
    assert!(!root.join("root.txt").exists());
    fs::write(root.join("file.txt"), "uncommitted work")?;
    let replacement = create_worktree(&project, 9).expect("fresh worktree for a reused ID");
    assert_ne!(replacement, worktree);
    assert_eq!(fs::read_to_string(root.join("file.txt"))?, "uncommitted work");
    assert_eq!(fs::read_to_string(worktree_project_root(&project, &replacement)?.join("file.txt"))?, "hello");
    Ok(())
}
