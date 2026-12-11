use super::*;
use crate::model::Model;
use crate::CancelToken;
use std::path::Path;
use std::sync::Arc;

#[test]
fn native_ui_keeps_its_key_in_the_daemon_store_and_rekeys_after_revocation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    init(dir.path())?;
    let address = "wss://agent.example:8443/rpc";
    let first = local_identity(dir.path(), address)?;
    assert_eq!(first.key, local_identity(dir.path(), address)?.key);
    let second = local_window_identity(dir.path(), address, 2)?;
    assert_ne!(first.device, second.device);
    assert_eq!(second.key, local_window_identity(dir.path(), address, 2)?.key);
    assert!(!dir.path().join("client.toml").exists());
    assert!(Store::open(dir.path())?.revoke_device("local-desktop")?);
    assert_ne!(first.key, local_identity(dir.path(), address)?.key);
    Ok(())
}

#[test]
fn folder_listings_show_only_subfolders_sorted_and_end_with_a_separator() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for folder in ["beta", "Alpha", ".hidden"] {
        fs::create_dir(dir.path().join(folder))?;
    }
    fs::write(dir.path().join("notes.txt"), "not a folder")?;
    let listing = list_directory(dir.path().to_str().unwrap())?;
    assert_eq!(listing.folders, [".hidden", "Alpha", "beta"]);
    assert!(listing.path.ends_with(&listing.separator));
    assert!(list_directory(&format!("{}missing", listing.path)).is_err());
    assert!(!list_directory("")?.path.is_empty(), "a blank path lists the home folder");
    Ok(())
}

/// Caches a discovered model for each of these providers, and a key for the first.
fn cache_models(dir: &Path, providers: &[&str]) -> Result<()> {
    let store = Store::open(dir)?;
    let models: Vec<_> = providers
        .iter()
        .map(|provider| Model {
            name: format!("{provider}/test"),
            label: format!("{provider} test"),
            provider: provider.to_string(),
            model: "test".into(),
            rates: None,
            long_context: None,
            max_output_tokens: None,
            context_tokens: None,
            endpoint: None,
        })
        .collect();
    store.cache_model_bodies(
        &models.iter().map(serde_json::to_string).collect::<serde_json::Result<Vec<_>>>()?,
    )?;
    let key = PROVIDERS.iter().find(|p| p.id == providers[0]).unwrap().key_env;
    store.set_api_key(key, "test")?;
    Ok(())
}

#[test]
fn chats_offer_cached_models_whose_provider_has_a_key() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    init(dir.path())?;
    cache_models(dir.path(), &["mistral", "zai"])?;
    std::env::remove_var("ZAI_API_KEY");
    let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
    let Response::Overview(overview) = server.handle(Request::List)? else { bail!("Expected overview") };
    assert_eq!(overview.models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["mistral/test"]);
    assert!(overview.providers.iter().any(|p| p.name == "Mistral" && p.source == ProviderSource::Saved));
    assert_eq!(overview.app_version, crate::APP_VERSION);
    assert_eq!(overview.commit_sha, crate::COMMIT_SHA);
    assert!(server.handle(Request::SetKey { key_env: "NOT_A_PROVIDER".into(), key: "x".into() }).is_err());

    let mut store = Store::open(dir.path())?;
    store.create_project("test", project.path().to_str().unwrap())?;
    let id = store.create_thread(1, "task", "mistral/test")?;
    store.append(id, &Message::text(Role::User, "Keep this history"))?;
    assert!(server.handle(Request::SetModel { thread: id, model: "missing".into() }).is_err());
    assert!(server.handle(Request::SetModel { thread: id, model: "zai/test".into() }).is_err());
    let Response::Thread(view) =
        server.handle(Request::SetModel { thread: id, model: "mistral/test".into() })?
    else {
        bail!("Expected thread");
    };
    assert_eq!(view.messages[0].text, "Keep this history");
    let Response::Thread(view) = server.handle(Request::SetEffort { thread: id, effort: Effort::Low })?
    else {
        bail!("Expected thread");
    };
    assert_eq!(view.thread.effort, Effort::Low);
    assert_eq!(store.thread(store.create_thread(1, "new", "mistral/test")?)?.effort, Effort::default());
    for effort in ["extreme", "xhigh", ""] {
        assert!(Effort::parse(effort).is_none());
    }
    store.start(id, "Work")?;
    assert!(server.handle(Request::SetModel { thread: id, model: "mistral/test".into() }).is_err());
    assert!(server.handle(Request::SetEffort { thread: id, effort: Effort::High }).is_err());
    store.finish(id, None)?;
    store.record_usage(
        id,
        "mistral/test",
        &Usage { input: 10, output: 5, unpriced_calls: 1, ..Usage::default() },
        &serde_json::Value::Null,
    )?;
    assert_eq!(store.thread(id)?.unpriced_calls, 1);
    assert_eq!(store.view(id)?.usage.unpriced_calls, 1);
    Ok(())
}

#[test]
fn spawning_respects_cancellation_and_capacity_without_leaving_partial_threads() -> Result<()> {
    let dir = tempfile::tempdir()?;
    init(dir.path())?;
    let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
    let mut store = Store::open(dir.path())?;
    store.create_project("test", dir.path().to_str().unwrap())?;
    let parent = store.create_thread(1, "parent", "fake")?;
    store.start(parent, "Start another thread")?;
    lock(&server.scheduler.runs).insert(parent, Arc::new(CancelToken::new()));

    assert!(server.scheduler.spawn_thread(parent, "  ", None).is_err());
    assert!(server.scheduler.spawn_thread(parent, &"x".repeat(257), None).is_err());
    assert!(server.scheduler.spawn_thread(parent, "worker", Some("  ")).is_err());
    assert!(server.scheduler.spawn_thread(parent, "worker", Some(&"x".repeat(16385))).is_err());
    assert_eq!(store.threads()?.len(), 1);
    for _ in 0..7 {
        let id = store.create_thread(1, "other", "fake")?;
        lock(&server.scheduler.runs).insert(id, Arc::new(CancelToken::new()));
    }
    let error = server.scheduler.spawn_thread(parent, "worker", Some("Do work")).unwrap_err();
    assert_eq!(error.to_string(), "At most eight runs may execute at once");
    assert_eq!(store.threads()?.len(), 8);
    let (idle, _) = server.scheduler.spawn_thread(parent, "idle", None)?;
    assert_eq!(store.thread(idle)?.state, ThreadState::Idle);
    server.handle(Request::Cancel { thread: parent })?;
    assert_eq!(
        server.scheduler.spawn_thread(parent, "cancelled", None).unwrap_err().to_string(),
        "Parent run cancelled"
    );
    assert_eq!(store.threads()?.len(), 9);
    Ok(())
}

#[test]
fn restart_stops_running_threads_it_cannot_resume_without_starting_their_queue() -> Result<()> {
    let dir = tempfile::tempdir()?;
    init(dir.path())?;
    let mut store = Store::open(dir.path())?;
    store.create_project("test", dir.path().to_str().unwrap())?;
    let thread = store.create_thread(1, "task", "fake")?;
    store.start(thread, "Interrupted task")?;
    store.enqueue(thread, "Pending task")?;
    let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
    assert!(lock(&server.scheduler.runs).is_empty());
    let view = store.view(thread)?;
    assert_eq!(view.thread.state, ThreadState::Stopped);
    assert_eq!(view.messages.len(), 2);
    assert!(view.messages[1].text.contains("Daemon restarted"));
    assert!(view.messages[1].text.contains("could not be resumed"));
    assert_eq!(view.queued.len(), 1);
    assert_eq!(view.queued[0].text, "Pending task");
    Ok(())
}
