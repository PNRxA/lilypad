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
            let start: Symbol<unsafe extern "C" fn(*const u8, usize) -> Game> =
                library.get(b"start").unwrap();
            let is_online: Symbol<unsafe extern "C" fn(Game) -> bool> = library.get(b"is_online").unwrap();
            let shut_down: Symbol<unsafe extern "C" fn(Game, u64)> = library.get(b"shut_down").unwrap();
            let forget: Symbol<unsafe extern "C" fn(Game)> = library.get(b"forget").unwrap();
            let game = start(server.as_ptr(), server.len());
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
