//! The library against a real server, all on this computer.

use iroh::{
    Endpoint, EndpointAddr, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    endpoint::{
        ConnectError, ConnectOptions, ConnectingError, Connection, ConnectionError, QuicTransportConfig,
        TransportErrorCode, presets,
    },
};
use iroh_relay::{RelayQuicConfig, tls::CaTlsConfig};
use lilypad::{
    Code, Config, Error, HostOptions, HostStatus, Hosting, JoinOptions, JoinStatus, Joining, Lilypad, Route,
    wire::{
        Found, JOIN, Join, NEWER, OLD_ALPN, OLD_ALPN_RELAY_ONLY, REGISTER, Refusal, Register, Registered,
        alpn, unix_time,
    },
};
use lilypad_server::{Limits, Rate, Server};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn config(port: u16) -> lilypad_server::Config {
    lilypad_server::Config::new((LOCAL, port).into(), SecretKey::from_bytes(&[5; 32]))
}

/// On a port that is free for both TCP and UDP.
async fn serve(change: impl Fn(&mut lilypad_server::Config)) -> Server {
    for _ in 0..20 {
        let mut c = config(0);
        change(&mut c);
        if let Ok(s) = Server::start(c).await {
            return s;
        }
    }
    panic!("no port is free");
}

/// The same server again. The system may take a moment to give the port back.
async fn start_again(port: u16) -> Server {
    start_changed(port, |_| {}).await
}

async fn start_changed(port: u16, change: impl Fn(&mut lilypad_server::Config)) -> Server {
    let start = Instant::now();
    loop {
        let mut c = config(port);
        change(&mut c);
        match Server::start(c).await {
            Ok(server) => return server,
            Err(e) => assert!(start.elapsed() < Duration::from_secs(20), "{e:#}"),
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn game(server: &Server, name: &str, version: &str) -> Lilypad {
    let server = server.address("127.0.0.1");
    Lilypad::new(Config { server, game: name.into(), version: version.into() }).unwrap()
}

/// Sends back what it gets until the other side is done, then says goodbye and closes.
async fn echo() -> (SocketAddr, Arc<Mutex<Vec<SocketAddr>>>) {
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let list = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut tcp, from)) = listener.accept().await {
            list.lock().unwrap().push(from);
            tokio::spawn(async move {
                let (mut r, mut w) = tcp.split();
                tokio::io::copy(&mut r, &mut w).await?;
                w.write_all(b"bye").await
            });
        }
    });
    (addr, seen)
}

async fn online(hosting: &Hosting) -> Code {
    timeout(Duration::from_secs(20), hosting.online()).await.expect("in time").expect("online")
}

async fn joined(lily: &Lilypad, code: impl ToString) -> (Joining, SocketAddr) {
    let joining = lily.join(&code.to_string(), JoinOptions::default()).unwrap();
    let addr = timeout(Duration::from_secs(20), joining.connected()).await.expect("in time").expect("joined");
    (joining, addr)
}

async fn refused(lily: &Lilypad, code: impl ToString) -> Error {
    let joining = lily.join(&code.to_string(), JoinOptions::default()).unwrap();
    timeout(Duration::from_secs(20), joining.connected()).await.expect("in time").expect_err("refused")
}

async fn round_trip(addr: SocketAddr, what: &[u8]) {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(what).await.unwrap();
    let mut back = vec![0; what.len()];
    timeout(Duration::from_secs(5), tcp.read_exact(&mut back)).await.expect("in time").unwrap();
    assert_eq!(back, what);
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(40), "still waiting for: {what}");
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn host_and_join() {
    let server = serve(|_| {}).await;
    let (target, seen) = echo().await;
    let (host, guest) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = host.host(target, HostOptions::default());
    assert_eq!(hosting.code(), None);
    let code = online(&hosting).await;

    let (joining, addr) = joined(&guest, code.to_string().to_lowercase().replace('-', " ")).await;
    assert!(addr.ip().is_loopback());
    round_trip(addr, b"hello").await;

    // The game server can tell the guest from somebody at this computer.
    let from = seen.lock().unwrap()[0];
    assert!(from.ip().is_loopback());
    let peer = host.peers().get(from).expect("a guest");
    assert_eq!(peer.id, hosting.peers()[0].id);
    let mapped = SocketAddr::new(Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(), from.port());
    assert_eq!(host.peers().ip(mapped), peer.stand_in_ip());
    assert!(!peer.stand_in_ip().is_loopback());
    assert_eq!(host.peers().guest_ip(from), peer.stand_in_ip());
    let myself = TcpStream::connect(target).await.unwrap().local_addr().unwrap();
    assert_eq!((host.peers().get(myself), host.peers().ip(myself)), (None, myself.ip()));
    assert!(!host.peers().guest_ip(myself).is_loopback());

    until("a direct route", || {
        matches!(joining.status(), JoinStatus::Connected { route: Route::Direct, .. })
    })
    .await;
    round_trip(addr, b"directly").await;

    // A fresh key and a fresh code every time, unless the host keeps an identity.
    let another = host.host(target, HostOptions::default());
    assert_ne!(online(&another).await, code);

    // The guest leaves; then the host.
    drop(joining);
    until("the guest to be gone", || hosting.peers().is_empty()).await;
    let (joining, _) = joined(&guest, code).await;
    let start = Instant::now();
    drop(hosting);
    assert!(start.elapsed() < Duration::from_millis(500), "dropping does not block");
    let end = timeout(Duration::from_secs(5), joining.ended()).await.expect("told at once");
    assert_eq!(end, Error::HostGone);
    host.shut_down(Duration::from_secs(4));
    assert_eq!(refused(&guest, code).await, Error::CodeNotFound);
}

/// The table must know a guest by the time `accept` returns, every time, and also after a quick goodbye.
#[tokio::test(flavor = "multi_thread")]
async fn guests_are_never_mistaken_for_locals() {
    let server = serve(|_| {}).await;
    let lily = game(&server, "a", "1");
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let hosting = lily.host(listener.local_addr().unwrap(), HostOptions::default());
    let code = online(&hosting).await;
    let peers = lily.peers();
    let check = tokio::spawn(async move {
        for n in 0..40 {
            let (_, from) = listener.accept().await.unwrap();
            assert!(peers.get(from).is_some(), "connection {n}");
        }
    });
    let (_joining, addr) = joined(&lily, code).await;
    for _ in 0..40 {
        drop(TcpStream::connect(addr).await.unwrap());
    }
    timeout(Duration::from_secs(20), check).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_everything() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions { max_guests: 1, ..Default::default() });
    let code = online(&hosting).await;
    assert_eq!(refused(&game(&server, "b", "1"), code).await, Error::WrongGame);
    assert_eq!(refused(&game(&server, "a", "2"), code).await, Error::VersionMismatch { host: "1".into() });
    assert_eq!(refused(&lily, "0000-0000").await, Error::CodeNotFound);
    assert_eq!(lily.join("nonsense!", JoinOptions::default()).err(), Some(Error::BadCode));
    let _first = joined(&lily, code).await;
    assert_eq!(refused(&lily, code).await, Error::HostFull);

    // Another server on the same address, and none.
    let mut other = server.address("127.0.0.1");
    other.pins = vec![[1; 32]];
    let lily = |server| Lilypad::new(Config { server, game: "a".into(), version: "1".into() }).unwrap();
    assert_eq!(refused(&lily(other.clone()), code).await, Error::ServerNotTrusted);
    let hosting = lily(other.clone()).host(target, HostOptions::default());
    assert_eq!(hosting.online().await, Err(Error::ServerNotTrusted));
    other.pins.clear();
    assert_eq!(refused(&lily(other.clone()), code).await, Error::ServerNotTrusted, "no known authority");
    other.port = TcpListener::bind((LOCAL, 0)).await.unwrap().local_addr().unwrap().port();
    assert_eq!(refused(&lily(other.clone()), code).await, Error::ServerUnreachable);
    let nowhere = lily(other);
    let hosting = nowhere.host(target, HostOptions::default());
    until("a reason", || hosting.status() == HostStatus::Retrying(Error::ServerUnreachable)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dedicated_server_keeps_its_code() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let dir = std::env::temp_dir().join(format!("lilypad-test-{}", std::process::id()));
    let options = HostOptions { identity: Some(dir.join("deep/id")), ..Default::default() };
    let hosting = lily.host(target, options.clone());
    let code = online(&hosting).await;
    let (joining, _) = joined(&lily, code).await;
    drop(hosting);
    assert_eq!(joining.ended().await, Error::HostGone);
    let hosting = lily.host(target, options);
    assert_eq!(online(&hosting).await, code);
    round_trip(joined(&lily, code).await.1, b"again").await;
    std::fs::write(dir.join("bad"), "not a key").unwrap();
    let hosting = lily.host(target, HostOptions { identity: Some(dir.join("bad")), ..Default::default() });
    assert!(matches!(hosting.online().await, Err(Error::Local(_))));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Direct sessions do not notice that the server is gone, and codes are the same when it is back.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_restarts() {
    let server = serve(|_| {}).await;
    let port = server.local_addr().port();
    let (target, _) = echo().await;
    let (host, guest) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = host.host(target, HostOptions::default());
    let code = online(&hosting).await;
    // The session has to be direct both ways. The guest is a few milliseconds before the host. If the relay goes just
    // then, the host may have no way to answer until iroh finds another one, which takes a minute. Now and then iroh
    // leaves the host on the relay for that long even if nothing happens. Another guest gets another chance.
    let mut tries = 0;
    let (_joining, addr) = loop {
        let (joining, addr) = joined(&guest, code).await;
        if timeout(Duration::from_secs(10), settled(&hosting, &joining)).await.is_ok() {
            break (joining, addr);
        }
        tries += 1;
        assert!(tries < 3, "never direct both ways");
    };
    let mut open = TcpStream::connect(addr).await.unwrap();

    server.shut_down().await;
    until("the host to notice", || matches!(hosting.status(), HostStatus::Retrying(_))).await;
    assert_eq!(hosting.code(), Some(code));
    for n in 0..20u8 {
        open.write_all(&[n]).await.unwrap();
        assert_eq!(timeout(Duration::from_secs(2), open.read_u8()).await.unwrap().unwrap(), n);
        sleep(Duration::from_millis(50)).await;
    }
    round_trip(addr, b"a new connection").await;

    let server = start_again(port).await;
    until("the host to be back", || hosting.status() == HostStatus::Online).await;
    assert_eq!(hosting.code(), Some(code));
    let (_second, addr) = joined(&game(&server, "a", "1"), code).await;
    round_trip(addr, b"new guest").await;
    open.write_all(b"x").await.unwrap();
    assert_eq!(open.read_u8().await.unwrap(), b'x');
}

/// A host that is told so would believe to be online, and the next server would hear of it only 20 seconds later.
///
/// Needs a runtime with one thread: it lets this test go on between the arrival of the request and the answer.
#[tokio::test]
async fn nobody_is_registered_with_a_server_that_shuts_down() {
    let codes = std::env::temp_dir().join(format!("lilypad-closing-codes-{}", std::process::id()));
    let server = serve(|c| c.codes = Some(codes.clone())).await;
    let mut kept_alive = tls(&server).await;
    let register = || {
        let body = Register::new(&SecretKey::generate(), "a", "1", true, 0, unix_time());
        let body = serde_json::to_string(&body).unwrap();
        format!("POST {REGISTER} HTTP/1.1\r\nHost: a\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    };
    let mut buffer = [0; 4096];
    kept_alive.write_all(register().as_bytes()).await.unwrap();
    let n = kept_alive.read(&mut buffer).await.unwrap();
    assert!(buffer[..n].starts_with(b"HTTP/1.1 200"));

    kept_alive.write_all(register().as_bytes()).await.unwrap();
    // It is there, but the server has not looked yet.
    std::thread::sleep(Duration::from_millis(50));
    tokio::task::yield_now().await;
    server.shut_down().await;
    // No answer is as good. But on Linux the connection is known to live long enough for one, or this would test nothing.
    let n = kept_alive.read(&mut buffer).await.unwrap_or(0);
    let answer = std::str::from_utf8(&buffer[..n]).unwrap();
    assert!(answer.starts_with("HTTP/1.1 503") || (n == 0 && !cfg!(target_os = "linux")), "{answer:?}");
    // What 0.1 and 0.2 know is more than a reason to try again soon.
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    assert!(serde_json::from_str::<Refusal>(body).is_err(), "{body}");
    let kept = std::fs::read_to_string(&codes).unwrap();
    assert_eq!(kept.lines().count(), 1, "only the one that was confirmed");
    std::fs::remove_file(codes).unwrap();
}

/// For good: at first the two sides may choose different ways, and give up one that the other has just taken.
async fn settled(hosting: &Hosting, joining: &Joining) {
    let mut since = Instant::now();
    until("a direct route", || {
        let direct = matches!(joining.status(), JoinStatus::Connected { route: Route::Direct, .. })
            && hosting.peers().iter().all(|p| p.route == Route::Direct);
        if !direct {
            since = Instant::now();
        }
        since.elapsed() > Duration::from_secs(1)
    })
    .await;
}

/// Sends a byte every now and then over one connection, for as long as this value lives. Every answer has to come
/// within this time.
struct Playing(tokio::task::JoinHandle<()>);

impl Playing {
    async fn start(addr: SocketAddr, patience: Duration) -> Playing {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        Playing(tokio::spawn(async move {
            for n in (0..=255u8).cycle() {
                tcp.write_all(&[n]).await.unwrap();
                assert_eq!(timeout(patience, tcp.read_u8()).await.expect("no interruption").unwrap(), n);
                sleep(Duration::from_millis(50)).await;
            }
        }))
    }
    async fn stop(self) {
        // Long enough for another answer.
        sleep(Duration::from_millis(500)).await;
        assert!(!self.0.is_finished(), "{:?}", self.0.await);
        self.0.abort();
    }
}

/// Dedicated servers run for longer than a token for the relay is good. Iroh would go on with the first one for ever.
#[tokio::test(flavor = "multi_thread")]
async fn hosts_come_back_with_an_expired_token() {
    let server = serve(|c| c.limits.token_time = Duration::from_secs(6)).await;
    let port = server.local_addr().port();
    let (target, _) = echo().await;
    let (host, guest) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let start = Instant::now();
    let hosting = host.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let (joining, addr) = joined(&guest, code).await;
    settled(&hosting, &joining).await;
    let playing = Playing::start(addr, Duration::from_secs(2)).await;

    // Twice: the way back is there again the next time, and has a token of its own.
    let mut server = Some(server);
    for token_time in [6, 48 * 3600] {
        sleep(Duration::from_secs(8)).await;
        server.take().unwrap().shut_down().await;
        until("the host to notice", || matches!(hosting.status(), HostStatus::Retrying(_))).await;
        let again = start_changed(port, |c| c.limits.token_time = Duration::from_secs(token_time)).await;
        until("the host to be back", || hosting.status() == HostStatus::Online).await;
        assert_eq!(hosting.code(), Some(code));
        for relay_only in [false, true] {
            let joining = guest.join(&code.to_string(), JoinOptions { relay_only }).unwrap();
            let addr = timeout(Duration::from_secs(20), joining.connected()).await.unwrap().unwrap();
            round_trip(addr, b"new guest").await;
        }
        server = Some(again);
    }
    assert!(start.elapsed() > Duration::from_secs(16));
    playing.stop().await;
    assert!(matches!(joining.status(), JoinStatus::Connected { route: Route::Direct, .. }));
}

/// Only the host's token has expired. Its guest, whom it knows by the old way to the relay, is there on the new one.
#[tokio::test(flavor = "multi_thread")]
async fn relayed_guests_stay_when_the_host_needs_a_new_token() {
    let server = serve(|c| c.limits.token_time = Duration::from_secs(12)).await;
    let port = server.local_addr().port();
    let (target, _) = echo().await;
    let (host, guest) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let start = Instant::now();
    let hosting = host.host(target, HostOptions::default());
    let code = online(&hosting).await;
    // Proves that the relay knows the host as well, or closing it might miss a connection that is just coming in.
    joined(&guest, code).await;
    // The host gets back in with the token it has, and guests get better ones from now on.
    server.shut_down().await;
    until("the host to notice", || matches!(hosting.status(), HostStatus::Retrying(_))).await;
    let server = start_again(port).await;
    until("the host to be back", || hosting.status() == HostStatus::Online).await;
    assert!(start.elapsed() < Duration::from_secs(12), "too slow for this test");
    let joining = guest.join(&code.to_string(), JoinOptions { relay_only: true }).unwrap();
    let addr = timeout(Duration::from_secs(20), joining.connected()).await.unwrap().unwrap();
    let playing = Playing::start(addr, Duration::from_secs(20)).await;

    sleep(Duration::from_secs(14).saturating_sub(start.elapsed())).await;
    server.shut_down().await;
    until("the host to notice", || matches!(hosting.status(), HostStatus::Retrying(_))).await;
    let _server = start_again(port).await;
    until("the host to be back", || hosting.status() == HostStatus::Online).await;
    round_trip(addr, b"still inside").await;
    // Iroh gives up the old way after a minute.
    sleep(Duration::from_secs(70)).await;
    round_trip(addr, b"much later").await;
    playing.stop().await;
    assert_eq!(hosting.status(), HostStatus::Online);
    assert_eq!(hosting.peers().len(), 1);
}

/// The spare key takes over under a running dedicated server.
#[tokio::test(flavor = "multi_thread")]
async fn hosts_come_back_to_another_key() {
    let codes = std::env::temp_dir().join(format!("lilypad-swap-codes-{}", std::process::id()));
    let identity = std::env::temp_dir().join(format!("lilypad-swap-id-{}", std::process::id()));
    let server = serve(|c| c.codes = Some(codes.clone())).await;
    let port = server.local_addr().port();
    let spare = SecretKey::generate();
    let mut addr = server.address("127.0.0.1");
    addr.pins.push(*spare.public().as_bytes());
    let lily =
        || Lilypad::new(Config { server: addr.clone(), game: "a".into(), version: "1".into() }).unwrap();
    let (host, guest) = (lily(), lily());
    let (target, _) = echo().await;
    let hosting = host.host(target, HostOptions { identity: Some(identity.clone()), ..Default::default() });
    let code = online(&hosting).await;
    let (joining, at) = joined(&guest, code).await;
    settled(&hosting, &joining).await;
    let playing = Playing::start(at, Duration::from_secs(2)).await;

    server.shut_down().await;
    until("the host to notice", || matches!(hosting.status(), HostStatus::Retrying(_))).await;
    let server = start_changed(port, |c| {
        c.key = spare.clone();
        c.codes = Some(codes.clone());
    })
    .await;
    assert_eq!(server.address("127.0.0.1").pins, [*spare.public().as_bytes()]);
    until("the host to be back", || hosting.status() == HostStatus::Online).await;
    assert_eq!(hosting.code(), Some(code), "written down");
    for relay_only in [false, true] {
        let joining = guest.join(&code.to_string(), JoinOptions { relay_only }).unwrap();
        let addr = timeout(Duration::from_secs(20), joining.connected()).await.unwrap().unwrap();
        round_trip(addr, b"new guest").await;
        if !relay_only {
            settled(&hosting, &joining).await;
        }
    }
    playing.stop().await;
    assert!(matches!(joining.status(), JoinStatus::Connected { route: Route::Direct, .. }));
    drop(hosting);
    for file in [codes, identity] {
        std::fs::remove_file(file).unwrap();
    }
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    let step = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    };
    (0..len).map(step).collect()
}

/// Sends, says it is done, and still gets everything back, and the goodbye.
async fn bulk(addr: SocketAddr, seed: u64, len: usize) {
    let data = noise(seed, len);
    let (mut r, mut w) = TcpStream::connect(addr).await.unwrap().into_split();
    let copy = data.clone();
    tokio::spawn(async move {
        w.write_all(&copy).await.unwrap();
        w.shutdown().await.unwrap();
        w // Kept open: only the direction is closed.
    });
    let mut back = Vec::new();
    timeout(Duration::from_secs(60), r.read_to_end(&mut back)).await.expect("in time").unwrap();
    assert!(back.strip_suffix(b"bye") == Some(&data[..]), "{} bytes of {}", back.len(), len + 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_and_bulk_direct_and_relayed() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;
    for relay_only in [false, true] {
        let joining = lily.join(&code.to_string(), JoinOptions { relay_only }).unwrap();
        let addr = joining.connected().await.unwrap();
        // More at once than a guest may have open: the rest waits.
        let many: Vec<_> = (0..30).map(|n| tokio::spawn(bulk(addr, n, 20_000))).collect();
        for task in many {
            task.await.unwrap();
        }
        bulk(addr, 77, if relay_only { 1 << 20 } else { 16 << 20 }).await;
        if relay_only {
            assert!(matches!(joining.status(), JoinStatus::Connected { route: Route::Relayed, .. }));
        }
    }
}

/// Guests of a server on another address of this computer are known as well.
#[tokio::test(flavor = "multi_thread")]
async fn guests_are_known_on_other_addresses() {
    // The address of the way out, if this computer has one.
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    if probe.connect("192.0.2.1:9").is_err() {
        return;
    }
    let server = serve(|_| {}).await;
    let listener = TcpListener::bind((probe.local_addr().unwrap().ip(), 0)).await.unwrap();
    let lily = game(&server, "a", "1");
    let hosting = lily.host(listener.local_addr().unwrap(), HostOptions::default());
    let (_joining, addr) = joined(&lily, online(&hosting).await).await;
    let _guest = TcpStream::connect(addr).await.unwrap();
    let (_, from) = listener.accept().await.unwrap();
    assert_eq!(lily.peers().ip(from), hosting.peers()[0].stand_in_ip());
}

/// A slow reader slows down the writer instead of filling memory.
#[tokio::test(flavor = "multi_thread")]
async fn backpressure() {
    let server = serve(|_| {}).await;
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let lily = game(&server, "a", "1");
    let hosting = lily.host(listener.local_addr().unwrap(), HostOptions::default());
    let (_joining, addr) = joined(&lily, online(&hosting).await).await;
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let (_lazy, _) = listener.accept().await.unwrap();
    let mut sent = 0;
    while let Ok(n) = timeout(Duration::from_secs(1), tcp.write(&[0; 65536])).await {
        sent += n.unwrap();
        assert!(sent < 64 << 20, "it never stops");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn broken_connections_break_on_the_other_side() {
    let server = serve(|_| {}).await;
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let lily = game(&server, "a", "1");
    let hosting = lily.host(listener.local_addr().unwrap(), HostOptions::default());
    let (_joining, addr) = joined(&lily, online(&hosting).await).await;
    let reset = |r: std::io::Result<u8>| r.unwrap_err().kind() == std::io::ErrorKind::ConnectionReset;

    let mut guest = TcpStream::connect(addr).await.unwrap();
    let (host, _) = listener.accept().await.unwrap();
    host.set_zero_linger().unwrap();
    drop(host);
    assert!(reset(timeout(Duration::from_secs(5), guest.read_u8()).await.unwrap()));

    let guest = TcpStream::connect(addr).await.unwrap();
    let (mut host, _) = listener.accept().await.unwrap();
    guest.set_zero_linger().unwrap();
    drop(guest);
    assert!(reset(timeout(Duration::from_secs(5), host.read_u8()).await.unwrap()));

    // No game server at all.
    drop(listener);
    // The reset may come before `connect` returns, which then reports it.
    let attempt = async { TcpStream::connect(addr).await?.read_u8().await };
    let error = timeout(Duration::from_secs(5), attempt).await.unwrap().unwrap_err();
    assert_ne!(error.kind(), std::io::ErrorKind::ConnectionRefused, "the guest's side still listens");
}

/// What the game server says while closing still arrives.
#[tokio::test(flavor = "multi_thread")]
async fn last_words() {
    let server = serve(|_| {}).await;
    let lily = game(&server, "a", "1");
    for _ in 0..5 {
        let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let hosting = lily.host(listener.local_addr().unwrap(), HostOptions::default());
        let (_joining, addr) = joined(&lily, online(&hosting).await).await;
        let mut guest = TcpStream::connect(addr).await.unwrap();
        let (mut host, _) = listener.accept().await.unwrap();
        host.write_all(b"The host has gone home.").await.unwrap();
        drop((host, listener));
        drop(hosting);
        let mut text = String::new();
        timeout(Duration::from_secs(5), guest.read_to_string(&mut text)).await.unwrap().unwrap();
        assert_eq!(text, "The host has gone home.");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn guesses_are_limited() {
    let misses = Rate { burst: 3, every: Duration::from_secs(60) };
    let server = serve(|c| c.limits = Limits { misses, ..Default::default() }).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;
    for n in 0..3 {
        assert_eq!(refused(&lily, format!("0000-000{n}")).await, Error::CodeNotFound);
    }
    assert_eq!(refused(&lily, "0000-0009").await, Error::TooManyAttempts);
    assert_eq!(refused(&lily, code).await, Error::TooManyAttempts, "also when it is right");
}

/// Iroh endpoints that did not go through the directory get nothing from the relay.
#[tokio::test(flavor = "multi_thread")]
async fn the_relay_is_not_open() {
    let server = serve(|_| {}).await;
    let addr = server.local_addr();
    let url: RelayUrl = format!("https://{addr}").parse().unwrap();
    let stranger = |token: Option<&str>| {
        let mut relay = RelayConfig::new(url.clone(), Some(RelayQuicConfig::new(addr.port())));
        if let Some(t) = token {
            relay = relay.with_auth_token(t);
        }
        Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Custom(RelayMap::from_iter([relay])))
            .ca_tls_config(trusting())
            .bind()
    };
    for token in [None, Some("9999999999.00")] {
        let endpoint = stranger(token).await.unwrap();
        let mut relay = endpoint.home_relay_status();
        until("a refusal", || {
            let relay = iroh::Watcher::get(&mut relay);
            assert!(!relay.iter().any(|r| r.is_connected()));
            relay.iter().any(|r| r.auth_denied_reason() == Some("not admitted"))
        })
        .await;
        endpoint.close().await;
    }
}

#[derive(Debug)]
struct Anyone;

impl rustls::client::danger::ServerCertVerifier for Anyone {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer,
        _: &[rustls::pki_types::CertificateDer],
        _: &rustls::pki_types::ServerName,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        iroh_relay::tls::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// Trusts any server, for guests that are not the library's.
fn trusting() -> CaTlsConfig {
    CaTlsConfig::custom_server_cert_verifier(Arc::new(|_| Ok(Arc::new(Anyone))))
}

async fn tls(server: &Server) -> tokio_rustls::client::TlsStream<TcpStream> {
    let tls = trusting().client_config(iroh_relay::tls::default_provider()).unwrap();
    let tcp = TcpStream::connect(server.local_addr()).await.unwrap();
    let name = "lilypad.invalid".try_into().unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(tls)).connect(name, tcp).await.unwrap()
}

async fn post(server: &Server, path: &str, body: &impl serde::Serialize) -> String {
    let body = serde_json::to_string(body).unwrap();
    let mut tls = tls(server).await;
    let request = format!("POST {path} HTTP/1.0\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    tls.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    let _ = tls.read_to_string(&mut answer).await;
    answer.split_once("\r\n\r\n").unwrap().1.into()
}

/// One that connects directly if it can.
async fn raw_endpoint(
    server: &Server,
    key: SecretKey,
    token: &str,
    transport: QuicTransportConfig,
    accepts: &[u8],
) -> (Endpoint, RelayUrl) {
    let url: RelayUrl = format!("https://{}", server.local_addr()).parse().unwrap();
    let relay = RelayConfig::new(url.clone(), None).with_auth_token(token);
    let endpoint = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![accepts.to_vec()])
        .relay_mode(RelayMode::Custom(RelayMap::from_iter([relay])))
        .ca_tls_config(trusting())
        .transport_config(transport)
        .bind()
        .await
        .unwrap();
    (endpoint, url)
}

/// Knows the code and speaks the protocol, but does not have to be polite about it.
async fn raw_guest(
    server: &Server,
    code: Code,
    transport: QuicTransportConfig,
) -> (Endpoint, EndpointAddr, Vec<u8>) {
    let key = SecretKey::generate();
    let (guest, obeys_relay_only, knows_tag) = (key.public(), true, true);
    let ask = Join { guest, game: "a".into(), version: "1".into(), code, obeys_relay_only, knows_tag };
    let found: Found = serde_json::from_str(&post(server, JOIN, &ask).await).unwrap();
    let (endpoint, url) = raw_endpoint(server, key, &found.relay.token, transport, b"none").await;
    let host = EndpointAddr::new(found.host).with_relay_url(url);
    (endpoint, host, alpn(&found.host, found.relay_only, &code))
}

async fn stranger(server: &Server, code: Code, transport: QuicTransportConfig) -> (Endpoint, Connection) {
    let (endpoint, host, alpn) = raw_guest(server, code, transport).await;
    let connection = timeout(Duration::from_secs(20), endpoint.connect(host, &alpn)).await.unwrap().unwrap();
    (endpoint, connection)
}

/// Fails in the TLS handshake, as the host does not speak that protocol.
fn is_mute(attempt: Result<(), ConnectError>) -> bool {
    let Err(e) = attempt else { return false };
    let ConnectError::Connecting { source: ConnectingError::ConnectionError { source, .. }, .. } = &e else {
        panic!("{e:?}")
    };
    matches!(source, ConnectionError::ConnectionClosed(c) if c.error_code == TransportErrorCode::crypto(120))
}

/// Who knows the host's key, from an earlier session for example, but not the code gets nothing out of the host. The
/// relay lets them through: anybody can have a token, by joining a game of their own.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_code_the_host_gives_no_addresses() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let id = iroh::EndpointId::from_bytes(hosting.host_id().unwrap().as_bytes()).unwrap();
    let mine = lily.host(target, HostOptions::default());
    let my_code = online(&mine).await;

    let another = Code::from_hash(&[1; 32]);
    let mut strangers = Vec::new();
    for offers in [
        vec![OLD_ALPN.to_vec()],
        vec![OLD_ALPN.to_vec(), OLD_ALPN_RELAY_ONLY.to_vec(), b"h3".to_vec()],
        vec![alpn(&id, false, &another)],
        vec![alpn(&id, false, &my_code)],
        vec![alpn(&id, true, &code)],
        vec![b"lilypad/2 ".to_vec()],
        vec![b"x".to_vec()],
    ] {
        let (endpoint, mut host, _) = raw_guest(&server, my_code, QuicTransportConfig::default()).await;
        host.id = id;
        let options = ConnectOptions::new().with_additional_alpns(offers[1..].to_vec());
        let attempt = async { Ok(endpoint.connect_with_opts(host, &offers[0], options).await?.await?) };
        let attempt = timeout(Duration::from_secs(20), attempt).await.expect("a quick answer");
        assert!(is_mute(attempt.map(|_: Connection| ())), "{}", String::from_utf8_lossy(&offers[0]));
        strangers.push(endpoint);
    }

    // With the code there are some, and quickly.
    let (endpoint, _guest) = stranger(&server, code, QuicTransportConfig::default()).await;
    let knows = async |endpoint: &Endpoint| {
        endpoint.remote_info(id).await.is_some_and(|i| i.addrs().any(|a| a.addr().is_ip()))
    };
    let start = Instant::now();
    while !knows(&endpoint).await {
        assert!(start.elapsed() < Duration::from_secs(20), "this test sees no addresses at all");
        sleep(Duration::from_millis(20)).await;
    }
    sleep(start.elapsed() + Duration::from_secs(1)).await;
    for stranger in strangers {
        assert!(!knows(&stranger).await);
    }
    assert!(hosting.peers().is_empty());
}

/// From the moment the game asks for another code, the old one does not even get through the TLS handshake.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_code_changes_the_lock() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let old = online(&hosting).await;
    let (inside, addr) = joined(&lily, old).await;
    let mut late = Vec::new();
    for _ in 0..3 {
        late.push(raw_guest(&server, old, QuicTransportConfig::default()).await);
    }
    let mut knock = async || {
        let (endpoint, host, alpn) = late.pop().unwrap();
        timeout(Duration::from_secs(20), endpoint.connect(host, &alpn)).await.unwrap().map(drop)
    };
    assert!(knock().await.is_ok());
    hosting.new_code().unwrap();
    assert!(is_mute(knock().await));
    let new = online(&hosting).await;
    // At once: nobody sees a code that does not work.
    round_trip(joined(&lily, new).await.1, b"new").await;
    assert!(is_mute(knock().await));
    round_trip(addr, b"still inside").await;
    assert!(matches!(inside.status(), JoinStatus::Connected { .. }));
}

/// What a guest is told whose code has changed after the directory has answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_has_moved_on_looks_like_a_wrong_code() {
    let server = serve(|_| {}).await;
    let lily = game(&server, "a", "1");
    let key = SecretKey::generate();
    let register = Register::new(&key, "a", "1", false, 0, unix_time()).needs_tag();
    let r: Registered = serde_json::from_str(&post(&server, REGISTER, &register).await).unwrap();
    let lock = alpn(&key.public(), false, &Code::from_hash(&[1; 32]));
    let transport = QuicTransportConfig::default();
    let (endpoint, _) = raw_endpoint(&server, key, &r.relay.token, transport, &lock).await;
    timeout(Duration::from_secs(20), endpoint.online()).await.unwrap();
    let host = endpoint.clone();
    tokio::spawn(async move {
        while let Some(incoming) = host.accept().await {
            assert!(incoming.await.is_err());
        }
    });
    assert_eq!(refused(&lily, r.code).await, Error::CodeNotFound);
}

/// Only the server with one of the keys, wherever that is in the list.
#[tokio::test(flavor = "multi_thread")]
async fn several_pins() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let one = server.address("127.0.0.1");
    let spare = *SecretKey::generate().public().as_bytes();
    let with = |pins: Vec<[u8; 32]>| {
        // The way it gets into games.
        let server = lilypad::ServerAddr { pins, ..one.clone() }.to_string().parse().unwrap();
        Lilypad::new(Config { server, game: "a".into(), version: "1".into() }).unwrap()
    };
    let (home, away) = (with(vec![spare, one.pins[0]]), with(vec![one.pins[0], spare]));
    let hosting = home.host(target, HostOptions::default());
    let code = online(&hosting).await;
    round_trip(joined(&away, code).await.1, b"either").await;
    round_trip(joined(&game(&server, "a", "1"), code).await.1, b"just one").await;
    assert_eq!(refused(&with(vec![spare]), code).await, Error::ServerNotTrusted);
    assert_eq!(refused(&with(vec![spare, [1; 32]]), code).await, Error::ServerNotTrusted);
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_only_hosts_hide_everyone() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (home, away) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = home.host(target, HostOptions { relay_only: true, ..Default::default() });
    let code = online(&hosting).await;
    let (joining, addr) = joined(&away, code).await;
    assert_eq!(joining.relay_only(), Some(true));

    // Somebody else gets a direct connection meanwhile.
    let plain = home.host(target, HostOptions::default());
    let (direct, _) = joined(&away, online(&plain).await).await;
    assert_eq!(direct.relay_only(), Some(false));
    until("a direct route", || matches!(direct.status(), JoinStatus::Connected { route: Route::Direct, .. }))
        .await;
    round_trip(addr, b"around").await;
    assert!(matches!(joining.status(), JoinStatus::Connected { route: Route::Relayed, .. }));
    assert_eq!(hosting.peers()[0].route, Route::Relayed);

    // Guests from before 0.1.5, who would show their address, and from before 0.2.0.
    let ask = serde_json::json!({
        "guest": SecretKey::generate().public(), "game": "a", "version": "1", "code": code
    });
    let mut newer = ask.clone();
    newer["obeys_relay_only"] = true.into();
    for ask in [ask, newer] {
        let answer: Refusal = serde_json::from_str(&post(&server, JOIN, &ask).await).unwrap();
        assert!(matches!(answer, Refusal::Version { host } if host == NEWER));
    }

    // Even if the server sends them here, they do not get as far as telling it. Nor do guests with the right code who
    // have not been told that they have to hide.
    let (endpoint, host, right) = raw_guest(&server, code, QuicTransportConfig::default()).await;
    for wrong in [OLD_ALPN, OLD_ALPN_RELAY_ONLY, &alpn(&host.id, false, &code)] {
        // Every key gets one connection.
        let (endpoint, host, _) = raw_guest(&server, code, QuicTransportConfig::default()).await;
        assert!(is_mute(endpoint.connect(host, wrong).await.map(drop)));
    }
    timeout(Duration::from_secs(20), endpoint.connect(host, &right)).await.unwrap().unwrap();

    drop(hosting);
    timeout(Duration::from_secs(20), joining.ended()).await.unwrap();
    assert_eq!(joining.relay_only(), Some(true), "still known");
}

/// The other side may be curious: what do guests tell a host who wants to connect directly? These hosts are as before
/// 0.2.0, so this shows as well that new guests get to them.
#[tokio::test(flavor = "multi_thread")]
async fn guests_of_relay_only_hosts_have_no_addresses_to_give() {
    let server = serve(|_| {}).await;
    let lily = game(&server, "a", "1");
    for (relay_only, alpn) in [(false, OLD_ALPN), (true, OLD_ALPN_RELAY_ONLY)] {
        let key = SecretKey::generate();
        let register = Register::new(&key, "a", "1", false, 0, unix_time()).relay_only(&key, relay_only);
        let r: Registered = serde_json::from_str(&post(&server, REGISTER, &register).await).unwrap();
        let transport = QuicTransportConfig::default();
        let (endpoint, _) = raw_endpoint(&server, key, &r.relay.token, transport, alpn).await;
        timeout(Duration::from_secs(20), endpoint.online()).await.unwrap();
        let host = endpoint.clone();
        let welcome = tokio::spawn(async move {
            let guest = host.accept().await.unwrap().await.unwrap();
            let (mut send, _recv) = guest.accept_bi().await.unwrap();
            send.write_all(&[0]).await.unwrap();
            guest
        });
        let (joining, _) = joined(&lily, r.code).await;
        let guest = timeout(Duration::from_secs(20), welcome).await.unwrap().unwrap();
        let shown = async || {
            let info = endpoint.remote_info(guest.remote_id()).await.unwrap();
            info.addrs().any(|a| a.addr().is_ip())
        };
        if relay_only {
            sleep(Duration::from_secs(5)).await;
            assert!(!shown().await);
        } else {
            let start = Instant::now();
            while !shown().await {
                assert!(start.elapsed() < Duration::from_secs(40), "this test sees no addresses at all");
                sleep(Duration::from_millis(50)).await;
            }
        }
        assert_eq!(joining.relay_only(), Some(relay_only));
        endpoint.close().await;
    }
}

/// A guest that leaves no room for the host's welcome must not keep its place.
#[tokio::test(flavor = "multi_thread")]
async fn guests_that_do_not_listen_lose_their_place() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions { max_guests: 1, ..Default::default() });
    let code = online(&hosting).await;
    let deaf = QuicTransportConfig::builder().stream_receive_window(0u8.into()).build();
    let (_endpoint, connection) = stranger(&server, code, deaf).await;
    let (mut send, _recv) = connection.open_bi().await.unwrap();
    let hello = serde_json::json!({"code": code, "game": "a", "version": "1"});
    send.write_all(hello.to_string().as_bytes()).await.unwrap();
    send.finish().unwrap();
    until("the guest to have the place", || hosting.peers().len() == 1).await;
    until("the place to be free", || hosting.peers().is_empty()).await;
    timeout(Duration::from_secs(20), connection.closed()).await.expect("hung up");
    joined(&lily, code).await;

    // Those that say nothing at all are not kept either.
    let (_endpoint, connection) = stranger(&server, code, QuicTransportConfig::default()).await;
    timeout(Duration::from_secs(30), connection.closed()).await.expect("hung up");
}

#[tokio::test(flavor = "multi_thread")]
async fn kicked_guests_are_told_and_stay_out() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (lily, home) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = home.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let (ann, ann_at) = joined(&lily, code).await;
    let id = hosting.peers()[0].id;
    let (bob, bob_at) = joined(&lily, code).await;
    let bobs_id = hosting.peers().iter().map(|p| p.id).find(|i| *i != id).unwrap();
    let mut anns = TcpStream::connect(ann_at).await.unwrap();
    let mut bobs = TcpStream::connect(bob_at).await.unwrap();
    for tcp in [&mut anns, &mut bobs] {
        tcp.write_all(b"x").await.unwrap();
        assert_eq!(tcp.read_u8().await.unwrap(), b'x');
    }

    // The way to keep somebody out: a new code, and then the door.
    hosting.new_code().unwrap();
    assert_eq!(hosting.code(), None);
    assert!(hosting.kick(bobs_id));
    assert!(!hosting.kick(bobs_id), "gone already");
    assert_eq!(hosting.peers().iter().map(|p| p.id).collect::<Vec<_>>(), [id]);
    let end = timeout(Duration::from_secs(20), bob.ended()).await.unwrap();
    assert_eq!(end, Error::Kicked);
    assert!(timeout(Duration::from_secs(20), bobs.read_u8()).await.unwrap().is_err());

    let new = online(&hosting).await;
    assert_ne!(new, code);
    assert_eq!(hosting.code(), Some(new));
    assert_eq!(refused(&lily, code).await, Error::CodeNotFound);
    round_trip(joined(&lily, new).await.1, b"new").await;

    // Ann has not noticed any of it.
    anns.write_all(b"y").await.unwrap();
    assert_eq!(anns.read_u8().await.unwrap(), b'y');
    assert!(matches!(ann.status(), JoinStatus::Connected { .. }));
}

/// Who knows the host's key from before gets past the directory, but not past the host.
#[tokio::test(flavor = "multi_thread")]
async fn the_host_checks_the_code_itself() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let (_endpoint, connection) = stranger(&server, code, QuicTransportConfig::default()).await;
    hosting.new_code().unwrap();
    let hello = serde_json::json!({"code": code, "game": "a", "version": "1"});
    let (mut send, _recv) = connection.open_bi().await.unwrap();
    send.write_all(hello.to_string().as_bytes()).await.unwrap();
    send.finish().unwrap();
    let end = timeout(Duration::from_secs(20), connection.closed()).await.unwrap();
    let ConnectionError::ApplicationClosed(end) = end else { panic!("{end:?}") };
    assert_eq!(end.error_code, 5u8.into(), "wrong code");
    assert!(hosting.peers().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_can_close_their_doors() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let (_joining, addr) = joined(&lily, code).await;
    assert!(hosting.is_open());
    hosting.set_open(false);
    assert_eq!(refused(&lily, code).await, Error::HostNotOpen);
    assert_eq!((hosting.is_open(), hosting.status()), (false, HostStatus::Online));
    round_trip(addr, b"those inside play on").await;
    hosting.set_open(true);
    round_trip(joined(&lily, code).await.1, b"open again").await;
}

/// A code asked for while the server is away is there when it is back, and is the one after it.
#[tokio::test(flavor = "multi_thread")]
async fn new_codes_survive_a_restart() {
    let server = serve(|_| {}).await;
    let port = server.local_addr().port();
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let old = online(&hosting).await;
    // Proves that the relay knows the host as well, or closing it might miss a connection that is just coming in.
    joined(&lily, old).await;
    server.shut_down().await;
    hosting.new_code().unwrap();
    until("the host to notice", || matches!(hosting.status(), HostStatus::Retrying(_))).await;
    assert_eq!(hosting.code(), None);
    let server = start_again(port).await;
    let new = timeout(Duration::from_secs(40), hosting.online()).await.unwrap().unwrap();
    assert_ne!(new, old);
    assert_eq!(refused(&lily, old).await, Error::CodeNotFound);
    joined(&lily, new).await;
    server.shut_down().await;
    until("the host to notice", || matches!(hosting.status(), HostStatus::Retrying(_))).await;
    let _again = start_again(port).await;
    let same = timeout(Duration::from_secs(40), hosting.online()).await.unwrap().unwrap();
    assert_eq!(same, new);
}

/// When the program closes everything, what is left over says so.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_looks_alive_after_the_end() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (home, away) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = home.host(target, HostOptions::default());
    let (joining, _) = joined(&away, online(&hosting).await).await;
    away.shut_down(Duration::from_secs(20));
    home.shut_down(Duration::from_secs(20));
    assert!(matches!(joining.status(), JoinStatus::Ended(_)));
    assert!(matches!(hosting.status(), HostStatus::Failed(_)));
}

/// Both see the same key, whatever happens to the code.
#[tokio::test(flavor = "multi_thread")]
async fn both_sides_know_the_host() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (home, away) = (game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = home.host(target, HostOptions::default());
    let id = hosting.host_id().expect("at once");
    let code = online(&hosting).await;
    let early = away.join(&code.to_string(), JoinOptions::default()).unwrap();
    timeout(Duration::from_secs(20), early.connected()).await.unwrap().unwrap();
    assert_eq!(early.host_id(), Some(id));
    hosting.new_code().unwrap();
    let (late, _) = joined(&away, online(&hosting).await).await;
    assert_eq!([hosting.host_id(), early.host_id(), late.host_id()], [Some(id); 3]);
    drop(hosting);
    timeout(Duration::from_secs(20), late.ended()).await.unwrap();
    assert_eq!(late.host_id(), Some(id), "for a last message");
    // The next session has another one.
    assert_ne!(home.host(target, HostOptions::default()).host_id(), Some(id));

    // Not so with an identity file.
    let file = std::env::temp_dir().join(format!("lilypad-host-id-{}", std::process::id()));
    let options = HostOptions { identity: Some(file.clone()), ..Default::default() };
    let hosting = home.host(target, options.clone());
    let (joining, _) = joined(&away, online(&hosting).await).await;
    let id = hosting.host_id();
    assert!(id.is_some() && joining.host_id() == id);
    drop(hosting);
    let hosting = home.host(target, options);
    online(&hosting).await;
    assert_eq!(hosting.host_id(), id);
    std::fs::remove_file(file).unwrap();
}

/// Somebody who joins the real game and passes everything on gives themselves away. That is all that a dishonest
/// lilypad server could do as well.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_can_pose_as_the_host() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (home, middle, away) = (game(&server, "a", "1"), game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = home.host(target, HostOptions::default());
    let (_inside, addr) = joined(&middle, online(&hosting).await).await;
    let posing = middle.host(addr, HostOptions::default());
    let (joining, addr) = joined(&away, online(&posing).await).await;
    round_trip(addr, b"all the way to the real server").await;
    assert_ne!(joining.host_id(), hosting.host_id());
    assert_eq!(joining.host_id(), posing.host_id());
}

/// What docs/INTEGRATING.md recommends to games, against somebody in between and through all that is allowed.
#[tokio::test(flavor = "multi_thread")]
async fn signing_the_host_protects_a_seat() {
    type HostKey = Arc<Mutex<Option<[u8; 32]>>>;
    fn words(challenge: &[u8; 32], save: &[u8; 16], host: Option<&[u8; 32]>) -> Vec<u8> {
        const PURPOSE: &[u8] = b"test seat 1\0";
        let (by_code, key) = match host {
            Some(key) => (1, key),
            None => (0, &[0; 32]),
        };
        [PURPOSE, &7u32.to_le_bytes(), challenge, save, &[by_code], key].concat()
    }
    const SAVE: [u8; 16] = [3; 16];
    let player = SecretKey::generate();
    let seat = player.public();

    // The game server: greets, and answers with 1 if the signature is right.
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let target = listener.local_addr().unwrap();
    let here: HostKey = Arc::default();
    let now = here.clone();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let host = *now.lock().unwrap();
            tokio::spawn(async move {
                let challenge = *SecretKey::generate().public().as_bytes();
                tcp.write_all(&challenge).await?;
                let mut signature = [0; 64];
                tcp.read_exact(&mut signature).await?;
                let signature = iroh::Signature::from_bytes(&signature);
                let words = host.map(|h| words(&challenge, &SAVE, Some(&h)));
                let right = words.is_some_and(|w| seat.verify(&w, &signature).is_ok());
                tcp.write_all(&[right.into()]).await
            });
        }
    });
    let sign_in = async |addr: SocketAddr, host: Option<lilypad::HostId>| {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let mut challenge = [0; 32];
        tcp.read_exact(&mut challenge).await.unwrap();
        let signature = player.sign(&words(&challenge, &SAVE, host.as_ref().map(|h| h.as_bytes())));
        tcp.write_all(&signature.to_bytes()).await.unwrap();
        tcp.read_u8().await.unwrap() == 1
    };

    let server = serve(|_| {}).await;
    let (a, b, c) = (game(&server, "a", "1"), game(&server, "a", "1"), game(&server, "a", "1"));
    let hosting = a.host(target, HostOptions::default());
    *here.lock().unwrap() = hosting.host_id().map(|h| *h.as_bytes());
    let code = online(&hosting).await;
    let (joining, addr) = joined(&c, code).await;
    assert!(sign_in(addr, joining.host_id()).await);
    assert!(!sign_in(addr, None).await, "as if by address");

    let (_inside, inside_at) = joined(&b, code).await;
    let posing = b.host(inside_at, HostOptions::default());
    let (fooled, fooled_at) = joined(&c, online(&posing).await).await;
    assert!(!sign_in(fooled_at, fooled.host_id()).await, "passed on");

    hosting.new_code().unwrap();
    assert!(sign_in(addr, joining.host_id()).await, "reconnecting from inside");
    online(&hosting).await;
    drop(hosting);
    let hosting = a.host(target, HostOptions::default());
    *here.lock().unwrap() = hosting.host_id().map(|h| *h.as_bytes());
    let (again, addr) = joined(&c, online(&hosting).await).await;
    assert!(sign_in(addr, again.host_id()).await, "the next session");
    assert!(!sign_in(addr, joining.host_id()).await, "with the key of the one before");
}

/// Whether there is still something to wait for or not.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_starts_after_the_end() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let (joining, _) = joined(&game(&server, "a", "1"), code).await;
    let own = lily.join(&code.to_string(), JoinOptions::default()).unwrap();
    // Not even time for a goodbye.
    lily.shut_down(Duration::ZERO);
    assert!(matches!(hosting.status(), HostStatus::Failed(_)));
    assert_eq!(hosting.code(), None);
    assert!(hosting.online().await.is_err() && hosting.new_code().is_err());
    assert!(matches!(own.status(), JoinStatus::Ended(_)));
    assert_eq!(timeout(Duration::from_secs(20), joining.ended()).await.unwrap(), Error::HostGone);

    let file = std::env::temp_dir().join(format!("lilypad-too-late-{}", std::process::id()));
    for identity in [None, Some(file.clone())] {
        let late = lily.host(target, HostOptions { identity, ..Default::default() });
        assert!(matches!(late.status(), HostStatus::Failed(_)));
        assert!(timeout(Duration::from_secs(20), late.online()).await.unwrap().is_err());
    }
    let _ = std::fs::remove_file(file);
    let late = lily.join(&code.to_string(), JoinOptions::default()).unwrap();
    assert!(matches!(late.status(), JoinStatus::Ended(_)));
    assert!(timeout(Duration::from_secs(20), late.connected()).await.unwrap().is_err());
    timeout(Duration::from_secs(20), late.ended()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn without_asking_the_router() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    lily.set_port_mapping(false);
    let hosting = lily.host(target, HostOptions::default());
    let (joining, addr) = joined(&lily, online(&hosting).await).await;
    round_trip(addr, b"hello").await;
    until("a direct route", || {
        matches!(joining.status(), JoinStatus::Connected { route: Route::Direct, .. })
    })
    .await;
}

/// Those who had the code once still know the way to the host. They must not keep others from coming in.
#[tokio::test(flavor = "multi_thread")]
async fn silent_strangers_do_not_block_the_door() {
    // All of them have the same address here, and quick computers would run into the limit for one.
    let server = serve(|c| {
        c.limits.requests.burst = 1000;
        c.limits.joins.burst = 1000;
    })
    .await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;

    // More keys than may wait at a time, and one that tries again and again.
    let mut silent = Vec::new();
    for _ in 0..36 {
        silent.push(raw_guest(&server, code, QuicTransportConfig::default()).await);
    }
    let mut knocking = tokio::task::JoinSet::new();
    let (tell, mut said) = tokio::sync::mpsc::unbounded_channel();
    for n in 0..76 {
        let (endpoint, host, alpn) = silent[n.min(35)].clone();
        let tell = tell.clone();
        knocking.spawn(async move {
            loop {
                let connection = endpoint.connect(host.clone(), &alpn).await;
                let _ = tell.send(());
                match connection {
                    Ok(c) => drop(c.closed().await),
                    Err(_) => sleep(Duration::from_millis(50)).await,
                }
            }
        });
    }
    for _ in 0..60 {
        timeout(Duration::from_secs(20), said.recv()).await.expect("knocking");
    }
    hosting.new_code().unwrap();
    let new = online(&hosting).await;
    for _ in 0..5 {
        round_trip(joined(&lily, new).await.1, b"in").await;
    }
    assert!(hosting.peers().len() <= 5);
}

/// Passes on TCP connections. Once `stalled`, new ones and the first one, which is the directory's, get no answer.
async fn slow_road(to: SocketAddr, stalled: tokio::sync::watch::Receiver<bool>) -> SocketAddr {
    let listener = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut first = true;
        while let Ok((mut near, _)) = listener.accept().await {
            let mut stalled = stalled.clone();
            let directory = std::mem::take(&mut first);
            tokio::spawn(async move {
                stalled.wait_for(|s| !s).await.unwrap();
                let mut far = TcpStream::connect(to).await.unwrap();
                let stall = async {
                    if !directory || stalled.wait_for(|s| *s).await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut near, &mut far) => return,
                    _ = stall => {}
                }
                let _ = stalled.wait_for(|s| !s).await;
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn guests_come_in_while_the_directory_is_slow() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (stall, stalled) = tokio::sync::watch::channel(false);
    let mut slow = server.address("127.0.0.1");
    slow.port = slow_road(server.local_addr(), stalled).await.port();
    let lily = Lilypad::new(Config { server: slow, game: "a".into(), version: "1".into() }).unwrap();
    let hosting = lily.host(target, HostOptions::default());
    online(&hosting).await;
    // Asks for a registration at once, and gives up on it after some seconds.
    stall.send_replace(true);
    hosting.new_code().unwrap();
    assert_eq!(hosting.status(), HostStatus::Starting);
    // Even those with a wrong code get an answer, which is that there is none at the moment.
    let id = hosting.host_id().unwrap();
    let mine = game(&server, "a", "1");
    let other = mine.host(target, HostOptions::default());
    let (endpoint, mut host, alpn) =
        raw_guest(&server, online(&other).await, QuicTransportConfig::default()).await;
    host.id = iroh::EndpointId::from_bytes(id.as_bytes()).unwrap();
    let attempt = timeout(Duration::from_secs(3), endpoint.connect(host, &alpn)).await.expect("at once");
    assert!(is_mute(attempt.map(drop)));
    assert_eq!(hosting.status(), HostStatus::Starting, "the registration is still on its way");
    stall.send_replace(false);
    round_trip(joined(&mine, online(&hosting).await).await.1, b"back").await;
}

/// A guest whose program is gone from one moment to the next: nobody says goodbye.
fn crash_as_a_guest(server: &Server, code: Code) {
    let crash = || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let guest = runtime.block_on(async {
            let (endpoint, connection) = stranger(server, code, QuicTransportConfig::default()).await;
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            let hello = serde_json::json!({"code": code, "game": "a", "version": "1"});
            send.write_all(hello.to_string().as_bytes()).await.unwrap();
            send.finish().unwrap();
            recv.read_exact(&mut [0]).await.unwrap();
            (endpoint, connection)
        });
        runtime.shutdown_background();
        std::mem::forget(guest);
    };
    tokio::task::block_in_place(|| std::thread::scope(|s| s.spawn(crash).join().unwrap()));
}

/// Friends whose game has crashed get back into a full game before the lost connection times out.
#[tokio::test(flavor = "multi_thread")]
async fn a_crashed_guest_makes_room() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions { max_guests: 2, ..Default::default() });
    let code = online(&hosting).await;
    let (idle, addr) = joined(&lily, code).await;
    crash_as_a_guest(&server, code);
    assert_eq!(hosting.peers().len(), 2);
    let back = loop {
        assert_eq!(hosting.peers().len(), 2, "it only timed out");
        let joining = lily.join(&code.to_string(), JoinOptions::default()).unwrap();
        match timeout(Duration::from_secs(20), joining.connected()).await.expect("in time") {
            Ok(_) => break joining,
            Err(e) => assert_eq!(e, Error::HostFull),
        }
        sleep(Duration::from_millis(500)).await;
    };
    assert_eq!(hosting.peers().len(), 2);
    round_trip(addr, b"not the one who only said nothing").await;

    // Those who say nothing are left alone, however often somebody knocks.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        assert_eq!(refused(&lily, code).await, Error::HostFull);
        sleep(Duration::from_secs(1)).await;
    }
    for joining in [idle, back] {
        assert!(matches!(joining.status(), JoinStatus::Connected { .. }));
    }
}

/// On a thread of a runtime, where blocking on another one is not allowed.
#[tokio::test]
async fn shutting_down_works_anywhere_and_twice() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    online(&hosting).await;
    lily.shut_down(Duration::from_millis(1));
    lily.shut_down(Duration::from_millis(500));
    lily.shut_down(Duration::from_millis(500));
    drop(lily);
    let late = game(&server, "a", "1");
    late.shut_down(Duration::from_secs(1));
    let hosting = late.host(target, HostOptions::default());
    let joining = late.join("0000-0000", JoinOptions::default()).unwrap();
    let soon = Duration::from_secs(20);
    assert!(timeout(soon, hosting.online()).await.unwrap().is_err());
    assert!(timeout(soon, joining.connected()).await.unwrap().is_err());
    timeout(soon, joining.ended()).await.unwrap();
}

/// Joins and does nothing more.
#[tokio::test(flavor = "multi_thread")]
async fn guests_who_never_play_are_let_go() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (home, away) = (game(&server, "a", "1"), game(&server, "a", "1"));
    home.set_patience(5, 15);
    let hosting = home.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let (idle, _) = joined(&away, code).await;
    let (slow, addr) = joined(&away, code).await;
    sleep(Duration::from_secs(4)).await;
    round_trip(addr, b"at last").await;
    assert_eq!(timeout(Duration::from_secs(40), idle.ended()).await.expect("let go"), Error::NotUsed);
    // Whoever has played may take a break, for longer than that.
    sleep(Duration::from_secs(20)).await;
    assert_eq!(hosting.peers().len(), 1);
    assert!(matches!(slow.status(), JoinStatus::Connected { .. }));
    round_trip(addr, b"back").await;
}

/// Only if somebody else wants the place, those without a connection to the game have to go sooner.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_game_prefers_those_who_play() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let (home, away) = (game(&server, "a", "1"), game(&server, "a", "1"));
    home.set_patience(5, 100_000);
    let hosting = home.host(target, HostOptions { max_guests: 2, ..Default::default() });
    let code = online(&hosting).await;
    let (plays, addr) = joined(&away, code).await;
    let mut game = TcpStream::connect(addr).await.unwrap();
    game.write_all(b"x").await.unwrap();
    assert_eq!(game.read_u8().await.unwrap(), b'x');
    let (idle, _) = joined(&away, code).await;
    // Nobody else wants in.
    sleep(Duration::from_secs(8)).await;
    assert_eq!(hosting.peers().len(), 2);
    let (_new, addr) = joined(&away, code).await;
    let _new_plays = TcpStream::connect(addr).await.unwrap();
    assert_eq!(timeout(Duration::from_secs(20), idle.ended()).await.unwrap(), Error::NotUsed);
    game.write_all(b"y").await.unwrap();
    assert_eq!(game.read_u8().await.unwrap(), b'y');
    // Both play now, one of them without saying anything.
    sleep(Duration::from_secs(8)).await;
    assert_eq!(refused(&away, code).await, Error::HostFull);
    assert!(matches!(plays.status(), JoinStatus::Connected { .. }));
}

async fn http(addr: SocketAddr, request: String) -> String {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut text = String::new();
    let _ = timeout(Duration::from_secs(5), tcp.read_to_string(&mut text)).await.unwrap();
    text
}

#[tokio::test(flavor = "multi_thread")]
async fn status_without_tls() {
    let requests = Rate { burst: 5, every: Duration::from_secs(60) };
    let server = serve(|c| c.limits.requests = requests).await;
    let get = |path: &str| http(server.local_addr(), format!("GET {path} HTTP/1.0\r\n\r\n"));
    let text = get("/status").await;
    assert!(text.starts_with("HTTP/1.0 200"), "{text}");
    assert!(text.contains("cache-control: no-store"));
    let version = env!("CARGO_PKG_VERSION");
    let body = text.split_once("\r\n\r\n").unwrap().1;
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"service": "lilypad", "status": "ok", "full": false, "version": version})
    );
    assert!(get("/healthz").await.starts_with("HTTP/1.0 200"));
    // Nothing else without TLS.
    assert!(get("/relay").await.starts_with("HTTP/1.0 400"));
    assert!(get("/ping").await.starts_with("HTTP/1.0 400"));
    assert!(get("/").await.starts_with("HTTP/1.0 400"));
    assert!(get("/status").await.starts_with("HTTP/1.0 429"));
}

/// Behind a proxy the address in the last place of the header counts.
#[tokio::test(flavor = "multi_thread")]
async fn behind_a_proxy() {
    let requests = Rate { burst: 2, every: Duration::from_secs(60) };
    let server = serve(|c| {
        c.tls = lilypad_server::Tls::BehindProxy;
        c.limits.requests = requests;
    })
    .await;
    assert!(server.address("lily.example.net").pins.is_empty());
    let ask = |via: &str| {
        http(server.local_addr(), format!("GET /status HTTP/1.0\r\nX-Forwarded-For: {via}\r\n\r\n"))
    };
    assert!(ask("192.0.2.1").await.starts_with("HTTP/1.0 200"));
    assert!(ask("198.51.100.1, 192.0.2.1").await.starts_with("HTTP/1.0 200"));
    assert!(ask("198.51.100.2, 192.0.2.1").await.starts_with("HTTP/1.0 429"));
    // A proxy may add a line of its own instead.
    let two = "198.51.100.3\r\nX-Forwarded-For: 198.51.100.4, 192.0.2.1";
    assert!(ask(two).await.starts_with("HTTP/1.0 429"));
    assert!(ask("192.0.2.2").await.starts_with("HTTP/1.0 200"));
    assert!(http(server.local_addr(), "GET /ping HTTP/1.0\r\n\r\n".into()).await.starts_with("HTTP/1.0 200"));
}

/// Being full keeps newcomers out, and nothing else: no monitor should restart the server for it.
#[tokio::test(flavor = "multi_thread")]
async fn full_is_not_broken() {
    let server = serve(|c| c.limits.hosts = 1).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let code = online(&hosting).await;
    let text = http(server.local_addr(), "GET /status HTTP/1.0\r\n\r\n".into()).await;
    assert!(text.starts_with("HTTP/1.0 200"), "{text}");
    assert!(text.contains(r#""full":true"#) && text.contains(r#""status":"ok""#), "{text}");
    round_trip(joined(&lily, code).await.1, b"hello").await;
}

/// The relay takes no more connections than its budget has room for, however many there may be otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_small_budget_is_for_few() {
    let server = serve(|c| c.budget.total = 2 * 1024).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosts = [(); 2].map(|()| lily.host(target, HostOptions::default()));
    for hosting in &hosts {
        online(hosting).await;
    }
    let text = http(server.local_addr(), "GET /status HTTP/1.0\r\n\r\n".into()).await;
    assert!(text.starts_with("HTTP/1.0 200") && text.contains(r#""full":true"#), "{text}");

    let key = SecretKey::generate();
    let register = Register::new(&key, "a", "1", false, 0, unix_time());
    let r: Registered = serde_json::from_str(&post(&server, REGISTER, &register).await).unwrap();
    let transport = QuicTransportConfig::default();
    let (endpoint, _) = raw_endpoint(&server, key, &r.relay.token, transport, b"none").await;
    let mut relay = endpoint.home_relay_status();
    until("a refusal", || {
        let relay = iroh::Watcher::get(&mut relay);
        assert!(!relay.iter().any(|r| r.is_connected()));
        relay.iter().any(|r| r.auth_denied_reason() == Some("full"))
    })
    .await;
    // There is room when somebody leaves.
    drop(hosts);
    timeout(Duration::from_secs(30), endpoint.online()).await.unwrap();
}

/// Without TLS there is an answer, and then the connection is over.
#[tokio::test(flavor = "multi_thread")]
async fn plain_connections_do_not_stay() {
    let server = serve(|_| {}).await;
    let request = "GET /status HTTP/1.1\r\nHost: a\r\n\r\n";
    let text = http(server.local_addr(), request.repeat(2)).await;
    assert_eq!(text.matches("HTTP/1.1 200").count(), 1, "{text}");
    // Nor do those that never finish a request.
    let start = Instant::now();
    let mut tcp = TcpStream::connect(server.local_addr()).await.unwrap();
    tcp.write_all(b"GET /status").await.unwrap();
    let _ = timeout(Duration::from_secs(20), tcp.read_to_end(&mut Vec::new())).await.expect("in time");
    assert!(start.elapsed() > Duration::from_secs(5));
}

/// Whoever asks for the relay and then says nothing still takes a place, until the server has had enough.
#[tokio::test(flavor = "multi_thread")]
async fn relay_handshakes_are_counted() {
    let server = serve(|c| {
        c.tls = lilypad_server::Tls::BehindProxy;
        c.connections = 2;
    })
    .await;
    let addr = server.local_addr();
    let request = "GET /relay HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
        Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
        Sec-WebSocket-Protocol: iroh-relay-v1, iroh-relay-v2\r\n\r\n";
    let mut open = Vec::new();
    for _ in 0..2 {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(request.as_bytes()).await.unwrap();
        let mut answer = [0; 12];
        tcp.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 101");
        open.push(tcp);
    }
    sleep(Duration::from_millis(500)).await;
    let answers = async || {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let mut text = String::new();
        let _ = tcp.write_all(b"GET /ping HTTP/1.0\r\n\r\n").await;
        let _ = tcp.read_to_string(&mut text).await;
        text.starts_with("HTTP/1.0 200")
    };
    assert!(!answers().await, "no place left");
    let start = Instant::now();
    while !answers().await {
        assert!(start.elapsed() < Duration::from_secs(20), "still taken");
        sleep(Duration::from_millis(200)).await;
    }
}

/// Behind a proxy TCP may be for this computer only, but UDP comes from outside.
#[tokio::test(flavor = "multi_thread")]
async fn udp_has_an_address_of_its_own() {
    let elsewhere = Ipv4Addr::new(127, 0, 0, 2);
    if std::net::UdpSocket::bind((elsewhere, 0)).is_err() {
        return;
    }
    let server = serve(|c| c.udp_bind = Some(elsewhere.into())).await;
    let port = server.local_addr().port();
    assert!(std::net::UdpSocket::bind((LOCAL, port)).is_ok());
    assert!(std::net::UdpSocket::bind((elsewhere, port)).is_err());
}

/// Works beside a game that uses rustls its own way, and leaves the process default alone.
#[tokio::test(flavor = "multi_thread")]
async fn leaves_the_crypto_provider_alone() {
    let server = serve(|_| {}).await;
    let (target, _) = echo().await;
    let lily = game(&server, "a", "1");
    let hosting = lily.host(target, HostOptions::default());
    let (_joining, addr) = joined(&lily, online(&hosting).await).await;
    round_trip(addr, b"hello").await;
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}
