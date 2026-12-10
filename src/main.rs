use ::agent::{
    protocol::{Effort, Request, Response},
    server::{self, Config, Server},
    session::Agent,
    store::Store,
    wire::{Identity, RemoteAgent},
};
use anyhow::{bail, ensure, Context, Result};
use std::path::Path;

mod supervisor;

const USAGE: &str = "agent [ui [DATA]]
agent init DATA
agent pair [DATA [NAME]] [--output FILE.toml]
agent revoke DATA NAME
agent serve [DATA]
agent restart [DATA [daemon|ui|all]]
agent stop [DATA]
agent list CLIENT.toml
agent project CLIENT.toml NAME PATH_ON_DAEMON
agent delete-project CLIENT.toml PROJECT_ID
agent thread CLIENT.toml PROJECT_ID TITLE MODEL
agent open CLIENT.toml THREAD_ID
agent send CLIENT.toml THREAD_ID MESSAGE
agent cancel CLIENT.toml THREAD_ID
agent resume-queue CLIENT.toml THREAD_ID
agent remove-queued CLIENT.toml THREAD_ID MESSAGE_ID
agent model CLIENT.toml THREAD_ID MODEL
agent effort CLIENT.toml THREAD_ID low|medium|high|max";

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).context("Missing argument; run agent help");
    let number = |i| -> Result<i64> { Ok(arg(i)?.parse()?) };
    let effort = |i| Effort::parse(arg(i)?).context("Effort must be low, medium, high, or max");
    let default_command = if cfg!(feature = "ui") { "ui" } else { "help" };
    let directory = Path::new(args.get(1).map_or("data", String::as_str));
    let request = match args.first().map_or(default_command, String::as_str) {
        #[cfg(feature = "ui")]
        "ui" => return supervisor::open_window(directory),
        "init" => {
            server::init(Path::new(arg(1)?))?;
            println!(
                "Initialized. Set the url, listeners and certificate in config.toml, then pair a client."
            );
            return Ok(());
        }
        "pair" => return pair(&args[1..]),
        "revoke" => {
            let store = Store::open(Path::new(arg(1)?))?;
            ensure!(store.revoke_device(arg(2)?)?, "Device not found");
            println!("Device revoked.");
            return Ok(());
        }
        "serve" => return supervisor::serve(directory),
        "restart" => return supervisor::restart(directory, args.get(2).map_or("all", String::as_str)),
        "stop" => return supervisor::stop(directory),
        "--supervisor" => return supervisor::background(directory),
        "--worker-daemon" => {
            supervisor::watch_parent();
            let _lock = supervisor::lock_daemon(directory)?;
            if !directory.join("config.toml").is_file() {
                server::init(directory)?;
            }
            return Server::start(directory.into(), Config::load(directory)?, || {
                supervisor::daemon_ready(directory)
            });
        }
        #[cfg(feature = "ui")]
        "--worker-ui" => {
            supervisor::watch_parent();
            return run_ui(directory, arg(2)?.parse()?);
        }
        "--worker-version" => {
            println!("agent-worker-1 {}", if cfg!(feature = "ui") { "ui" } else { "host" });
            return Ok(());
        }
        "list" => Request::List,
        "project" => Request::CreateProject { name: arg(2)?.into(), path: arg(3)?.into() },
        "delete-project" => Request::DeleteProject { project: number(2)? },
        "thread" => {
            Request::CreateThread { project: number(2)?, title: arg(3)?.into(), model: arg(4)?.into() }
        }
        "open" => Request::Open { thread: number(2)? },
        "send" => Request::Send { thread: number(2)?, text: arg(3)?.into() },
        "cancel" => Request::Cancel { thread: number(2)? },
        "resume-queue" => Request::ResumeQueue { thread: number(2)? },
        "remove-queued" => Request::RemoveQueuedMessage { thread: number(2)?, message: number(3)? },
        "model" => Request::SetModel { thread: number(2)?, model: arg(3)?.into() },
        "effort" => Request::SetEffort { thread: number(2)?, effort: effort(3)? },
        _ => {
            println!("{USAGE}");
            return Ok(());
        }
    };
    let mut agent = RemoteAgent::new(Identity::load(Path::new(arg(1)?))?)?;
    match agent.call(&request)? {
        Response::Error(error) => bail!(error),
        reply => println!("{}", serde_json::to_string_pretty(&reply)?),
    }
    Ok(())
}

#[cfg(feature = "ui")]
fn run_ui(directory: &Path, window: usize) -> Result<()> {
    let config = Config::load(directory)?;
    let address = config.local_address();
    let identity = server::local_window_identity(directory, &config.url, window)?;
    // Dial the local listener, while checking its certificate against the configured hostname.
    ::agent::ui::run(toml::to_string(&identity)?, move |profile| {
        Ok(Box::new(RemoteAgent::new(Identity::parse(profile)?)?.connect_at(address)))
    })
}

fn pair(args: &[String]) -> Result<()> {
    let (positional, output) = match args.iter().position(|arg| arg == "--output") {
        Some(at) => (&args[..at], Some(Path::new(args.get(at + 1).context("Name the profile file")?))),
        None => (args, None),
    };
    if positional.len() > 2 || positional.iter().any(|arg| arg.starts_with("--")) {
        bail!("agent pair [DATA [NAME]] [--output FILE.toml]");
    }
    let directory = Path::new(positional.first().map_or("data", String::as_str));
    let pairing = server::pair(directory, positional.get(1).map(String::as_str), output)?;
    println!("Paired device: {}", pairing.name);
    if output.is_some() {
        println!("Device profile written. Keep it private.");
    }
    if let Some((link, qr)) = pairing.link {
        println!(
            "Scan this QR code or open the link below it. Both contain the device secret; keep them private."
        );
        for line in qr.lines() {
            println!("\x1b[30;107m{line}\x1b[0m");
        }
        println!("\n{link}");
    }
    Ok(())
}
