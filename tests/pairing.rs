#![cfg(feature = "host")]

use agent::{
    client::Agent,
    protocol::{Request, Response},
    server::{self, Config, Server},
    wire::{Identity, RemoteAgent},
};
use anyhow::{Context, Result};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

fn http(address: SocketAddr, request: &str) -> Result<String> {
    let mut socket = TcpStream::connect(address)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(socket, "{request}\r\nHost: {address}\r\nConnection: close\r\n\r\n")?;
    let mut response = String::new();
    socket.read_to_string(&mut response)?;
    Ok(response)
}

#[test]
fn same_listener_serves_the_web_bundle_and_accepts_qr_paired_rpc() -> Result<()> {
    let working_dir = tempfile::tempdir()?;
    let data = working_dir.path().join("data");
    server::init(&data)?;
    let bundle = data.join("web");
    std::fs::create_dir(&bundle)?;
    std::fs::write(bundle.join("index.html"), "<title>Workbench</title>")?;
    std::fs::write(bundle.join("agent-web-deadbeef.js"), "// JS bundle")?;
    std::fs::write(bundle.join("agent-web-deadbeef_bg.wasm"), b"\0asm")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let endpoint = format!("ws://{address}/rpc");
    let mut config = Config::load(&data)?;
    config.web_dist = Some("web".into());
    config.listen = address.to_string();
    std::fs::write(data.join("config.toml"), toml::to_string_pretty(&config)?)?;
    let pair = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agent"))
            .current_dir(working_dir.path())
            .arg("pair")
            .args(args)
            .output()
    };
    let identities = ["browser", "browser-2"].map(|name| -> Result<Identity> {
        let output = pair(&[])?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8(output.stdout)?;
        assert_eq!(stdout.lines().next(), Some(format!("Paired device: {name}").as_str()));
        assert!(stdout.lines().any(|line| line.starts_with("\x1b[30;107m")), "Missing QR graphic");
        let prefix = format!("http://{address}/#pair=");
        let link = stdout.lines().find(|line| line.starts_with(&prefix)).context("Missing pairing link")?;
        let identity = Identity::parse(link)?;
        assert_eq!(identity.address, endpoint);
        Ok(identity)
    });
    let duplicate = pair(&["data", "browser", &endpoint, "--qr"])?;
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already paired"));
    assert_eq!(
        std::fs::read_dir(working_dir.path())?.count(),
        1,
        "QR-only pairing should not write profiles"
    );
    let daemon = Server::new(data, config)?;
    let worker = std::thread::spawn(move || -> Result<()> {
        for _ in 0..9 {
            daemon.connection(listener.accept()?.0)?;
        }
        Ok(())
    });

    let html = http(address, "GET / HTTP/1.1")?;
    assert!(html.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(html.contains("\r\nContent-Type: text/html; charset=utf-8\r\n"));
    assert!(html.ends_with("\r\n\r\n<title>Workbench</title>"));
    let js = http(address, "GET /agent-web-deadbeef.js?v=1 HTTP/1.1")?;
    assert!(js.contains("\r\nContent-Type: text/javascript; charset=utf-8\r\n"));
    assert!(js.ends_with("\r\n\r\n// JS bundle"));
    let wasm = http(address, "HEAD /agent-web-deadbeef_bg.wasm HTTP/1.1")?;
    assert!(wasm.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(wasm.contains("\r\nContent-Type: application/wasm\r\nContent-Length: 4\r\n"));
    assert!(wasm.ends_with("\r\n\r\n"));
    for path in ["/config.toml", "/agent-web-%2e%2e.js", "/agent-web-missing.js"] {
        assert!(http(address, &format!("GET {path} HTTP/1.1"))?.starts_with("HTTP/1.1 404 Not Found\r\n"));
    }
    assert!(http(address, "GET /rpc HTTP/1.1")?.starts_with("HTTP/1.1 426 Upgrade Required\r\n"));
    for identity in identities {
        assert!(matches!(RemoteAgent::new(identity?)?.call(&Request::List)?, Response::Overview(_)));
    }
    worker.join().expect("Connection worker panicked")?;
    Ok(())
}

#[test]
fn browser_pairing_uses_the_saved_url_unless_overridden() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let data = cwd.path().join("data");
    server::init(&data)?;
    let mut config = Config::load(&data)?;
    let saved_endpoint = "wss://vpn.example.net:8443/rpc";
    config.pair_ws_url = Some(saved_endpoint.into());
    std::fs::write(data.join("config.toml"), toml::to_string_pretty(&config)?)?;
    let pair = |args: &[&str]| -> Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_agent"))
            .current_dir(cwd.path())
            .arg("pair")
            .args(args)
            .output()?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        Ok(String::from_utf8(output.stdout)?)
    };
    let stdout = pair(&[])?;
    let link = stdout
        .lines()
        .find(|line| line.starts_with("https://vpn.example.net:8443/#pair="))
        .context("Missing configured VPN pairing link")?;
    assert_eq!(Identity::parse(link)?.address, saved_endpoint);

    let stdout = pair(&["--output", "client.toml"])?;
    assert_eq!(stdout.lines().next(), Some("Paired device: desktop"));
    assert!(!stdout.contains("#pair="));
    let profile = Identity::load(&cwd.path().join("client.toml"))?;
    assert_eq!(profile.address, "ws://127.0.0.1:7443/rpc");

    let endpoint = "wss://agent.example.net/rpc";
    let stdout = pair(&["data", "phone", endpoint])?;
    assert!(stdout.lines().any(|line| line.starts_with("https://agent.example.net/#pair=")));
    let page = "https://agent.example.net/app/";
    let stdout = pair(&["data", "phone-2", endpoint, "--qr", page])?;
    assert!(stdout.lines().any(|line| line.starts_with("https://agent.example.net/app/#pair=")));
    pair(&["data", "native", endpoint, "native.toml"])?;
    assert_eq!(Identity::load(&cwd.path().join("native.toml"))?.address, endpoint);
    Ok(())
}

#[test]
fn vpn_http_qr_requires_opt_in_and_an_explicit_private_listener() -> Result<()> {
    let cwd = tempfile::tempdir()?;
    let data = cwd.path().join("data");
    server::init(&data)?;
    let mut config = Config::load(&data)?;
    let endpoint = "ws://10.25.0.4:7443/rpc";
    config.pair_ws_url = Some(endpoint.into());
    config.listen_extra = vec!["10.25.0.4:7443".into()];
    let save = |config: &Config| -> Result<()> {
        std::fs::write(data.join("config.toml"), toml::to_string_pretty(config)?)?;
        Ok(())
    };
    let pair = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agent")).current_dir(cwd.path()).arg("pair").args(args).output()
    };
    let rejected = |args: &[&str], message: &str| -> Result<()> {
        let result = pair(args)?;
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(message));
        assert!(result.stdout.is_empty());
        Ok(())
    };

    save(&config)?;
    rejected(&[], "allow_vpn_http = true")?;
    config.allow_vpn_http = true;
    config.listen_extra = vec!["0.0.0.0:7443".into(), "10.25.0.4:7444".into()];
    save(&config)?;
    rejected(&[], "requires 10.25.0.4:7443 in listen or listen_extra")?;
    config.listen_extra.push("10.25.0.4:7443".into());
    save(&config)?;
    rejected(
        &["data", "phone", endpoint, "--qr", "http://10.25.0.4:7444/"],
        "same private IPv4 address and port",
    )?;
    rejected(&["data", "phone", "ws://agent.example:7443/rpc"], "requires loopback")?;

    let result = pair(&[])?;
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let stdout = String::from_utf8(result.stdout)?;
    assert_eq!(stdout.lines().next(), Some("Paired device: browser"));
    assert!(stdout.contains("VPN-only link"));
    assert!(stdout.contains("Safari may block HTTP QR links"));
    let link = stdout
        .lines()
        .find(|line| line.starts_with("http://10.25.0.4:7443/#pair="))
        .context("Missing VPN HTTP pairing link")?;
    assert_eq!(Identity::parse(link)?.address, endpoint);
    Ok(())
}

#[test]
fn daemon_serves_ui_and_authenticated_rpc_on_both_listeners() -> Result<()> {
    struct Daemon(Child);

    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let data = tempfile::tempdir()?;
    server::init(data.path())?;
    let bundle = data.path().join("web");
    std::fs::create_dir(&bundle)?;
    std::fs::write(bundle.join("index.html"), "<title>Workbench</title>")?;
    let mut config = Config::load(data.path())?;
    config.web_dist = Some("web".into());
    config.listen = "127.0.0.1:0".into();
    config.listen_extra.push("127.0.0.1:0".into());
    std::fs::write(data.path().join("config.toml"), toml::to_string_pretty(&config)?)?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent"));
    cmd.arg("serve").arg(data.path()).stdout(Stdio::piped());
    for model in &config.models {
        if !model.key_env.is_empty() {
            cmd.env_remove(&model.key_env);
        }
    }
    let mut daemon = Daemon(cmd.spawn()?);
    let stdout = daemon.0.stdout.take().context("Missing daemon stdout")?;
    let (listening, addresses) = mpsc::channel();
    let reader = std::thread::spawn(move || -> Result<()> {
        for line in BufReader::new(stdout).lines() {
            if let Some((address, _)) =
                line?.strip_prefix("Listening on ").and_then(|line| line.split_once(' '))
            {
                listening.send(address.parse::<SocketAddr>()?)?;
            }
        }
        Ok(())
    });
    let primary = addresses.recv_timeout(Duration::from_secs(5))?;
    let extra = addresses.recv_timeout(Duration::from_secs(5))?;
    assert_ne!(primary, extra);

    let endpoint = format!("ws://{primary}/rpc");
    let profile = data.path().join("native.toml");
    server::pair(data.path(), Some("multi-listener"), &endpoint, Some(&profile), None)?;
    for address in [primary, extra] {
        assert!(http(address, "GET / HTTP/1.1")?.ends_with("\r\n\r\n<title>Workbench</title>"));
        let mut identity = Identity::load(&profile)?;
        identity.address = format!("ws://{address}/rpc");
        assert!(matches!(RemoteAgent::new(identity)?.call(&Request::List)?, Response::Overview(_)));
    }
    drop(daemon);
    reader.join().expect("Reading daemon output panicked")?;
    Ok(())
}

#[test]
fn https_only_skips_plaintext_binds_and_requires_tls_on_every_https_listener() -> Result<()> {
    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let data = tempfile::tempdir()?;
    server::init(data.path())?;
    let mut config = Config::load(data.path())?;
    config.https_only = true;
    std::fs::write(data.path().join("config.toml"), toml::to_string_pretty(&config)?)?;
    assert!(Config::load(data.path())
        .err()
        .context("HTTPS-only config accepted without TLS")?
        .to_string()
        .contains("requires an HTTPS listener"));

    let occupied = TcpListener::bind("127.0.0.1:0")?;
    config.listen = occupied.local_addr()?.to_string();
    config.listen_extra = vec![config.listen.clone()];
    let key = rcgen::KeyPair::generate()?;
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])?.self_signed(&key)?;
    std::fs::write(data.path().join("cert.pem"), cert.pem())?;
    std::fs::write(data.path().join("key.pem"), key.serialize_pem())?;
    config.https = Some(server::HttpsConfig {
        listen: "127.0.0.1:0".parse()?,
        listen_extra: vec!["127.0.0.1:0".parse()?],
        cert: "cert.pem".into(),
        key: "key.pem".into(),
    });
    std::fs::create_dir(data.path().join("web"))?;
    std::fs::write(data.path().join("web/index.html"), "<title>HTTPS only</title>")?;
    config.web_dist = Some("web".into());
    std::fs::write(data.path().join("config.toml"), toml::to_string_pretty(&config)?)?;
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_agent"))
            .arg("serve")
            .arg(data.path())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let stdout = daemon.0.stdout.take().context("Missing daemon stdout")?;
    let (listening, addresses) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(std::result::Result::ok) {
            if let Some((address, _)) = line.strip_prefix("Listening on ").and_then(|s| s.split_once(' ')) {
                let _ = listening.send(address.parse::<SocketAddr>().unwrap());
            }
        }
    });
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_pem(cert.pem().as_bytes())?)
        .timeout(Duration::from_secs(5))
        .build()?;
    for _ in 0..2 {
        let address = addresses.recv_timeout(Duration::from_secs(10))?;
        let response = client.get(format!("https://{address}/")).send()?;
        assert_eq!(response.status(), 200);
        assert_eq!(response.text()?, "<title>HTTPS only</title>");
        assert!(client.get(format!("http://{address}/")).send().is_err());
    }
    drop(daemon);
    reader.join().expect("Reading daemon output panicked");
    Ok(())
}
