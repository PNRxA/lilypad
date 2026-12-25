use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use lilypad::ServerAddr;
use lilypad_server::{Budget, Config, Server, Tls};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    path::PathBuf,
    time::Duration,
};

/// The one server that needs a forwarded port: join codes, address discovery and relay for lilypad games.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    options: Options,
}

#[derive(Subcommand)]
enum Command {
    /// Print the address to configure games with
    Address,
    /// Ask the server on this computer whether it is well; for container health checks
    Health,
    /// Make a key for later, and print its pin. For games that are to trust it before the server uses it
    NewKey {
        /// Must not exist yet
        file: PathBuf,
    },
}

#[derive(Args)]
struct Options {
    /// The port, both TCP and UDP
    #[arg(long, env = "LILYPAD_PORT", default_value_t = lilypad::wire::DEFAULT_PORT, global = true)]
    port: u16,
    #[arg(long, env = "LILYPAD_BIND", default_value_t = Ipv6Addr::UNSPECIFIED.into(), hide_default_value = true, global = true)]
    bind: IpAddr,
    /// The address for UDP, if it is not the same as --bind: a reverse proxy does not pass it on
    #[arg(long, env = "LILYPAD_UDP_BIND")]
    udp_bind: Option<IpAddr>,
    /// Where the server keeps its key and codes. If this is lost, its address and all codes change
    #[arg(long, env = "LILYPAD_DATA", default_value = "data", global = true)]
    data: PathBuf,
    /// The name or address people reach this server at; only used to print the address for games
    #[arg(long, env = "LILYPAD_PUBLIC_HOST", default_value = "YOUR-HOST", global = true)]
    public_host: String,
    /// The pin of another key, to be printed with the address for games, which then trust both
    #[arg(long, env = "LILYPAD_SPARE_PIN", value_parser = lilypad::wire::parse_pin, global = true)]
    spare_pin: Option<[u8; 32]>,
    /// A certificate that browsers accept (PEM), instead of the server's own key
    #[arg(long, env = "LILYPAD_CERT", requires = "key")]
    cert: Option<PathBuf>,
    #[arg(long, env = "LILYPAD_KEY", requires = "cert")]
    key: Option<PathBuf>,
    /// Speak HTTP on the TCP port, for a reverse proxy that does HTTPS and sets X-Forwarded-For
    #[arg(long, env = "LILYPAD_BEHIND_PROXY", conflicts_with = "cert")]
    behind_proxy: bool,
    /// The forwarded UDP port, if it is not the same as --port
    #[arg(long, env = "LILYPAD_PUBLIC_UDP_PORT")]
    public_udp_port: Option<u16>,
    /// Traffic the relay may take in, in Mbit/s; as much goes out again
    #[arg(long, env = "LILYPAD_RELAY_MBIT", default_value_t = 32, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    relay_mbit: u32,
    /// The same for one connection
    #[arg(long, env = "LILYPAD_RELAY_MBIT_EACH", default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    relay_mbit_each: u32,
    /// Games online at a time
    #[arg(long, env = "LILYPAD_MAX_HOSTS", default_value_t = 2000)]
    max_hosts: usize,
    /// Games online at a time from one address. Above 20 its other limits grow with it
    #[arg(long, env = "LILYPAD_MAX_HOSTS_PER_IP", default_value_t = 20)]
    max_hosts_per_ip: usize,
}

/// Only if there are pins at all. When the spare key has become the server's own, there is nothing to add.
fn with_spare(mut address: ServerAddr, spare: Option<[u8; 32]>) -> ServerAddr {
    let pinned = !address.pins.is_empty();
    address.pins.extend(spare.filter(|s| pinned && !address.pins.contains(s)));
    address
}

fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env();
    // The libraries would log addresses.
    let filter = filter.unwrap_or_else(|_| "error,lilypad_server=info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    let Cli { command, options } = Cli::parse();
    if let Some(Command::Health) = command {
        return health(options.bind, options.port);
    }
    if let Some(Command::NewKey { file }) = command {
        let key = lilypad::new_identity(&file).with_context(|| format!("cannot make {}", file.display()))?;
        println!("{}", lilypad::wire::show_pin(key.public().as_bytes()));
        return Ok(());
    }
    let key = options.data.join("server.key");
    let key = lilypad::identity(&key).with_context(|| format!("cannot use {}", key.display()))?;
    let mut config = Config::new(SocketAddr::new(options.bind, options.port), key);
    config.tls = match (options.cert, options.key) {
        (Some(cert), Some(key)) => Tls::Files { cert, key },
        _ if options.behind_proxy => Tls::BehindProxy,
        _ => Tls::Pinned,
    };
    if let Some(Command::Address) = command {
        let pins = matches!(config.tls, Tls::Pinned).then(|| *config.key.public().as_bytes());
        let pins = pins.into_iter().collect();
        let address = ServerAddr { host: options.public_host, port: options.port, pins };
        println!("{}", with_spare(address, options.spare_pin));
        return Ok(());
    }
    config.codes = Some(options.data.join("codes.txt"));
    config.udp_bind = options.udp_bind;
    config.public_udp_port = options.public_udp_port;
    config.limits.hosts = options.max_hosts;
    config.allow_hosts_per_ip(options.max_hosts_per_ip);
    config.budget = Budget { total: options.relay_mbit * 125_000, each: options.relay_mbit_each * 125_000 };
    run(config, &options.public_host, options.spare_pin)
}

#[tokio::main]
async fn run(config: Config, public_host: &str, spare: Option<[u8; 32]>) -> Result<()> {
    let behind_proxy = matches!(config.tls, Tls::BehindProxy);
    let server = Server::start(config).await?;
    let port = server.local_addr().port();
    tracing::info!("listening on port {port}, TCP and UDP; forward both");
    if behind_proxy {
        tracing::info!("address for games: the proxy's host and port, such as {public_host}:443");
    } else {
        tracing::info!("address for games: {}", with_spare(server.address(public_host), spare));
    }
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { r = tokio::signal::ctrl_c() => r?, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    tracing::info!("closing");
    server.shut_down().await;
    Ok(())
}

fn health(bind: IpAddr, port: u16) -> Result<()> {
    let wait = Some(Duration::from_secs(3));
    let ip = match bind {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    // Without IPv6 the server listens on IPv4 only.
    let places = [ip, Ipv4Addr::LOCALHOST.into()].map(|ip| SocketAddr::new(ip, port));
    let mut tcp = TcpStream::connect(&places[..])?;
    tcp.set_read_timeout(wait)?;
    tcp.set_write_timeout(wait)?;
    tcp.write_all(b"GET /healthz HTTP/1.0\r\n\r\n")?;
    let mut text = String::new();
    tcp.read_to_string(&mut text)?;
    ensure!(text.split(' ').nth(1) == Some("200"), "not well: {}", text.lines().last().unwrap_or_default());
    Ok(())
}
