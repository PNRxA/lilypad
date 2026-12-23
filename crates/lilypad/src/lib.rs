//! Host a game from inside the game, and join it with a code. No port forwarding, no wire protocol change.
//!
//! The game server listens on a loopback port as usual. [`Lilypad::host`] puts that port online under a short
//! code; [`Lilypad::join`] turns a code into a local address that behaves like the host's port. In between is an
//! encrypted QUIC connection, direct if the two networks allow it and through the lilypad server if not.
//!
//! Everything here returns at once and works on background threads. Poll `status()` once per frame, or await the
//! async methods. The values stop what they started when dropped, without waiting for it.
//!
//! ```no_run
//! # fn main() -> Result<(), lilypad::Error> {
//! use lilypad::{Config, HostOptions, JoinOptions, JoinStatus, Lilypad};
//!
//! let lily = Lilypad::new(Config {
//!     server: "lily.example.net:5459/<key>".parse()?,
//!     game: "tumblefire".into(),
//!     version: "14".into(),
//! })?;
//! let hosting = lily.host("127.0.0.1:7777".parse().unwrap(), HostOptions::default());
//! println!("{:?} {:?}", hosting.status(), hosting.code());
//!
//! let joining = lily.join("7K3M-QX9D", JoinOptions::default())?;
//! if let JoinStatus::Connected { addr, route, ping } = joining.status() {
//!     println!("connect to ws://{addr}/ ({route:?}, {ping:?})");
//! }
//! # Ok(()) }
//! ```

mod error;
mod host;
mod join;
mod net;
mod peers;
mod tunnel;
#[doc(hidden)]
pub mod wire;

pub use error::Error;
#[doc(hidden)]
pub use host::identity;
pub use host::{HostOptions, HostStatus, Hosting};
pub use join::{JoinOptions, JoinStatus, Joining};
pub use peers::{HostId, Peer, PeerId, PeerTable, Route};
pub use wire::{Code, ServerAddr};

use std::{
    future::Future,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// How long a dropped session may take to say goodbye in the background.
const GOODBYE: Duration = Duration::from_secs(4);

#[derive(Clone, Debug)]
pub struct Config {
    pub server: ServerAddr,
    /// Up to 48 of `a-z 0-9 - _ .`; codes of one game do not work in another.
    pub game: String,
    /// Host and guest must have the same. Usually the network protocol version, not the release.
    pub version: String,
}

/// The entry point: one per process is enough.
pub struct Lilypad {
    inner: Arc<Inner>,
    directory: Arc<net::Directory>,
    config: Config,
    peers: PeerTable,
}

pub(crate) struct Inner {
    /// Only taken by `drop`.
    runtime: Option<Runtime>,
    tasks: TaskTracker,
    stop: CancellationToken,
}

impl Inner {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        if let Some(rt) = &self.runtime {
            self.tasks.spawn_on(task, rt.handle());
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.stop.cancel();
        let (Some(rt), tasks) = (self.runtime.take(), self.tasks.clone()) else { return };
        // Not here: this may be a frame of the game, or a thread of another runtime.
        let wait = move || {
            wait_for(&tasks, GOODBYE);
            rt.shutdown_background();
        };
        let _ = std::thread::Builder::new().name("lilypad-close".into()).spawn(wait);
    }
}

fn wait_for(tasks: &TaskTracker, at_most: Duration) {
    let start = Instant::now();
    while !tasks.is_empty() && start.elapsed() < at_most {
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Lilypad {
    /// Starts two background threads. Asks nobody anything yet.
    pub fn new(config: Config) -> Result<Lilypad, Error> {
        if !wire::valid_game(&config.game) || !wire::valid_version(&config.version) {
            return Err(Error::Local("bad game name or version".into()));
        }
        let directory = Arc::new(net::Directory::new(config.server.clone())?);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("lilypad")
            .enable_all()
            .build()
            .map_err(|e| Error::Local(e.to_string()))?;
        let inner =
            Inner { runtime: Some(runtime), tasks: TaskTracker::new(), stop: CancellationToken::new() };
        Ok(Lilypad { inner: Arc::new(inner), directory, config, peers: PeerTable::default() })
    }

    /// Puts the game server at `target` online. It should be a loopback address, or guests cannot be told apart.
    pub fn host(&self, mut target: SocketAddr, options: HostOptions) -> Hosting {
        if target.ip().is_unspecified() {
            target.set_ip(if target.is_ipv4() {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            });
        }
        let host = host::Host {
            directory: self.directory.clone(),
            game: self.config.game.clone(),
            version: self.config.version.clone(),
            target,
            options,
            peers: self.peers.clone(),
        };
        host.start(self.inner.clone())
    }

    /// Connects to the game with this code. Fails here only if it cannot be a code.
    pub fn join(&self, code: &str, options: JoinOptions) -> Result<Joining, Error> {
        let guest = join::Guest {
            directory: self.directory.clone(),
            game: self.config.game.clone(),
            version: self.config.version.clone(),
            code: code.parse()?,
            options,
        };
        Ok(guest.start(self.inner.clone()))
    }

    /// Whether to ask the router for a port with UPnP, NAT-PMP or PCP, which helps to connect directly. It does at
    /// first. Counts for what is hosted or joined from now on. With `relay_only` it is never asked.
    pub fn set_port_mapping(&self, on: bool) {
        self.directory.map_ports.store(on, Relaxed);
    }

    /// For the game server, to tell guests of any [`Lilypad::host`] from the player at this computer.
    pub fn peers(&self) -> PeerTable {
        self.peers.clone()
    }

    /// For the end of the program: closes everything and blocks until goodbyes are said, but not longer than
    /// this. Half a second is plenty; without it guests notice only after some 30 seconds. What there is, and what is
    /// hosted or joined later, has failed or ended from then on.
    pub fn shut_down(&self, at_most: Duration) {
        self.inner.stop.cancel();
        wait_for(&self.inner.tasks, at_most);
    }
}
