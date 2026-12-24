//! Game engines unload the libraries of a game before the program ends. If a thread is still in there, that is a
//! crash. Each test runs itself again as another process, and that one plays the engine.

use iroh::SecretKey;
use libloading::{Library, Symbol};
use lilypad_server::{Config, Server};
use std::{
    env,
    ffi::c_void,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    thread::{self, sleep},
    time::{Duration, Instant},
};

type Game = *mut c_void;
type Start = unsafe extern "C" fn(*const u8, usize, *const u8, usize) -> Game;

/// How the engine ends the game.
#[derive(Clone, Copy, PartialEq)]
enum End {
    /// As the guide says.
    ShutDown,
    /// The same without any time for it.
    AtOnce,
    /// Only drops everything.
    Drop,
    /// Not even that.
    Nothing,
}

fn library() -> PathBuf {
    // target/debug/deps/unload-1234
    let mut path = env::current_exe().unwrap();
    path.pop();
    path.pop();
    let path = path.join("examples").join(libloading::library_filename("plugin"));
    assert!(path.exists(), "build it first: cargo build -p lilypad-server --example plugin");
    path
}

/// Loads the library, hosts, ends that, and unloads it. Then waits for what is left over to do harm.
fn engine(end: End, online: bool) {
    let server = env::var("UNLOAD_SERVER").unwrap();
    for _ in 0..if online { 1 } else { 8 } {
        let library = unsafe { Library::new(library()) }.unwrap();
        unsafe {
            let start: Symbol<Start> = library.get(b"start").unwrap();
            let is_online: Symbol<unsafe extern "C" fn(Game) -> bool> = library.get(b"is_online").unwrap();
            let shut_down: Symbol<unsafe extern "C" fn(Game, u64)> = library.get(b"shut_down").unwrap();
            let forget: Symbol<unsafe extern "C" fn(Game)> = library.get(b"forget").unwrap();
            let game = start(server.as_ptr(), server.len(), b"".as_ptr(), 0);
            if online {
                while !is_online(game) {
                    sleep(Duration::from_millis(20));
                }
                println!("online");
                std::io::stdin().read_line(&mut String::new()).unwrap();
            } else {
                sleep(Duration::from_millis(200));
            }
            let ms = match end {
                End::ShutDown => 500,
                _ => 0,
            };
            if end == End::ShutDown || end == End::AtOnce {
                let before = Instant::now();
                shut_down(game, ms);
                println!("took {}", before.elapsed().as_millis());
                // On a busy computer half a second may not be enough for the threads.
                shut_down(game, 40 * ms);
            }
            if end == End::ShutDown {
                println!("threads {}", our_threads());
            }
            if end != End::Nothing {
                forget(game);
            }
        }
        library.close().unwrap();
    }
    sleep(Duration::from_secs(5));
    println!("fine");
}

/// Where that can be seen.
fn our_threads() -> usize {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return 0 };
    let name =
        |t: std::io::Result<std::fs::DirEntry>| std::fs::read_to_string(t.ok()?.path().join("comm")).ok();
    tasks.filter_map(name).filter(|n| n.starts_with("lilypad")).count()
}

/// Runs the test with this name as the engine, which has to end well.
fn run(test: &str, end: End, server: &str, online: Option<&AtomicBool>) {
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("UNLOAD_SERVER", server)
        .env("UNLOAD_END", (end as u8).to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut fine = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        if line == "online" {
            online.unwrap().store(true, SeqCst);
            child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        } else if let Some(ms) = line.strip_prefix("took ") {
            // Generous, for busy computers. The time that was asked for is half a second.
            assert!(ms.parse::<u64>().unwrap() < 2500, "{line} ms");
        } else if let Some(n) = line.strip_prefix("threads ") {
            assert_eq!(n, "0", "threads left");
        }
        fine |= line == "fine";
    }
    let status = child.wait().unwrap();
    assert!(status.success() && fine, "{status}");
}

const ENDS: [End; 4] = [End::ShutDown, End::AtOnce, End::Drop, End::Nothing];

/// Are we the engine?
fn asked() -> Option<End> {
    let end: usize = env::var("UNLOAD_END").ok()?.parse().unwrap();
    Some(ENDS[end])
}

/// A server that accepts connections and never says anything.
#[test]
fn while_the_server_hangs() {
    if let Some(end) = asked() {
        return engine(end, false);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let server = format!("{}/{}", listener.local_addr().unwrap(), "a".repeat(52));
    thread::spawn(move || listener.incoming().collect::<Vec<_>>());
    thread::scope(|s| {
        for end in ENDS {
            let server = &server;
            s.spawn(move || run("while_the_server_hangs", end, server, None));
        }
    });
}

/// The server hangs when the game is online already.
#[test]
fn after_the_server_hangs() {
    if let Some(end) = asked() {
        return engine(end, true);
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = (0..20).find_map(|_| {
        let config = Config::new((Ipv4Addr::LOCALHOST, 0).into(), SecretKey::from_bytes(&[5; 32]));
        runtime.block_on(Server::start(config)).ok()
    });
    let server = server.expect("a free port");
    thread::scope(|s| {
        for end in ENDS {
            let server = &server;
            s.spawn(move || {
                let hangs: &'static AtomicBool = Box::leak(Box::default());
                let mut address = server.address("127.0.0.1");
                address.port = road(server.local_addr(), hangs);
                run("after_the_server_hangs", end, &address.to_string(), Some(hangs));
            });
        }
    });
}

/// Passes on TCP connections until it hangs.
fn road(to: SocketAddr, hangs: &'static AtomicBool) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let pass = |mut from: TcpStream, mut to: TcpStream, hangs: &'static AtomicBool| {
        thread::spawn(move || {
            let mut part = [0; 4096];
            while let Ok(n @ 1..) = std::io::Read::read(&mut from, &mut part) {
                while hangs.load(SeqCst) {
                    sleep(Duration::from_millis(50));
                }
                if to.write_all(&part[..n]).is_err() {
                    break;
                }
            }
        })
    };
    thread::spawn(move || {
        for near in listener.incoming() {
            let (near, far) = (near.unwrap(), TcpStream::connect(to).unwrap());
            pass(near.try_clone().unwrap(), far.try_clone().unwrap(), hangs);
            pass(far, near, hangs);
        }
    });
    port
}

/// Rust programs ignore SIGPIPE from the start, and other programs do not: there it ends them.
#[cfg(unix)]
mod signals {
    use super::*;
    use lilypad::{HostOptions, Lilypad};
    use std::{
        os::unix::process::ExitStatusExt,
        sync::{Arc, atomic::AtomicUsize},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::watch,
    };

    /// Plays while its connections to the server break again and again.
    fn engine() {
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
        let (server, code) = (env::var("PIPE_SERVER").unwrap(), env::var("PIPE_CODE").unwrap());
        let library = unsafe { Library::new(library()) }.unwrap();
        let start: Symbol<Start> = unsafe { library.get(b"start") }.unwrap();
        let is_online: Symbol<unsafe extern "C" fn(Game) -> bool> =
            unsafe { library.get(b"is_online") }.unwrap();
        let game = unsafe { start(server.as_ptr(), server.len(), code.as_ptr(), code.len()) };
        while !unsafe { is_online(game) } {
            sleep(Duration::from_millis(20));
        }
        println!("online");
        std::io::stdin().read_line(&mut String::new()).unwrap();
        // The game may have plans of its own for the signal.
        assert_eq!(unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) }, libc::SIG_DFL);
        println!("fine");
    }

    /// Passes on TCP connections, until it is cut. Whoever connects then gets the first answer of the server together
    /// with the end of the connection. In TLS it is the client's turn after that, and there is nobody left to write
    /// to. With a server that just goes away it takes luck.
    async fn road(to: SocketAddr, cut: watch::Receiver<bool>, ended: Arc<AtomicUsize>) -> u16 {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                let (mut cut, ended) = (cut.clone(), ended.clone());
                tokio::spawn(async move {
                    let Ok(mut far) = TcpStream::connect(to).await else { return Ok(()) };
                    if !*cut.borrow() {
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                            _ = cut.changed() => {}
                        }
                        return Ok(());
                    }
                    let mut part = [0; 16384];
                    let n = near.read(&mut part).await?;
                    far.write_all(&part[..n]).await?;
                    let n = far.read(&mut part).await?;
                    near.write_all(&part[..n]).await?;
                    near.shutdown().await?;
                    ended.fetch_add(1, SeqCst);
                    // The end of the function closes it, and this makes a reset of that.
                    near.set_zero_linger()
                });
            }
        });
        port
    }

    fn survives(test: &str, guest: bool) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server = (0..20).find_map(|_| {
            let config = Config::new((Ipv4Addr::LOCALHOST, 0).into(), SecretKey::from_bytes(&[5; 32]));
            runtime.block_on(Server::start(config)).ok()
        });
        let server = server.expect("a free port");
        let mut address = server.address("127.0.0.1");
        let config = lilypad::Config { server: address.clone(), game: "a".into(), version: "1".into() };
        let lily = Lilypad::new(config).unwrap();
        let hosting = lily.host("127.0.0.1:9".parse().unwrap(), HostOptions::default());
        let code = runtime.block_on(hosting.online()).unwrap().to_string();
        let to = (Ipv4Addr::LOCALHOST, address.port).into();
        let (cut, cuts) = watch::channel(false);
        let ended = Arc::new(AtomicUsize::new(0));
        address.port = runtime.block_on(road(to, cuts, ended.clone()));

        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("PIPE_SERVER", address.to_string())
            .env("PIPE_CODE", if guest { &code } else { "" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines().map(Result::unwrap);
        assert!(lines.any(|l| l == "online"));
        cut.send(true).unwrap();
        sleep(Duration::from_secs(2));
        if let Some(status) = child.try_wait().unwrap() {
            panic!("ended by signal {:?}", status.signal());
        }
        assert!(ended.load(SeqCst) > 0, "it has not tried again");
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        assert!(lines.any(|l| l == "fine"));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn hosts_survive_a_server_that_goes_away() {
        if env::var_os("PIPE_SERVER").is_some() {
            return engine();
        }
        survives("signals::hosts_survive_a_server_that_goes_away", false);
    }

    #[test]
    fn guests_survive_a_server_that_goes_away() {
        if env::var_os("PIPE_SERVER").is_some() {
            return engine();
        }
        survives("signals::guests_survive_a_server_that_goes_away", true);
    }
}
