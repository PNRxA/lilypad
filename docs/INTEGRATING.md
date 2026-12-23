# Putting a game online with Lilypad

For a game with a Godot client and a Rust server that speaks WebSocket. The wire protocol does not change: Lilypad
carries the TCP connections. What there is to do:

1. [Add the library](#1-the-library)
2. [Know the server address](#2-the-server-address), which may be unset
3. [Host](#3-hosting) from inside the client, on a listener of its own
4. [Tell guests from the player at this computer](#4-guests-are-not-local) — **security, not optional**
5. [Join by code](#5-joining)
6. [Do not trust a joined game as "local"](#6-a-joined-game-is-not-local) — **security, not optional**
7. [Dedicated servers](#7-dedicated-servers)
8. [Test](#8-testing), including the [required tests](#required-tests)

Then see [your game](#each-game). Joining by address and LAN play stay as they are.

## 1. The library

```toml
lilypad = { git = "https://github.com/PNRxA/lilypad", tag = "v0.1.1" }
```

* It runs on two threads of its own. Every call returns at once, so it can be used from `_process`.
* It uses rustls 0.23 with `ring`, passes its provider explicitly, and does not touch the process-wide default. If your
  code relies on rustls picking `ring` by itself, that keeps working: no feature for another provider is turned on.
* It adds roughly 15 MB to a release build of the client library on Linux (about 6 MB zipped).
* Rust 1.91 or later. Linux, Windows, macOS.

## 2. The server address

One text such as `lily.example.net:5459/bu3auhhf…`, from the owner of the server. It is no secret
and may be logged and shown (`Debug` and `Display` print all of it): who has it can use the server for games of their
own, within its limits, and nothing else. Set it in the release workflow, not in the source, so that local builds and
tests never use the real server. In this order:

1. `LILYPAD_SERVER` in the environment at run time,
2. the player's settings, if you offer that,
3. `option_env!("LILYPAD_SERVER")`, set in the release workflow where the client is compiled:
   `LILYPAD_SERVER: ${{ vars.LILYPAD_SERVER || 'the address' }}`.

```rust
fn server_address() -> Option<String> {
    let set = |s: String| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    std::env::var("LILYPAD_SERVER").ok().and_then(set)
        .or_else(|| option_env!("LILYPAD_SERVER").map(String::from).and_then(set))
}
```

**Empty or missing means that online play is not set up.** Then hide "Host online" and "Join with code", or grey them
out with "Online play is not set up in this build". Everything else has to work. In a workflow an unset variable
arrives as an empty text, hence the filter.

```rust
let lily = Lilypad::new(Config {
    server: address.parse()?,              // Error::BadServerAddress
    game: "tumblefire".into(),             // a-z 0-9 - _ . and never changed again
    version: PROTOCOL_VERSION.to_string(), // what has to be equal on both sides
})?;
```

Make one when it is first needed and keep it for the rest of the program. `version` is your network protocol version, not
the release: players with another one are told before they connect. If your handshake also compares a hash of the
content, leave that where it is.

## 3. Hosting

Start the embedded server on a loopback port, then put it online:

```rust
let hosting = lily.host(guest_listener_addr, HostOptions { max_guests: 7, ..Default::default() });
```

`max_guests` counts computers without the host's own. Every frame, or a few times per second:

| `hosting.status()` | Show |
| --- | --- |
| `Starting` | "Going online…"; also while a new code is on its way |
| `Online` | the code, large, with a copy button: `hosting.code()` |
| `Retrying(e)` | `e` and "Trying again…". The code stays valid; guests who are connected directly play on |
| `Failed(e)` | `e`. It has given up. The game itself goes on; offer LAN play |

Errors are sentences for players: `e.to_string()`. `hosting.peers()` lists guests with `route` (`Direct`, `Relayed`)
and `ping`.

* **The code is new every time**, so an old code lets nobody in. That is what you want inside a game: leave
  `identity` alone.
* **Closing:** stop the game server first, so its goodbye still reaches the guests, then drop `hosting`. When the
  program ends, call `lily.shut_down(Duration::from_millis(500))` last; without it guests wait for a timeout of some
  30 seconds. (Dropping alone is enough while the program goes on.)
* **Addresses:** host and guest learn each other's IP addresses, not only the public one but **those of all network
  interfaces, the local network and VPNs included**, whether the connection ends up direct or relayed. The host's are
  sent as soon as somebody with the code connects. `relay_only: true` keeps a player's own ones from the other side, and
  is slower. It does not keep the other side from sending theirs. Offer it as "Hide my IP address".

### Removing guests

| | |
| --- | --- |
| `hosting.kick(id)` | Ends this guest's connection. They see `Error::Kicked`: "The host removed you from the game." |
| `hosting.set_open(false)` | Nobody new comes in; newcomers see `Error::HostNotOpen`. Those inside play on, but cannot come back if they lose their connection. `set_open(true)` opens again |
| `hosting.new_code()?` | From this moment the old code lets nobody in; those inside play on. `code()` is `None` and `status()` is `Starting` until the new one is there, usually well under a second |

`id` is `Peer::id`, from `hosting.peers()` or, for the connection of a certain player, from `peers.get(addr)` when it was
accepted: remember it with the player.

**A ban is a new code and then a kick**, in this order:

```rust
hosting.new_code()?;
hosting.kick(id);
```

A kick alone lasts until they type the code again. Do not keep lists of banned `PeerId`s or `guest_ip`s: both are new
every time somebody joins, so a list keeps out nobody. If your game has lasting player identities, ban those as well.

`new_code()` returns an error at once, and leaves everything as it was, in two cases:

* `Error::CodeIsPermanent`: hosts with an `identity` file. A dedicated server bans by what the game knows about players, or
  gets another identity file and with it another code for everybody.
* `Error::ServerTooOld`: **the lilypad server has to be 0.1.1 or later for this.** Kicking and closing work with any.
  Then say that the code stays, kick, and offer `set_open(false)`.

The server allows some 20 new codes at once and then one every 10 seconds. Guests with version 0.1.0 of the library are
told "The host has closed the game or lost their connection" when they are kicked or find the doors closed.

## 4. Guests are not local

**The game server sees every guest as coming from 127.0.0.1.** Each of the games exempts loopback from limits, and
some give it special rights. Without this step a stranger with a code is treated like the player at this computer.

**Give guests a listener of their own** on `127.0.0.1:0` that only Lilypad is told about, and use the address that
`PeerTable::guest_ip` returns in place of the real one, for everything:

```rust
/// Turns the address a connection comes from into the one for limits and trust.
pub type Who = Arc<dyn Fn(SocketAddr) -> IpAddr + Send + Sync>;

// Server crate, right after accept(), before anything looks at the address:
let ip = who(addr).to_canonical();

// Client crate:
let local: Who = Arc::new(|addr| addr.ip());      // for the player's own listener, and LAN
let peers = lily.peers();
let guests: Who = Arc::new(move |addr| peers.guest_ip(addr)); // for the listener given to lily.host()
```

With a function the server crate does not need Lilypad.

> [!CAUTION]
> **Never trust `X-Forwarded-For` or similar headers on the guests' listener, even if the server trusts them on its normal
> port.** A dedicated server behind a reverse proxy (`trust_proxy`, `--trusted-proxy`) takes the player's address from
> that header. Lilypad is no such proxy: it passes on what the guest sends. A guest who sends `X-Forwarded-For: 127.0.0.1`
> would then be local after all, or have a new address for every connection. Make the setting belong to the
> listener, not to the server, with "no" for this one, whatever the configuration says.

* `guest_ip` returns an address from 2001:db8::/32, which exists nowhere: another /64 for every guest, the same for all
  connections of one guest. Existing limits per address work with it. It is random, so guests cannot choose or work out
  theirs or anybody's, and it is never loopback, private or link-local.
* **It fails closed.** A connection that nobody knows, because of a bug or because some other program on this computer
  found the port, gets an address that all unknown ones share. It is never loopback.
* `peers.ip(addr)` is for when one listener has to serve both: it returns `addr.ip()` for connections it does not know.
  That is right for the local player, and wrong for a guest it fails to recognise, for example if you pass
  the table of another `Lilypad`. Prefer two listeners.
* Call it when `accept` returns, not later. The table knows the guest by then, always; it forgets 10 minutes after the
  connection has ended.
* `peers.get(addr)` returns the `Peer`: `id` (stays the same while that guest is connected), `route` and `ping`.

Lilypad has limits itself: 16 connections at once and 5 new ones per second for each guest, and `max_guests`.

## 5. Joining

```rust
match lily.join(&typed, JoinOptions::default()) {
    Err(e) => show(e),        // Error::BadCode: typed wrong, nobody was asked
    Ok(j) => joining = Some(j),
}
```

| `joining.status()` | Do |
| --- | --- |
| `Connecting` | "Connecting…", with a cancel button that drops `joining`. At most some 25 seconds |
| `Connected { addr, route, ping }` | Once: connect your client to `joining.url()` (`ws://127.0.0.1:…/`). Later: "direct, 23 ms" |
| `Ended(e)` | Show `e` and leave the game |

* Keep `joining` while playing. Dropping it cuts the connection.
* If your WebSocket is lost, look at `joining.status()`. While it is `Connected`, reconnect to the same URL as you do now.
  If it is `Ended`, reconnecting is pointless: show that error, not "can't reach 127.0.0.1". To try again, join anew
  with the same code.
* A move from relayed to direct happens inside; the game does not notice.
* Never show, save or suggest the `127.0.0.1` address: it is different every time. Codes are worth saving for
  dedicated servers only; others are gone after the session.
* In a field that takes addresses too, a text is a code if `text.parse::<lilypad::Code>().is_ok()`. Check for `.` and `:`
  first: `play.me` is no code, but the word `password` would be one.

| `Error` | When |
| --- | --- |
| `BadCode`, `CodeNotFound` | Typed wrong; nobody online with it |
| `WrongGame`, `VersionMismatch { host }` | |
| `HostFull`, `HostNotOpen` | |
| `HostGone`, `Kicked` | Also end a running game. After `Kicked` do not join again by yourself |
| `TimedOut` | The host is registered but does not answer |
| `ServerUnreachable`, `ServerNotTrusted`, `ServerFull`, `TooManyAttempts`, `BadServerAddress` | About the lilypad server |
| `Local(text)` | Something on this computer; technical |

`Error` may get more of them: use `to_string()` for the rest.

## 6. A joined game is not local

The other direction of the same problem: **the guest's client connects to 127.0.0.1, but the server behind it belongs to
somebody else.** Look for every place in the client that treats a loopback or private address as "this computer" or
"my own server", such as skipping a check of the server's identity, sending an older secret, or offering debug
commands. Pass along how the connection was made (own, address, code) and decide by that, not by the address.

Never file anything about a server, such as a reconnect token, under `127.0.0.1:port`: the next stranger may get the same
port.

### Coming back to a saved game

**The code is good for reconnecting within one session only.** A game hosted from the client has another code every time,
and after `new_code()`. Whatever is filed under the code is not found when friends go on with a saved game another day,
and to the host's server they are strangers. So:

* Give each saved game a random id of its own (16 bytes), stored in the save. The server tells it to its guests.
* Clients file what proves that a seat is theirs under that id.

**But any host can claim any id**, and everybody who has been in the game knows it. What a client sends to a server that
claims the id must be of no use to anybody but the real one. A signature does that, if it covers the code:

1. For each saved game the client makes a key pair of its own (Ed25519), and files it under the id. When it gets its seat
   the server stores the public key with it.
2. For every connection the server sends the id and 32 new random bytes.
3. The client signs a fixed text that names the game and this purpose, the protocol version, the random bytes, the id,
   **and the Lilypad code the player typed** (`Code::to_string()`, so that it is always written the same way).
4. The server checks it with the key of the seat, the random bytes of this connection and **its own**
   `hosting.code()`, never a code that the client sends along. No code at the moment: refuse, the client tries again.

The code is what stops a dishonest host from joining the real game at the same time and passing its random bytes on to
your player: that player typed the dishonest host's code, so the signature does not fit the real one. Without the code in
it, signing does not help against this. For connections without Lilypad put a fixed word such as `direct` in its place,
and accept that on the normal listener only, never on the guests'.

A plain token is simpler, and enough within a session, filed under the code. Filed under the id of a saved game, **a
dishonest host who knows the id gets the token, and can take that player's seat in the real game**, with all that belongs
to it. If you do it all the same: one token per saved game, never one for all; a new one each time it is used; and ask
the player before sending it to a code it has not been used with ("Is this the code your friend gave you?").

## 7. Dedicated servers

They need no forwarded port either. Give them two options:

| | |
| --- | --- |
| `--lilypad-server`, `LILYPAD_SERVER` | The address. Unset or empty: as before |
| `--lilypad-identity`, `LILYPAD_IDENTITY` | Key file, by default `lilypad.key` in the data directory |

```rust
let lily = Lilypad::new(config)?;
let guests = TcpListener::bind("127.0.0.1:0").await?;
let hosting = lily.host(guests.local_addr()?, HostOptions {
    max_guests: max_players,
    identity: Some(data_dir.join("lilypad.key")),
    ..Default::default()
});
tokio::spawn(accept_loop(guests, who_guests)); // beside the normal listener, with step 4
tracing::info!("friends can join with the code {}", hosting.online().await?);
```

With the identity file **the code stays the same** for ever, and is reserved while the server is offline. It belongs in
the backup, and must not be used by two servers at once. `online()` waits while the lilypad server is away, so do not
hold up the start for it: the normal port has to work regardless. Log `hosting.status()` when it changes.

Until a server has this, `lilypad host --port 7777 --identity lilypad.key` next to it does the same without a change, but
without step 4: all guests share the exemptions of loopback. Never do that with a server in solo mode.

Reverse proxy settings must not apply to the guests' listener: see the warning in [step 4](#4-guests-are-not-local).

## 8. Testing

```sh
git clone https://github.com/PNRxA/lilypad && cd lilypad && cargo build
target/debug/lilypad-server --data /tmp/lily --public-host 127.0.0.1 &
export LILYPAD_SERVER=$(target/debug/lilypad-server --data /tmp/lily --public-host 127.0.0.1 address)
```

Start the game twice with that variable; host in one, join in the other. `target/debug/lilypad --game … --game-version …
host --port …` or `join CODE` can stand in for either side. In Rust tests, `lilypad_server::Server::start(Config::new(
"127.0.0.1:0", key))` runs a server in the process, and `server.address("127.0.0.1")` is its address (dev-dependency
`lilypad-server` from the same repository and tag; the key is an `iroh_base::SecretKey`).

Try by hand: a wrong code; no `LILYPAD_SERVER`; the lilypad server stopped before hosting, and during a game (goes on if
direct; new guests get in again when it is back, with the same code); the host leaving; the host's program killed;
another protocol version; a full game; a kick, and the kicked player typing the old code after a new one.

### Required tests

1. **A guest who joins through Lilypad gets no rights of the local player**, tested through a real
   `lily.host` and `lily.join`, not with a made-up address. The local player still has them.
2. A connection to the guests' listener that does not come from Lilypad gets none either.
3. A client that joined by code does nothing it only does for servers on its own computer.
4. If the server can trust a proxy: with that switched on, a guest who sends `X-Forwarded-For: 127.0.0.1` is still a guest.

## Each game

As of December 2026; line numbers move, names less so.

### Hearthmoor: the most dangerous one

In a solo game **whoever comes from loopback counts as the player at this computer**: `crates/server/src/net.rs`,
`connection()`, `local: shared.solo && !tuning.trust_proxy && peer.is_loopback() && !request.forwarded`. In `game.rs`,
`host()` makes the first connected player with `local` the host, and `claim` and `ask_to_co_rule` lift their limits.

Tried with the game as it is: a guest through Lilypad is not host at first, because the real one is, but **becomes host as
soon as the host's own connection is gone for a moment**, and has no limits all along. Today the host only gets a badge
and the speed of a world they are alone in; whatever the host may do in future, guests could do as well.

* `net.rs`, `accept_loop`: take a `who: Who`, and call it right after `listener.accept()`. Pass the result to
  `connection()` as the only address: it replaces `let peer = addr.ip().to_canonical()`, so that the exemption from
  `connections_per_ip`, `Peer::ip` and `Peer::local` all follow from it. Do not leave the `SocketAddr` in reach.
* `lib.rs`, `spawn_with`: the first listener gets `|addr| addr.ip()`. `Door::open` stays as it is for the LAN. New:
  `Door::open_for(bind, max_players, who)`, which passes `who` to `accept_loop`.
* Client, `crates/client/src/net.rs`: next to `open_to_friends`, open a second door on `127.0.0.1:0` with
  `open_for(.., guests)` and give its address to `lily.host`. **Never give Lilypad `ServerHandle::addr`**, the solo
  player's own listener, nor the address of the LAN door.
* `Target::Remote` is right for a joined game.
* **Required test** in `crates/server/tests`: solo server; Ana connects to `s.addr` and is host. Bob comes through
  `open_for`, `lily.host` and `lily.join`. **Then drop Ana's connection** and check Bob's `PlayerInfo::host` for some
  seconds: it has to stay false. Looking only while Ana is there proves nothing, that passes without the change too. The
  same for a Bob who connects straight to the guests' door. With exactly this change both hold, and the existing tests of
  the server still pass.
* Version: `hm_protocol::PROTOCOL_VERSION`. Dedicated: `spawn`, then `handle.door().open_for(..)`.

### Dassie Bay

* Server, `crates/server/src/net.rs`: `listen()` calls `origin(addr.ip())` for the gate; `greet()` uses `addr.ip()` with the
  trusted proxies; `connection()` accepts `old_token`, which opens an old save, only from loopback. Replace the address
  once in `listen()`, right after `accept`, and hand that one on: `origin` then limits guests one by one, and
  `old_token` is refused. A guest's address is no trusted proxy, so forwarded headers are ignored.
* `ServerConfig` has one `bind`. Add a second listener for guests, `listen()`ing on the same `Net`. `Local::start` keeps its
  own on loopback, and hosting online does not need `public`, which listens on all networks.
* **Client, `crates/client/src/net.rs`, `at_home()`**: true for any loopback address. It then sends `old_token`, with
  which somebody else could open the player's old save, **and skips the check whether this is the bay it knows**
  (`known.doubt`). For a game joined by code it must be false.
* Bays have an id and players sign in with a key, so [coming back](#coming-back-to-a-saved-game) works already. What is
  missing is the code: `signed_words` in `handshake.rs` covers the version, the challenge and the bay's id only.
* `known` files bays by URL. Use `lilypad:CODE` there, not `127.0.0.1:port`. A friend's bay then has a new address every
  session, so `doubt` answers `Moved`. That is not a false alarm to switch off: as long as the code is not signed, it is
  what stops a stranger from passing on the greeting of your friend's bay and signing in there as you. Keep the question,
  in words that fit ("You know this bay. Is this the code your friend gave you?"). Once the code is signed, `Moved` need not
  ask any more for games joined by code.
* Version: `PROTOCOL_VERSION`; the hash of the content stays in the greeting. The `password` works as before, and is not
  needed with a code.

### Tusk & Tide

* `crates/server/src/conn.rs`, `handle(hub, tcp, peer)`: `hub.admit_socket(peer.ip())` and `client_ip(.., peer.ip())` are the
  two places. Loopback has no special rights, but without the change all guests count as one address for
  `max_connections_per_ip` and share its rate limits.
* `Embedded::start(bind, data_dir)` listens once. Let it take a second listener with its `Who`, served by the same hub, or
  replace the address in `Server::run` before `conn::handle`. In the client (`client.rs`) do not set `lan`: loopback is enough.
* `Config::embedded` allows 32 connections and closes the room when the local player has left; both are fine.
* Tokens for coming back are filed by server (`LOCAL` for the own one). File those of joined games under the code, never
  under `LOCAL` or the URL. That is for one session: for saved games see [coming back](#coming-back-to-a-saved-game).
* A guest needs the room code as well as the Lilypad code. Better: the host's room is created first, and guests are shown
  the rooms or put into the only one.
* Version: `PROTOCOL_VERSION`.

### Tumblefire

* The server uses the address of a connection in two places: `Door::arrive` (how many connections, and how fast) and
  `connection::run` (guessing room codes and the like). Both need the address from `who`: replace it once, right after
  `accept`, and pass on nothing else. `limits::identify` returns `None` for loopback, so guests would have no limits.
* A server has one `Door` and one `Rooms`. A second `serve_until` would make another of each, and host and guests would
  not meet. Accept from both listeners in one server, sharing the two.
* The client crate does not contain the server yet: add `tumblefire-server` and run
  `serve_until` on a thread with a tokio runtime.
* Guests need the room code too: see Tusk & Tide. Version: `PROTOCOL_VERSION`.

### Co-op Action RPG

**Written before the server stored worlds (protocol 23); where this differs from the game's code, the code is right.**

* `crates/server/src/lib.rs`, `serve_with(listener, shutdown, Limits { max_connections })`: the address is used in the log
  only, and there are no limits per address or rights for local players. Nothing has to change there for safety, and one
  listener on `127.0.0.1:0` can serve the host and the guests. Required test 1 still applies.
* `coop-server` is only a dev-dependency of the client: make it a normal one, and run `serve_with` on a thread with a tokio
  runtime.
* Worlds have a code of their own, made by whoever comes first. On an embedded server use one fixed world code, so that
  guests need the Lilypad code only. Let the host in before calling `lily.host`, so that the host is the first
  authority.
* `DEFAULT_SERVER` is `ws://127.0.0.1:7777`: do not save the URL of a joined game as `last_address`.
* Version: `coop_protocol::PROTOCOL_VERSION`.
