#![cfg(all(feature = "host", feature = "ui"))]
mod common;
use agent::{
    model::PROVIDERS,
    protocol::{Request, Response},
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

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn copied_executable_serves_embedded_ui_pairs_and_revokes_without_sidecars() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let executable = cwd.path().join(format!("agent{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_agent"), &executable)?;
    let run = |args: &[&str]| Command::new(&executable).current_dir(cwd.path()).args(args).output();
    assert!(run(&["init", "data"])?.status.success());
    let data = cwd.path().join("data");
    let tls = common::certify(&data, &["127.0.0.1:0".parse()?])?;
    let mut command = Command::new(&executable);
    command.current_dir(cwd.path()).args(["serve", "data"]).stdout(Stdio::piped());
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
    let address = addresses.recv_timeout(Duration::from_secs(10))?;
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .use_preconfigured_tls((*tls).clone())
        .timeout(Duration::from_secs(5))
        .build()?;
    let get = |path: &str| http.get(format!("https://{address}{path}")).send();
    let page = get("/")?.text()?;
    assert!(page.contains("Opening Agent"));
    let script = include_str!("../web/index.html")
        .split_once("<script>")
        .and_then(|(_, tail)| tail.split_once("</script>"))
        .context("Missing workbench startup script")?
        .0;
    assert!(
        page.replace("\r\n", "\n").contains(&script.replace("\r\n", "\n")),
        "Embedded browser HTML is stale. Rebuild the browser bundle first."
    );
    let wasm = page
        .split(['\'', '"'])
        .find(|part| part.starts_with("/agent-web-") && part.ends_with(".wasm"))
        .context("Missing embedded WASM reference")?;
    for (path, mime) in [
        (wasm, "application/wasm"),
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/service-worker.js", "text/javascript; charset=utf-8"),
        ("/icon-192.png", "image/png"),
        ("/icon.png", "image/png"),
    ] {
        let asset = get(path)?;
        assert_eq!(asset.status(), 200, "{path}");
        assert_eq!(asset.headers()["content-type"], mime);
    }
    let paired = run(&["pair", "data", "phone"])?;
    assert!(paired.status.success(), "{}", String::from_utf8_lossy(&paired.stderr));
    let stdout = String::from_utf8(paired.stdout)?;
    let link = stdout.lines().find(|line| line.contains("/#pair=")).context("Missing QR link")?;
    let mut agent = RemoteAgent::new(Identity::parse(link)?)?.trusting(tls.clone()).connect_at(address);
    assert!(matches!(agent.call(&Request::List)?, Response::Overview(_)));
    assert!(run(&["revoke", "data", "phone"])?.status.success());
    assert!(agent.call(&Request::List).is_err());
    assert!(!cwd.path().join("web").exists());
    assert!(!cwd.path().join("target").exists());
    assert!(!cwd.path().join("client.toml").exists());
    let help = run(&["help"])?;
    assert!(String::from_utf8(help.stdout)?.contains("agent [ui [DATA]]"));
    drop(daemon);
    reader.join().expect("Reading daemon output panicked");
    Ok(())
}
