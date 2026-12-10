use super::project_name_and_path;

#[test]
fn folder_defaults_work_for_windows_and_unix_paths() {
    for (folder, name, path) in [
        (r"D:\Code\agent\", "agent", r"D:\Code\agent"),
        ("/home/user/my project/", "my project", "/home/user/my project"),
        (r"D:\", "D:", r"D:\"),
        ("/", "/", "/"),
    ] {
        assert_eq!(project_name_and_path("", folder), (name, path));
        assert_eq!(project_name_and_path("Custom name", folder), ("Custom name", path));
    }
}
