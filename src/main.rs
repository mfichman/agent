use ::agent::{
    client::Agent,
    protocol::{Request, Response},
    server::{self, Config, Server},
    store::Store,
    wire::{Identity, RemoteAgent},
};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

const PAIR_USAGE: &str = "agent pair [DATA [NAME [WS_URL]]] [--qr [WEB_URL] | --output FILE.toml]\n\
    Defaults: data directory, next available browser name, and pair_ws_url or the local listener.\n\
    With --output, default to the local listener and the next available desktop name.\n\
    Also accepts: agent pair DATA NAME WS_URL OUTPUT.toml [WEB_URL]";

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).context("Missing argument; run agent help");
    let default_command = if cfg!(feature = "ui") { "ui" } else { "help" };
    match args.first().map(String::as_str).unwrap_or(default_command) {
        #[cfg(feature = "ui")]
        "ui" => run_ui(Path::new(args.get(1).map(String::as_str).unwrap_or("data")))?,
        "init"=>{server::init(&PathBuf::from(arg(1)?))?; println!("Initialized. Review config.toml and pair a client.");}
        "pair"=>pair(&args[1..])?,
        "revoke"=>{
            let count=Store::open(&PathBuf::from(arg(1)?))?.0.execute("DELETE FROM paired_devices WHERE name=?1",[arg(2)?])?;
            if count==0 {bail!("Device not found");} println!("Device revoked.");
        }
        "serve"=>{
            let directory=Path::new(args.get(1).map(String::as_str).unwrap_or("data"));
            initialize(directory)?;
            let directory=std::fs::canonicalize(directory)?;
            let config=Config::load(&directory)?;
            Server::new(directory,config)?.serve()?;
        }
        "list" | "project" | "delete-project" | "thread" | "open" | "send" | "cancel" | "resume-queue" | "remove-queued" | "model" | "effort"=>{
            let mut agent=RemoteAgent::new(Identity::load(&PathBuf::from(arg(1)?))?)?;
            let number=|i|->Result<i64>{Ok(arg(i)?.parse()?)};
            let request=match arg(0)? {
                "list"=>Request::List,
                "project"=>Request::CreateProject {name:arg(2)?.into(),path:arg(3)?.into()},
                "delete-project"=>Request::DeleteProject {project:number(2)?},
                "thread"=>Request::CreateThread {project:number(2)?,title:arg(3)?.into(),model:arg(4)?.into()},
                "open"=>Request::Open {thread:number(2)?},
                "send"=>Request::Send {thread:number(2)?,text:arg(3)?.into()},
                "cancel"=>Request::Cancel {thread:number(2)?},
                "resume-queue"=>Request::ResumeQueue {thread:number(2)?},
                "remove-queued"=>Request::RemoveQueuedMessage {thread:number(2)?,message:number(3)?},
                "model"=>Request::SetModel {thread:number(2)?,model:arg(3)?.into()},
                "effort"=>Request::SetEffort {thread:number(2)?,effort:arg(3)?.into()},
                _=>unreachable!(),
            };
            match agent.call(&request)? {Response::Error(error)=>bail!(error),reply=>println!("{}",serde_json::to_string_pretty(&reply)?)}
        }
        _=>println!("agent [ui [DATA]]\nagent init DATA\n{PAIR_USAGE}\nagent revoke DATA NAME\nagent serve [DATA]\nagent list CLIENT.toml\nagent project CLIENT.toml NAME PATH_ON_DAEMON\nagent delete-project CLIENT.toml PROJECT_ID\nagent thread CLIENT.toml PROJECT_ID TITLE MODEL_PROFILE\nagent open CLIENT.toml THREAD_ID\nagent send CLIENT.toml THREAD_ID MESSAGE\nagent cancel CLIENT.toml THREAD_ID\nagent resume-queue CLIENT.toml THREAD_ID\nagent remove-queued CLIENT.toml THREAD_ID MESSAGE_ID\nagent model CLIENT.toml THREAD_ID MODEL_PROFILE\nagent effort CLIENT.toml THREAD_ID low|medium|high|max"),
    }
    Ok(())
}

fn initialize(directory: &Path) -> Result<()> {
    if !directory.join("config.toml").is_file() {
        server::init(directory)?;
    }
    Ok(())
}

#[cfg(feature = "ui")]
fn run_ui(directory: &Path) -> Result<()> {
    use std::{net::TcpStream, sync::mpsc, time::Duration};

    initialize(directory)?;
    let directory = std::fs::canonicalize(directory)?;
    let config = Config::load(&directory)?;
    let address = desktop_endpoint(&config)?;
    let identity = server::local_identity(&directory, &address)?;
    let endpoint = identity.endpoint()?;
    let connect_address = config.https_only.then(|| {
        let mut address = config.https.as_ref().unwrap().listen;
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv4() {
                "127.0.0.1".parse().unwrap()
            } else {
                "::1".parse().unwrap()
            });
        }
        address
    });
    let addresses = match connect_address {
        Some(address) => vec![address],
        None => endpoint.socket_addrs(|| None)?,
    };
    let listening = addresses
        .iter()
        .any(|address| TcpStream::connect_timeout(address, Duration::from_millis(300)).is_ok());
    let mut startup = None;
    if !listening {
        let daemon = Server::new(directory, config)?;
        let (errors, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            if let Err(error) = daemon.serve() {
                let _ = errors.send(format!("{error:#}"));
            }
        });
        startup = Some(receiver);
    }
    let mut agent = RemoteAgent::new(identity.clone())?;
    if let Some(address) = connect_address {
        agent = agent.connect_at(address);
    }
    let mut ready = false;
    for _ in 0..50 {
        if let Some(error) = startup.as_ref().and_then(|receiver| receiver.try_recv().ok()) {
            bail!("Cannot start daemon: {error}");
        }
        if matches!(agent.call(&Request::List), Ok(Response::Overview(_))) {
            ready = true;
            break;
        }
        if listening {
            bail!("The configured listener is occupied, but the daemon could not authenticate the local UI");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !ready {
        bail!("The daemon did not become ready");
    }
    ::agent::ui::run(toml::to_string(&identity)?, move |profile| {
        let mut agent = RemoteAgent::new(Identity::parse(profile)?)?;
        if let Some(address) = connect_address {
            agent = agent.connect_at(address);
        }
        Ok(Box::new(agent))
    })
}

fn pair(args: &[String]) -> Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if args == ["--help"] {
        println!("{PAIR_USAGE}");
        return Ok(());
    }
    let split = args.iter().take(3).take_while(|arg| !arg.starts_with("--")).count();
    let (positional, options) = args.split_at(split);
    let (output, web) = match options {
        [] | ["--qr"] => (None, None),
        ["--qr", web] if !web.starts_with("--") => (None, Some(*web)),
        ["--output", file] if !file.starts_with("--") => (Some(*file), None),
        [file] if split == 3 && !file.starts_with("--") => (Some(*file), None),
        [file, web] if split == 3 && !file.starts_with("--") && !web.starts_with("--") => {
            (Some(*file), Some(*web))
        }
        _ => bail!("{PAIR_USAGE}"),
    };
    let directory = Path::new(positional.first().copied().unwrap_or("data"));
    let address = match positional.get(2) {
        Some(address) => (*address).to_owned(),
        None => {
            let config = Config::load(directory)
                .with_context(|| format!("Cannot read daemon configuration in {}", directory.display()))?;
            match config.pair_ws_url {
                Some(url) if output.is_none() => url,
                _ => desktop_endpoint(&config)?,
            }
        }
    };
    let web = match (web, output) {
        (Some(web), _) => Some(web.to_owned()),
        (None, None) => Some(browser_home(&address)?.into()),
        (None, Some(_)) => None,
    };
    let pairing =
        server::pair(directory, positional.get(1).copied(), &address, output.map(Path::new), web.as_deref())?;
    println!("Paired device: {}", pairing.name);
    if output.is_some() {
        println!("Device profile written. Pair each client separately and keep its profile private.");
    }
    if let Some(code) = pairing.code {
        if code.vpn_http {
            println!("VPN-only link: open it only while connected to your trusted VPN. The page uses HTTP; RPCs remain Noise-encrypted.");
            println!("iPhone Safari may block HTTP QR links. Paste the complete link into Safari's address bar, or use HTTPS/WSS (see README.md).");
        }
        println!(
            "Scan this QR code or open the link below it. Both contain the device secret; keep them private."
        );
        for line in code.qr.lines() {
            println!("\x1b[30;107m{line}\x1b[0m");
        }
        println!("\n{}", code.link);
    }
    Ok(())
}

fn desktop_endpoint(config: &Config) -> Result<String> {
    if config.https_only {
        let address =
            config.pair_ws_url.as_deref().context("HTTPS-only desktop access requires pair_ws_url")?;
        if url::Url::parse(address)?.scheme() != "wss" {
            bail!("HTTPS-only desktop access requires a wss:// pair_ws_url");
        }
        return Ok(address.to_owned());
    }
    local_endpoint(&config.listen)
}

fn local_endpoint(listen: &str) -> Result<String> {
    let (_, port) = listen.rsplit_once(':').context("Expected a host:port in the daemon's listen setting")?;
    if port.parse::<u16>().context("Invalid port in the daemon's listen setting")? == 0 {
        bail!("The daemon listens on a dynamic port. Pass its actual WebSocket URL to pair a device.");
    }
    let mut url = url::Url::parse(&format!("ws://{listen}/rpc"))
        .map_err(|_| anyhow::anyhow!("Invalid host in the daemon's listen setting"))?;
    if url.path() != "/rpc"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("Expected a host:port in the daemon's listen setting");
    }
    // A wildcard is a bind address, not an address that clients should dial.
    match url.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_unspecified() => url.set_host(Some("127.0.0.1")),
        Some(url::Host::Ipv6(ip)) if ip.is_unspecified() => url.set_host(Some("[::1]")),
        _ => Ok(()),
    }
    .map_err(|_| anyhow::anyhow!("Invalid host in the daemon's listen setting"))?;
    Ok(url.into())
}

fn browser_home(address: &str) -> Result<url::Url> {
    let mut url = url::Url::parse(address).map_err(|_| anyhow::anyhow!("Invalid WebSocket URL"))?;
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => bail!("Expected a WebSocket URL"),
    };
    url.set_scheme(scheme).map_err(|_| anyhow::anyhow!("Invalid WebSocket URL scheme"))?;
    url.set_path("/");
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_only_desktop_requires_a_secure_named_endpoint() -> Result<()> {
        let mut config: Config = toml::from_str(include_str!("../config.example.toml"))?;
        config.https_only = true;
        config.pair_ws_url = None;
        assert!(desktop_endpoint(&config).is_err());
        config.pair_ws_url = Some("ws://localhost:7443/rpc".into());
        assert!(desktop_endpoint(&config).is_err());
        config.pair_ws_url = Some("wss://pc.vpn.mfichman.net:8443/rpc".into());
        assert_eq!(desktop_endpoint(&config)?, "wss://pc.vpn.mfichman.net:8443/rpc");
        Ok(())
    }

    #[test]
    fn local_pairing_uses_the_configured_port_and_replaces_wildcards() -> Result<()> {
        assert_eq!(local_endpoint("localhost:8443")?, "ws://localhost:8443/rpc");
        assert_eq!(local_endpoint("0.0.0.0:7443")?, "ws://127.0.0.1:7443/rpc");
        assert_eq!(local_endpoint("[::]:7443")?, "ws://[::1]:7443/rpc");
        assert!(local_endpoint("127.0.0.1:0").is_err());
        Ok(())
    }

    #[test]
    fn qr_home_uses_the_websocket_origin() -> Result<()> {
        assert_eq!(browser_home("wss://agent.example.net/rpc")?.as_str(), "https://agent.example.net/");
        assert_eq!(
            browser_home("wss://agent.example.net:8443/rpc")?.as_str(),
            "https://agent.example.net:8443/"
        );
        assert_eq!(browser_home("ws://[::1]:7443/rpc")?.as_str(), "http://[::1]:7443/");
        Ok(())
    }
}
