use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use lilypad::{Config, HostOptions, HostStatus, JoinOptions, JoinStatus, Lilypad, Route, ServerAddr};
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};
use tokio::time::sleep;

/// Puts any TCP game server online under a short code, without port forwarding.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    options: Options,
}

#[derive(Args)]
struct Options {
    /// The lilypad server, as HOST:PORT/KEY
    #[arg(long, env = "LILYPAD_SERVER", global = true)]
    server: Option<ServerAddr>,
    /// Which game this is. For players to join from inside the game, what the game uses
    #[arg(long, env = "LILYPAD_GAME", default_value = "cli", global = true)]
    game: String,
    /// Host and guests need the same. Again what the game uses
    #[arg(long, env = "LILYPAD_VERSION", default_value = "1", global = true)]
    game_version: String,
    /// Never connect directly: hides addresses, costs speed. For a host this covers all guests as well
    #[arg(long, global = true)]
    relay_only: bool,
    /// Do not ask the router for a port (UPnP, NAT-PMP, PCP)
    #[arg(long, global = true)]
    no_port_mapping: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Put a game server online and print its code
    Host {
        /// The port the game server listens on
        #[arg(long)]
        port: u16,
        /// The computer it runs on, if not this one. Such a server cannot tell guests apart
        #[arg(long, default_value_t = Ipv4Addr::LOCALHOST.into(), hide_default_value = true)]
        ip: std::net::IpAddr,
        /// File with the server's key, created if missing. With it the code stays the same after a restart
        #[arg(long, env = "LILYPAD_IDENTITY")]
        identity: Option<PathBuf>,
        #[arg(long, default_value_t = 32)]
        max_guests: usize,
    },
    /// Join a game: prints the local address to connect the game to
    Join { code: String },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env();
    let filter = filter.unwrap_or_else(|_| "error,lilypad=info".into());
    // These would log what the code can be computed from, and logs get published. A RUST_LOG that names something
    // more specific still wins.
    let filter = filter
        .add_directive("iroh::_events::conn=off".parse()?)
        .add_directive("iroh::endpoint=warn".parse()?)
        .add_directive("rustls=info".parse()?);
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();
    let Cli { command, options } = Cli::parse();
    let Some(server) = options.server else {
        bail!("set --server or LILYPAD_SERVER to the address of your lilypad server")
    };
    let lily = Lilypad::new(Config { server, game: options.game, version: options.game_version })?;
    lily.set_port_mapping(!options.no_port_mapping);
    let run = async {
        match command {
            Command::Host { port, ip, identity, max_guests } => {
                let options = HostOptions { max_guests, relay_only: options.relay_only, identity };
                host(&lily, SocketAddr::new(ip, port), options).await
            }
            Command::Join { code } => join(&lily, &code, options.relay_only).await,
        }
    };
    let result = tokio::select! { r = run => r, _ = stopped() => Ok(()) };
    lily.shut_down(Duration::from_secs(2));
    result
}

async fn stopped() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! { _ = tokio::signal::ctrl_c() => {} _ = term.recv() => {} }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn route(route: Route) -> &'static str {
    match route {
        Route::Direct => "direct",
        Route::Relayed => "relayed",
    }
}

async fn host(lily: &Lilypad, target: SocketAddr, options: HostOptions) -> Result<()> {
    let hosting = lily.host(target, options);
    let (mut status, mut code, mut guests) = (HostStatus::Starting, None, Vec::new());
    loop {
        if hosting.code() != code {
            code = hosting.code();
            code.iter().for_each(|c| println!("code {c}"));
        }
        let now = hosting.status();
        if now != status {
            match &now {
                HostStatus::Starting => {}
                HostStatus::Online => println!("online"),
                HostStatus::Retrying(e) => println!("offline: {e}"),
                HostStatus::Failed(e) => return Err(e.clone().into()),
            }
            status = now;
        }
        let peers: Vec<_> = hosting.peers().iter().map(|p| (p.id, p.route)).collect();
        for (id, r) in peers.iter().filter(|p| !guests.contains(*p)) {
            println!("guest {id} {}", route(*r));
        }
        guests = peers;
        sleep(Duration::from_millis(250)).await;
    }
}

async fn join(lily: &Lilypad, code: &str, relay_only: bool) -> Result<()> {
    let joining = lily.join(code, JoinOptions { relay_only })?;
    let addr = joining.connected().await?;
    if joining.relay_only() == Some(true) {
        println!("this host hides everyone's IP address");
    }
    println!("connect to {addr} (ws://{addr}/)");
    let mut before = None;
    loop {
        match joining.status() {
            JoinStatus::Connected { route: r, ping, .. } if before != Some(r) => {
                println!("{}, ping {:.1} ms", route(r), ping.as_secs_f64() * 1000.0);
                before = Some(r);
            }
            JoinStatus::Ended(e) => return Err(e.into()),
            _ => {}
        }
        sleep(Duration::from_millis(250)).await;
    }
}
