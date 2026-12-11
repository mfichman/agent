use super::*;
use crate::protocol::{Project, ToolCall};

fn tool_batch(names: &[&str]) -> Message {
    let mut message = Message::text(Role::Assistant, "");
    message.calls = names
        .iter()
        .map(|name| ToolCall { id: (*name).into(), name: (*name).into(), arguments: Default::default() })
        .collect();
    message
}

#[test]
fn tool_runs_fold_per_turn_only_after_it_ends() {
    let messages = [
        Message::text(Role::User, "Inspect the project"),
        tool_batch(&["list_files", "search"]),
        Message::text(Role::Tool, "Search results"),
        Message::text(Role::Assistant, "I'll read the UI code next."),
        tool_batch(&["read_file"]),
        Message::text(Role::Assistant, "Here's what I found."),
        Message::text(Role::User, "Thanks"),
        Message::text(Role::Assistant, "You're welcome."),
        Message::text(Role::User, "Make the change"),
        tool_batch(&["edit_file"]),
        Message::text(Role::Thread, "An update from another chat"),
        tool_batch(&["run"]),
    ];
    assert_eq!(completed_tool_groups(&messages, true).collect::<Vec<_>>(), [(1, 3)]);
    assert_eq!(completed_tool_groups(&messages, false).collect::<Vec<_>>(), [(1, 3), (9, 2)]);
}

#[test]
fn completed_background_runs_stay_unread_until_their_transcript_is_shown() {
    let mut activity = ThreadActivity::default();
    let mut threads = [
        Thread { id: 1, project: 1, state: ThreadState::Running, ..Thread::default() },
        Thread { id: 2, project: 2, state: ThreadState::Idle, ..Thread::default() },
    ];
    activity.refresh(&threads);
    assert_eq!(activity.dot(1), Some(ThreadDot::Working));
    assert_eq!(activity.dot(2), None);

    threads[0].state = ThreadState::Idle;
    activity.refresh(&threads);
    activity.observe(2, false, true); // Looking at a different transcript.
    activity.observe(1, false, false); // Refreshing while Settings or another window is in front.
    activity.refresh(&threads);
    assert_eq!(activity.dot(1), Some(ThreadDot::Unread));
    activity.observe(1, false, true);
    activity.refresh(&threads);
    assert_eq!(activity.dot(1), None);

    // A send acknowledged before a refresh can still produce an unread completion.
    activity.observe(1, true, false);
    activity.refresh(&threads);
    assert_eq!(activity.dot(1), Some(ThreadDot::Unread));
    threads[0].state = ThreadState::Running;
    activity.refresh(&threads);
    assert_eq!(activity.dot(1), Some(ThreadDot::Working));
    activity.observe(1, false, true); // The final transcript is already in view.
    assert_eq!(activity.dot(1), None);
    activity.refresh(&threads);
    activity.refresh(&threads[1..]);
    assert_eq!(activity.dot(1), None);
}

#[test]
fn project_tabs_restore_their_own_chat_and_handle_removal() {
    let mut overview = Overview {
        projects: (1..=3)
            .map(|id| Project { id, name: format!("Project {id}"), path: String::new() })
            .collect(),
        threads: [(30, 2), (20, 1), (10, 1)]
            .map(|(id, project)| Thread { id, project, ..Thread::default() })
            .to_vec(),
        ..Overview::default()
    };
    assert_eq!(active_project(&overview, None), Some(2));
    assert_eq!(active_project(&overview, Some(3)), Some(3));
    assert_eq!(project_chat(&overview, 3, None), None);
    assert_eq!(project_chat(&overview, 1, None), Some(20));
    assert_eq!(project_chat(&overview, 1, Some(10)), Some(10));
    assert_eq!(project_chat(&overview, 1, Some(30)), Some(20));

    overview.projects.retain(|p| p.id != 2);
    overview.threads.retain(|t| t.project != 2 && t.id != 10);
    assert_eq!(active_project(&overview, Some(2)), Some(1));
    assert_eq!(project_chat(&overview, 1, Some(10)), Some(20));
    assert_eq!(active_project(&Overview::default(), Some(1)), None);
}

#[test]
fn token_counts_are_grouped_by_thousands() {
    assert_eq!(grouped(0), "0");
    assert_eq!(grouped(999), "999");
    assert_eq!(grouped(1_234_567), "1,234,567");
}

#[test]
fn version_stamp_prefers_the_daemon_build_and_falls_back_to_this_client() {
    let mut overview = Overview {
        app_version: "9.9.9".into(),
        commit_sha: "abc123".into(),
        ..Overview::default()
    };
    assert_eq!(version_stamp(&overview), "Version 9.9.9 · commit abc123");

    overview.app_version.clear();
    overview.commit_sha.clear();
    let client_stamp = if crate::COMMIT_SHA == "unknown" {
        format!("Version {}", crate::APP_VERSION)
    } else {
        format!("Version {} · commit {}", crate::APP_VERSION, crate::COMMIT_SHA)
    };
    assert_eq!(version_stamp(&overview), client_stamp);

    overview.commit_sha = "unknown".into();
    assert_eq!(version_stamp(&overview), format!("Version {}", crate::APP_VERSION));
}

#[test]
fn labels_and_cost_format_the_composer_strings() {
    assert_eq!(effort_label(Effort::Low), "Low thinking");
    assert_eq!(effort_label(Effort::Medium), "Medium thinking");
    assert_eq!(effort_label(Effort::Max), "Max thinking");
    assert_eq!(effort_label(Effort::default()), "High thinking");
    assert_eq!(cost(0, 0), "$0.0000");
    assert_eq!(cost(1_500_000, 0), "$0.0015");
    assert_eq!(cost(1_500_000, 2), "$0.0015 + unknown");
}
