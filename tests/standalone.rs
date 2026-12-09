#![cfg(all(feature = "host", feature = "ui"))]

use agent::{
    client::Agent,
    protocol::{Request, Response},
    server::Config,
    wire::{Identity, RemoteAgent},
};
use anyhow::{Context, Result};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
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

fn http(address: SocketAddr, request: &str) -> Result<String> {
    let mut socket = TcpStream::connect(address)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(socket, "{request}\r\nHost: {address}\r\nConnection: close\r\n\r\n")?;
    let mut response = String::new();
    socket.read_to_string(&mut response)?;
    Ok(response)
}

#[test]
fn copied_executable_serves_embedded_ui_pairs_and_revokes_without_sidecars() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let executable = cwd.path().join(format!("agent{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_agent"), &executable)?;
    let run = |args: &[&str]| Command::new(&executable).current_dir(cwd.path()).args(args).output();
    let initialized = run(&["init", "data"])?;
    assert!(initialized.status.success());
    let data = cwd.path().join("data");
    let mut config = Config::load(&data)?;
    config.listen = "127.0.0.1:0".into();
    std::fs::write(data.join("config.toml"), toml::to_string_pretty(&config)?)?;
    let mut command = Command::new(&executable);
    command.current_dir(cwd.path()).args(["serve", "data"]).stdout(Stdio::piped());
    for model in &config.models {
        if !model.key_env.is_empty() {
            command.env_remove(&model.key_env);
        }
    }
    let mut daemon = Daemon(command.spawn()?);
    let stdout = daemon.0.stdout.take().context("Missing daemon stdout")?;
    let (listening, addresses) = mpsc::channel();
    let reader = std::thread::spawn(move || -> Result<()> {
        for line in BufReader::new(stdout).lines() {
            if let Some((address, _)) = line?.strip_prefix("Listening on ").and_then(|s| s.split_once(' ')) {
                listening.send(address.parse::<SocketAddr>()?)?;
            }
        }
        Ok(())
    });
    let address = addresses.recv_timeout(Duration::from_secs(10))?;
    let page = http(address, "GET / HTTP/1.1")?;
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(page.contains("Opening Agent"));
    let wasm = page
        .split(['\'', '"'])
        .find(|part| part.starts_with("/agent-web-") && part.ends_with(".wasm"))
        .context("Missing embedded WASM reference")?;
    let asset = http(address, &format!("HEAD {wasm} HTTP/1.1"))?;
    assert!(asset.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(asset.contains("Content-Type: application/wasm\r\n"));
    for (path, mime) in [
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/service-worker.js", "text/javascript; charset=utf-8"),
        ("/icon-192.png", "image/png"),
        ("/icon.png", "image/png"),
    ] {
        let asset = http(address, &format!("HEAD {path} HTTP/1.1"))?;
        assert!(asset.starts_with("HTTP/1.1 200 OK\r\n"), "{path}");
        assert!(asset.contains(&format!("Content-Type: {mime}\r\n")));
    }
    let endpoint = format!("ws://{address}/rpc");
    let paired = run(&["pair", "data", "phone", &endpoint])?;
    assert!(paired.status.success(), "{}", String::from_utf8_lossy(&paired.stderr));
    let stdout = String::from_utf8(paired.stdout)?;
    let link = stdout.lines().find(|line| line.contains("/#pair=")).context("Missing QR link")?;
    let mut agent = RemoteAgent::new(Identity::parse(link)?)?;
    assert!(matches!(agent.call(&Request::List)?, Response::Overview(_)));
    assert!(run(&["revoke", "data", "phone"])?.status.success());
    assert!(agent.call(&Request::List).is_err());
    assert!(!cwd.path().join("web").exists());
    assert!(!cwd.path().join("target").exists());
    assert!(!cwd.path().join("client.toml").exists());
    let help = run(&["help"])?;
    assert!(String::from_utf8(help.stdout)?.contains("agent [ui [DATA]]"));
    drop(daemon);
    reader.join().expect("Reading daemon output panicked")?;
    Ok(())
}
