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
mod sigpipe;
mod stay;
mod tunnel;
#[doc(hidden)]
pub mod wire;

pub use error::Error;
pub use host::{HostOptions, HostStatus, Hosting};
#[doc(hidden)]
pub use host::{identity, new_identity};
pub use join::{JoinOptions, JoinStatus, Joining};
pub use peers::{HostId, Peer, PeerId, PeerTable, Route};
pub use wire::{Code, ServerAddr};

use std::{
    future::Future,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::Ordering::Relaxed},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// How long a dropped session may take to say goodbye in the background.
const GOODBYE: Duration = Duration::from_secs(4);
/// What `shut_down` keeps of its time for ending the threads. Usually it takes a few milliseconds.
const THREADS: Duration = Duration::from_millis(200);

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
    patience: Mutex<host::Patience>,
}

pub(crate) struct Inner {
    /// Gone once it is being closed.
    runtime: Mutex<Option<Runtime>>,
    closing: Mutex<Option<JoinHandle<()>>>,
    tasks: TaskTracker,
    stop: CancellationToken,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        // Without a runtime the task never runs. Everything that waits for it looks at `stop` as well.
        if let Some(rt) = &*lock(&self.runtime) {
            self.tasks.spawn_on(task, rt.handle());
        }
    }

    /// Ends everything on a thread of its own: this one may be drawing the game, or belong to another runtime, where
    /// closing one is not allowed. Afterwards no thread is left, unless one is stuck in the operating system.
    fn close(&self, goodbye: Duration) {
        self.stop.cancel();
        let Some(rt) = lock(&self.runtime).take() else { return };
        let tasks = self.tasks.clone();
        tasks.close();
        let rt = Arc::new(Mutex::new(Some(rt)));
        let mine = rt.clone();
        let work = move || {
            sigpipe::block();
            let start = Instant::now();
            while !tasks.is_empty() && start.elapsed() < goodbye {
                std::thread::sleep(Duration::from_millis(2));
            }
            if let Some(rt) = lock(&mine).take() {
                rt.shutdown_timeout(GOODBYE);
            }
        };
        match std::thread::Builder::new().name("lilypad-close".into()).spawn(work) {
            Ok(thread) => *lock(&self.closing) = Some(thread),
            Err(_) => drop(lock(&rt).take().map(Runtime::shutdown_background)),
        }
    }

    /// Until all threads have ended, but not longer than this.
    fn wait(&self, until: Instant) {
        loop {
            {
                let mut closing = lock(&self.closing);
                match &*closing {
                    None => return,
                    Some(thread) if thread.is_finished() => {
                        // What it still does itself takes no time.
                        let _ = closing.take().map(JoinHandle::join);
                        return;
                    }
                    Some(_) => {}
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(Duration::from_millis(2)));
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.close(GOODBYE);
    }
}

impl Lilypad {
    /// Starts two background threads. Asks nobody anything yet.
    ///
    /// If this is part of a library that is loaded at run time, such as a GDExtension, the library stays in memory
    /// from now on until the program ends, as those threads need it.
    pub fn new(config: Config) -> Result<Lilypad, Error> {
        if !wire::valid_game(&config.game) || !wire::valid_version(&config.version) {
            return Err(Error::Local("bad game name or version".into()));
        }
        let directory = Arc::new(net::Directory::new(config.server.clone())?);
        stay::stay_loaded();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("lilypad")
            // Also those for blocking work. All writing is done in these.
            .on_thread_start(sigpipe::block)
            .enable_all()
            .build()
            .map_err(|e| Error::Local(e.to_string()))?;
        let inner = Inner {
            runtime: Mutex::new(Some(runtime)),
            closing: Mutex::default(),
            tasks: TaskTracker::new(),
            stop: CancellationToken::new(),
        };
        Ok(Lilypad {
            inner: Arc::new(inner),
            directory,
            config,
            peers: PeerTable::default(),
            patience: Mutex::default(),
        })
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
            patience: *lock(&self.patience),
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

    /// For tests: seconds that a guest may be without a connection to the game if it is full, and at first.
    #[doc(hidden)]
    pub fn set_patience(&self, full: u32, first: u32) {
        *lock(&self.patience) = host::Patience { full, first };
    }

    /// For the game server, to tell guests of any [`Lilypad::host`] from the player at this computer.
    pub fn peers(&self) -> PeerTable {
        self.peers.clone()
    }

    /// For the end of the program: closes everything, says goodbye, and ends the threads. Blocks until that is done, but
    /// not longer than this. Half a second is plenty; without it guests notice only after some 30 seconds. What there
    /// is, and what is hosted or joined later, has failed or ended from then on.
    ///
    /// What is not done in time goes on in the background for some seconds. That is safe, also if the library is
    /// unloaded meanwhile. Works on any thread, and more than once.
    pub fn shut_down(&self, at_most: Duration) {
        let until = Instant::now() + at_most;
        // Ending the threads takes some of it. Without any time there is no hurry.
        let goodbye = if at_most.is_zero() { GOODBYE } else { at_most - (at_most / 3).min(THREADS) };
        self.inner.close(goodbye);
        self.inner.wait(until);
    }
}
