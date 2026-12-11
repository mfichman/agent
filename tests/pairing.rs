#![cfg(feature = "host")]
mod common;
use agent::{
    model::PROVIDERS,
    protocol::{Request, Response, ServerEvent},
    server::Config,
    session::Agent,
    wire::{Identity, RemoteAgent},
};
use anyhow::{Context, Result};
use std::{
    io::{BufRead, BufReader},
    net::SocketAddr,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

#[test]
fn pairing_links_use_the_configured_url_and_profiles_need_output() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let data = cwd.path().join("data");
    common::init(&data, &["127.0.0.1:0".parse()?])?;
    let mut config = Config::load(&data)?;
    config.url = "wss://vpn.example.net:8443/rpc".into();
    std::fs::write(data.join("config.toml"), toml::to_string(&config)?)?;
    let pair = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agent")).current_dir(cwd.path()).arg("pair").args(args).output()
    };
    for name in ["browser", "browser-2"] {
        let output = pair(&[])?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8(output.stdout)?;
        assert_eq!(stdout.lines().next(), Some(format!("Paired device: {name}").as_str()));
        assert!(stdout.lines().any(|line| line.starts_with("\x1b[30;107m")), "Missing QR graphic");
        let link = stdout
            .lines()
            .find(|line| line.starts_with("https://vpn.example.net:8443/#pair="))
            .context("Missing pairing link")?;
        assert_eq!(Identity::parse(link)?.address, config.url);
    }
    let duplicate = pair(&["data", "browser"])?;
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already paired"));
    assert_eq!(std::fs::read_dir(cwd.path())?.count(), 1, "Link-only pairing should not write profiles");

    let output = pair(&["--output", "client.toml"])?;
    let stdout = String::from_utf8(output.stdout)?;
    assert_eq!(stdout.lines().next(), Some("Paired device: desktop"));
    assert!(!stdout.contains("#pair="));
    assert_eq!(Identity::load(&cwd.path().join("client.toml"))?.address, config.url);
    Ok(())
}

#[test]
fn daemon_serves_the_app_and_paired_rpc_over_tls_on_every_listener() -> Result<()> {
    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let data = tempfile::tempdir()?;
    let any: SocketAddr = "127.0.0.1:0".parse()?;
    let tls = common::init(data.path(), &[any, any])?;
    common::pair(data.path(), "native", &tls)?;
    common::pair(data.path(), "other", &tls)?;
    // The native device's ID with another device's key.
    let profile = |name: &str| std::fs::read_to_string(data.path().join(format!("{name}.toml")));
    let other_key =
        profile("other")?.lines().find(|line| line.starts_with("key")).context("No key")?.to_owned();
    let forged: String = profile("native")?
        .lines()
        .map(|line| if line.starts_with("key") { other_key.clone() } else { line.to_owned() } + "\n")
        .collect();
    // A development bundle directory replaces the embedded one.
    std::fs::create_dir(data.path().join("web"))?;
    std::fs::write(data.path().join("web/index.html"), "<title>Dev bundle</title>")?;
    let mut config = Config::load(data.path())?;
    config.web_dist = Some("web".into());
    std::fs::write(data.path().join("config.toml"), toml::to_string(&config)?)?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent"));
    command.arg("serve").arg(data.path()).stdout(Stdio::piped());
    for provider in PROVIDERS {
        command.env_remove(provider.key_env);
    }
    let mut daemon = Daemon(command.spawn()?);
    let stdout = daemon.0.stdout.take().context("Missing daemon stdout")?;
    let (listening, addresses) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(std::result::Result::ok) {
            if let Some(address) = line.strip_prefix("Listening on https://").and_then(|s| s.split_once('/'))
            {
                let _ = listening.send(address.0.parse::<SocketAddr>().unwrap());
            }
        }
    });
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .use_preconfigured_tls((*tls).clone())
        .timeout(Duration::from_secs(5))
        .build()?;
    let primary = addresses.recv_timeout(Duration::from_secs(10))?;
    let extra = addresses.recv_timeout(Duration::from_secs(10))?;
    let daemon_file = if cfg!(windows) { "supervisor.exe" } else { "daemon" };
    let daemon_exe = data.path().join(".supervisor").join(daemon_file);
    assert!(daemon_exe.is_file());
    // Preserve the endpoint across restart so the original stream must reconnect to it.
    config.listen = vec![primary, extra];
    std::fs::write(data.path().join("config.toml"), toml::to_string(&config)?)?;
    let run =
        |command: &str| Command::new(env!("CARGO_BIN_EXE_agent")).arg(command).arg(data.path()).output();
    let duplicate = run("serve")?;
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already running"));
    assert_ne!(primary, extra);
    for address in [primary, extra] {
        let page = http.get(format!("https://{address}/")).send()?;
        assert_eq!(page.status(), 200);
        assert_eq!(page.headers()["content-type"], "text/html; charset=utf-8");
        assert_eq!(page.text()?, "<title>Dev bundle</title>");
        let head = http.head(format!("https://{address}/")).send()?;
        assert_eq!(head.headers()["content-length"], "25");
        assert_eq!(http.get(format!("https://{address}/..%2fconfig.toml")).send()?.status(), 404);
        assert_eq!(http.get(format!("https://{address}/config.toml")).send()?.status(), 404);
        assert_eq!(http.get(format!("https://{address}/rpc")).send()?.status(), 426);
        assert!(http.get(format!("http://{address}/")).send().is_err(), "Plain HTTP must fail");
        let profile = Identity::load(&data.path().join("native.toml"))?;
        let mut client = RemoteAgent::new(profile)?.trusting(tls.clone()).connect_at(address);
        assert!(matches!(client.call(&Request::List)?, Response::Overview(_)));
        let mut forged =
            RemoteAgent::new(Identity::parse(&forged)?)?.trusting(tls.clone()).connect_at(address);
        assert!(forged.call(&Request::List).is_err(), "A wrong key must be refused");
    }
    let profile = Identity::load(&data.path().join("native.toml"))?;
    let mut client = RemoteAgent::new(profile.clone())?.trusting(tls.clone()).connect_at(primary);
    let mut events = client.subscribe("test", &[])?;
    assert!(matches!(events.next_event(), Some(ServerEvent::Snapshot(_))));

    let candidate = data.path().join(format!("updated-agent{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_agent"), &candidate)?;
    let restart = Command::new(&candidate).arg("restart").arg(data.path()).arg("daemon").output()?;
    assert!(restart.status.success(), "{}", String::from_utf8_lossy(&restart.stderr));
    assert_eq!(addresses.recv_timeout(Duration::from_secs(10))?, primary);
    assert_eq!(addresses.recv_timeout(Duration::from_secs(10))?, extra);
    assert_eq!(std::fs::read(&daemon_exe)?, std::fs::read(&candidate)?);
    let (send, received) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(events.next_event());
        let _ = send.send(events.next_event());
    });
    assert!(matches!(received.recv_timeout(Duration::from_secs(10))?, Some(ServerEvent::Snapshot(_))));
    assert!(matches!(received.recv_timeout(Duration::from_secs(10))?, Some(ServerEvent::Changed)));
    assert!(matches!(client.call(&Request::List)?, Response::Overview(_)));

    let stop = run("stop")?;
    assert!(stop.status.success(), "{}", String::from_utf8_lossy(&stop.stderr));
    assert!(daemon.0.wait()?.success());
    assert!(http.get(format!("https://{primary}/")).send().is_err());
    reader.join().expect("Reading daemon output panicked");
    Ok(())
}
