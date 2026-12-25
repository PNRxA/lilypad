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
lilypad = { git = "https://github.com/PNRxA/lilypad", tag = "v0.2.0" }
```

* **Coming from 0.1:** update the lilypad server first. Players whose game has a Lilypad before 0.2.0 cannot join hosts
  with 0.2.0, dedicated servers included, and are told to update. The other way round works
  ([more](PROTOCOL.md#versions)). In the code only `ServerAddr` is different: `pins`, a list, instead of `pin`.

* It runs on two threads of its own. Every call returns at once, so it can be used from `_process`.
* **The library with your game stays loaded once `Lilypad::new` has been called**, until the program ends. Lilypad sees to
  that itself: an engine that unloads it while a thread is still at work would crash. In the Godot editor it means that an
  extension which has used Lilypad *in the editor process* cannot be reloaded; godot-rust then asks for a restart. Games that
  are started from the editor run in a process of their own, so do not call `Lilypad::new` from `@tool` code.
* It uses rustls 0.23 with `ring`, passes its provider explicitly, and does not touch the process-wide default. If your
  code relies on rustls picking `ring` by itself, that keeps working: no feature for another provider is turned on.
* **SIGPIPE: use 0.1.6 or later, and look at your own sockets.** On Linux, writing to a connection that is gone ends the
  whole program (exit code 141), unless it ignores that signal. Rust programs do, but a GDExtension is only a library, and
  Godot does not do it for it. Lilypad blocks the signal in its own threads and leaves the rest of the program alone. If
  your library has connections of its own, such as an embedded server or a WebSocket client on a tokio runtime, it has the
  same trap: a plain `write` of Rust is safe, but `write_vectored` is not, and TLS uses that. Block SIGPIPE in
  `on_thread_start` of your runtime, as `crates/lilypad/src/sigpipe.rs` does. Tests do not show this, as `cargo test` is a
  Rust program: set the signal back with `libc::signal(libc::SIGPIPE, libc::SIG_DFL)` first.
* It adds roughly 15 MB to a release build of the client library on Linux (about 6 MB zipped).
* Rust 1.91 or later. Linux, Windows, macOS.
* **macOS 10.14 is the oldest that can work on Intel, and 11.0 on Apple silicon** (there is none before). With Lilypad's
  dependencies the program needs `SecTrustEvaluateWithError`, which came with 10.14. Rust by itself builds for 10.12, so
  without a setting the file claims to run on systems where it does not. We build for 11.0 and have tried nothing older, so
  use that unless you have such a Mac to test with. Set it in two places: `MACOSX_DEPLOYMENT_TARGET: "11.0"` in the
  environment of `cargo build` for both architectures, and in Godot's `export_presets.cfg`
  `application/min_macos_version_x86_64="11.0"` and `application/min_macos_version_arm64="11.0"`.

## 2. The server address

One text such as `lily.example.net:5459/bu3auhhf…`, from the owner of the server. It is no secret and may be logged and
shown (`Debug` and `Display` print all of it): who has it can use the server for games of their own, within its limits,
and nothing else. It may have several keys with commas in between: pass on all of it as it is. Set it in the release
workflow, not in the source, so that local builds and tests never use the real server. In this order:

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

`max_guests` counts computers without the host's own. **Best set it two higher than the free seats, and let the game server
count the seats**: a friend whose game has crashed can then come back at once and get their seat again, while their old
connection still counts as a guest. That one is noticed after 30 seconds. If the game cannot count, use the number of
free seats. Lilypad then helps as far as it can: when it is full and somebody with the right code knocks, a guest who has
not been heard of for 12 seconds has to go. (Guests who are well are heard at least every 5 seconds, also when they do
nothing.) Whoever comes back sooner than some 7 seconds after the crash still gets `HostFull`, and has to try again.

Every frame, or a few times per second:

| `hosting.status()` | Show |
| --- | --- |
| `Starting` | "Going online…"; also while a new code is on its way |
| `Online` | the code, large, with a copy button: `hosting.code()` |
| `Retrying(e)` | `e` and "Trying again…". `code()` stays valid, unless you asked for a new one: then it is `None` until the server has answered. Guests who are connected directly play on |
| `Failed(e)` | `e`. It has given up. The game itself goes on; offer LAN play |

Errors are sentences for players: `e.to_string()`. `hosting.peers()` lists guests with `route` (`Direct`, `Relayed`)
and `ping`.

* **The code is new every time**, so an old code lets nobody in. That is what you want inside a game: leave
  `identity` alone.
* **Closing:** stop the game server first, so its goodbye still reaches the guests, then drop `hosting`. When the
  program ends, call `lily.shut_down(Duration::from_millis(500))` last; without it guests wait for a timeout of some
  30 seconds. It never takes longer than you allow, and ends Lilypad's threads if it can. (Dropping alone is enough while the
  program goes on.)
* **Addresses:** host and guest learn each other's IP addresses, not only the public one but **those of all network
  interfaces, the local network and VPNs included**, whether the connection ends up direct or relayed. The host's are
  sent as soon as somebody with the code connects. Offer to [hide them](#hiding-ip-addresses).
* **UPnP:** the library asks the router for a port (UPnP, NAT-PMP, PCP), which helps to connect directly.
  `lily.set_port_mapping(false)` before `host` or `join` turns that off, and nothing else.

### Removing guests

| | |
| --- | --- |
| `hosting.kick(id)` | Ends this guest's connection. They see `Error::Kicked`: "The host removed you from the game." |
| `hosting.set_open(false)` | Nobody new comes in; newcomers see `Error::HostNotOpen`. Those inside play on, but cannot come back if they lose their connection. `set_open(true)` opens again |
| `hosting.new_code()?` | From this moment the old code lets nobody in; those inside play on. `code()` is `None` and `status()` is `Starting` until the new one is there, usually well under a second |

While the lilypad server cannot be reached or refuses (`Retrying`), a new code takes longer, and `code()` is `None` all
that time. About 20 at once are allowed and then one every 10 seconds: do not make one on every click.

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

### Hiding IP addresses

With `relay_only: true` everything goes through the lilypad server, which is slower.

| Set by | |
| --- | --- |
| The host, in `HostOptions` | **Nobody in this session sees anybody's address.** Guests do the same by themselves, whatever their own option says |
| A guest, in `JoinOptions` | The host does not see this guest's address. The guest may still see the host's |

So the game has nothing to pass on: no marked codes, no message of its own. Offer it with two boxes, both off at first,
and remember each by itself:

| Where | Box | Below it |
| --- | --- | --- |
| Hosting | "Hide my IP address (slower)" | "Your friends' addresses are hidden too." |
| Joining | "Hide my IP address (slower)" | |

`joining.relay_only()` is `Some(true)` if the host hides everyone, as soon as the lilypad server has answered, and also after
the end. Show the box for joining ticked and locked then, with "This host hides everyone's IP address.", and do not save
that as the player's own choice. `Some(false)` says nothing about the player's own option. An option counts when hosting or
joining starts; to change it, start again.

It takes 0.1.5 on all three sides, and rather does not work than hide less:

* With an **older lilypad server** a host with `relay_only` does not go online. The status is
  `Retrying(Error::ServerCannotHide)`: "The online server needs an update before it can hide everyone's IP address, so nobody
  can join yet." Hosting without the option works. So update the server before you release a game with this.
* **Guests with an older Lilypad** are not let in, as with any host since 0.2.0. They get `VersionMismatch` with
  `newer, please update yours` as the version of the host. A game that shows a text of its own for that should tell
  players to update.
* A **host with an older Lilypad** hides only itself, as before, and `joining.relay_only()` is `Some(false)`.

Do not promise more than that: the lilypad server sees the addresses of all players in any case. What players tell each
other, or the game server passes on, is up to them and to the game.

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
* **It is another one each time they join.** So a limit per address does not hold for guesses of your own password or
  room code: whoever has the Lilypad code joins again and starts anew. Count wrong guesses for the whole guests'
  listener as well, whoever they come from.
* **It fails closed.** A connection that nobody knows, because of a bug or because some other program on this computer
  found the port, gets an address that all unknown ones share. It is never loopback.
* `peers.ip(addr)` is for when one listener has to serve both: it returns `addr.ip()` for connections it does not know.
  That is right for the local player, and wrong for a guest it fails to recognise, for example if you pass
  the table of another `Lilypad`. Prefer two listeners.
* Call it when `accept` returns, not later. The table knows the guest by then, always; it forgets 10 minutes after the
  connection has ended.
* `peers.get(addr)` returns the `Peer`: `id` (stays the same while that guest is connected), `route` and `ping`.

Lilypad has limits itself: 16 connections at once and 5 new ones per second for each guest, and `max_guests`.
The first two count for a guest's key, not for a person: whoever joins again, or twice, has them anew.

**A guest who joins and never connects to the game server is let go after 5 minutes.** If the game is full and somebody else
with the right code wants in, one minute without a connection to the game server is enough, also for those who had one
before. They see `Error::NotUsed`; on the host they disappear from `hosting.peers()`, and the log says why. Your game need
not do anything for this, if it connects when the status becomes `Connected`. Guests who have a connection are never let go for
saying nothing: how long somebody may sit there without signing in is up to the game server, so give that a limit.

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
| `BadCode`, `CodeNotFound` | Typed wrong; nobody online with it, or the host has changed it just now |
| `WrongGame`, `VersionMismatch { host }` | |
| `HostFull`, `HostNotOpen` | |
| `VersionMismatch { host: "newer, please update yours" }` | Only guests with an older Lilypad see it: before 0.2.0 if the host has 0.2.0, before 0.1.5 if it [hides everyone's address](#hiding-ip-addresses) |
| `NotUsed` | Ends a connection that the client has not used for minutes |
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

### Who is the host?

`joining.host_id()` is the public key of the host, a `HostId`. The other side of the connection has proven to own it. On the
host `hosting.host_id()` is the same, from the start. As text it is 64 hex digits (`to_string()`, `parse()`), and
`as_bytes()` gives the 32 bytes.

**If both are equal, there is nobody in between.** Lilypad cannot check that by itself: a guest knows a code, and the
lilypad server says whose code it is. Two kinds of people could use that to join the real game themselves and pass
everything on, reading and changing it on the way:

* another player, whose code your player typed instead of the right one,
* **whoever runs the lilypad server**, or has broken into it: they can answer the right code with a key of their own.

Neither has the host's key, so in both cases `joining.host_id()` is another one. **Do not use the code for this**: the
lilypad server knows it, and it changes with `new_code()`.

| The host | `host_id` |
| --- | --- |
| hosts from inside the game | New for every `lily.host()`, so after every restart. `new_code()` does not change it |
| is a dedicated server with an identity file | Always the same |

So read it from the `Joining` and the `Hosting` of the moment, for every connection of the game anew, and never keep it in
a variable of the server that outlives the `Hosting`.

### Reconnecting

Never file anything about a server under `127.0.0.1:port`: the next stranger may get the same port. File it under
`lilypad:` and the `host_id`. A reconnect token filed like that goes only to the host it came from, and is found again after
`new_code()`, and for dedicated servers for good. A plain token is enough here.

### Coming back to a saved game

A game that is hosted from inside the client has another code and another `host_id` every time. Whatever is filed under
those is not found when friends go on with a saved game another day, and to the host's server they are strangers. So:

* Give each saved game a random id of its own (16 bytes), stored in the save. The server tells it to its guests.
* Clients file what proves that a seat is theirs under that id.

**But any host can claim any id**, and everybody who has been in the game knows it. What a client sends must be of no use
to anybody but the server it is talking to. A signature does that, if it covers the host's key:

1. For each saved game the client makes a key pair of its own (Ed25519), and files it under the id. When it gets its seat,
   the server stores the public key with it.
2. For every connection the server sends the id and 32 new random bytes, the challenge.
3. The client signs these bytes. Every part has a fixed length, so there is only one way to read them:

   ```rust
   const PURPOSE: &[u8] = b"your-game seat 1\0"; // another one for everything else that is signed

   fn words(protocol: u32, challenge: &[u8; 32], save: &[u8; 16], host: Option<&[u8; 32]>) -> Vec<u8> {
       let (by_code, key) = match host {
           Some(key) => (1, key),
           None => (0, &[0; 32]), // not through Lilypad: own server, LAN, address
       };
       [PURPOSE, &protocol.to_le_bytes(), challenge, save, &[by_code], key].concat()
   }
   ```

   `host` is `joining.host_id()` whenever the player joined by code. It is there as soon as the status is `Connected`.
   If it is `None` for a game joined by code, do not sign.
4. The server puts together the same bytes from what **it** knows, and checks the signature with the key of the seat
   (`verify_strict` in ed25519-dalek). Which `host` it uses depends on the listener: for the guests' listener
   `hosting.host_id()`, and if there is none, refuse; for the normal one `None`. Never take it from the client, and
   accept no other: not `None` on the guests' listener, not a key on the normal one.
5. If the signature is wrong, end the connection with an error. Do not go on and give them a new seat: that is what
   somebody in between would hope for. No signature because the client does not know the id is a new player.

As with `Who`, the server crate does not need Lilypad for this: give each listener a function that returns
`Option<[u8; 32]>`.

Why this holds:

| | |
| --- | --- |
| A dishonest host or lilypad server passes the real server's challenge on to your player | The player signs the key of the one in between, and the real server refuses it |
| They keep a signature for later | The challenge is another one |
| The host asks for a new code, and a guest inside loses the game's connection | The way through Lilypad and the key are the same: they reconnect as usual |
| The host restarts, or goes offline and online again | Guests join again anyway, and get the new key from the new `Joining` |
| A dedicated server restarts | Same key, new challenge |
| Your player joined a dishonest server **by address** | It can pass the challenge on to the *normal* listener of the real server, as without Lilypad. It gets nothing on the guests' listener. Only TLS or a question to the player helps: "You know this game from elsewhere. Is this the right address?" |

What it does not do: a **new** player has no seat yet that could be protected, and somebody in between can take part in
the game as that player from the first day. Those who want to be sure compare `host_id` by another way, such as an
invitation that carries it next to the code. Compare all of it: a key with the same first digits can be found by trying.
With hosts since 0.2.0, knowing it without the code reveals no addresses and lets nobody in. But whoever has it can get in
the way of newcomers ([more](PROTOCOL.md#after-a-new-code)), so pass it on with the code and do not publish it. Older hosts
tell their addresses to whoever knows it, so do not pass on theirs. Nor publish debug logs of iroh: they contain the key
and something [from which the code can be computed](PROTOCOL.md#the-code-in-the-handshake).

And it proves the player to the server, not the server to the player: somebody in between can still pretend to be the
saved game and show something made up. If that matters, let the saved game have a key pair as well, use its public key as
the id (32 bytes), and let the server sign the client's challenge and its own `host_id` first, with another `PURPOSE`. The
client checks that with the id and *its* `joining.host_id()` before it answers.

**A plain token filed under the id of a saved game is not safe**: a dishonest host who knows the id gets it, and can take
that player's seat in the real game, with all that belongs to it.

## 7. Dedicated servers

They need no forwarded port either. Give them two options:

| | |
| --- | --- |
| `--lilypad-server`, `LILYPAD_SERVER` | The address. Unset or empty: as before |
| `--lilypad-identity`, `LILYPAD_IDENTITY` | Key file. By default next to the save and named after it, such as `<save>.lilypad.key`. Append to the whole name: `with_extension` turns `World 1.2` and `World 1.3` into the same file |

```rust
let lily = Lilypad::new(config)?;
let guests = TcpListener::bind("127.0.0.1:0").await?;
let hosting = lily.host(guests.local_addr()?, HostOptions {
    max_guests: max_players,
    identity: Some(data_dir.join(format!("{save_name}.lilypad.key"))), // one for each world
    ..Default::default()
});
tokio::spawn(accept_loop(guests, who_guests)); // beside the normal listener, with step 4
tracing::info!("friends can join with the code {}", hosting.online().await?);
```

With the identity file **the code stays the same** for ever, and is reserved while the server is offline. It belongs in
the backup of the world. `online()` waits while the lilypad server is away, so do not
hold up the start for it: the normal port has to work regardless. Log `hosting.status()` when it changes.

**Every world needs a key file of its own**, also if several are saved in one folder: the key *is* the server, for the
lilypad server and for the guests. Two worlds with the same key have the same code and the same `host_id`. What happens then:

* If both run, both say `Online` and show the same code, but all guests reach the one that was started last. When one of
  them stops, the code leads nowhere for up to 20 seconds, and then to the other one.
* If they run in turns, friends with the code end up in whichever is running, and what clients have filed under the
  `host_id`, such as reconnect tokens, is mixed up.

If your server has used one `lilypad.key` for a folder up to now, let one world go on with it, so that its code stays, and
make new ones for the others. The same goes for copies of a world: leave the key out if both are to run.

### Without a change to the server

`lilypad host --port 7777 --identity world.lilypad.key` next to an unchanged game server puts it online as well. Whether
players can join depends on how far the game has come:

| | |
| --- | --- |
| The game knows nothing of Lilypad | Works. Friends run `lilypad join CODE` and enter the address that it prints |
| The client can join by code, and does not sign the host's key | Works, from inside the client too |
| The client signs the host's key ([step 6](#coming-back-to-a-saved-game)) | **Joining from inside the client does not work**: guests arrive at the normal listener, where the server expects a signature without a host, and does not know the key. It has to refuse them. Joining with `lilypad join` and the address still works, as neither side knows of Lilypad then; but nobody notices somebody in between |

Do not get around this by accepting any key on the normal listener: that is just what the signature is to prevent. Build
Lilypad into the server instead, as above.

In all cases it is without step 4: the guests share the exemptions of loopback. Never do that with a server in solo mode.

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
another protocol version; a full game; `lily.shut_down()` with a game on screen; a kick, and the kicked player
typing the old code after a new one.

### Required tests

1. **A guest who joins through Lilypad gets no rights of the local player**, tested through a real
   `lily.host` and `lily.join`, not with a made-up address. The local player still has them.
2. A connection to the guests' listener that does not come from Lilypad gets none either.
3. A client that joined by code does nothing it only does for servers on its own computer.
4. If the server can trust a proxy: with that switched on, a guest who sends `X-Forwarded-For: 127.0.0.1` is still a guest.

If players can come back to a saved game:

5. **Somebody in between gets nothing.** This is the attack itself, with nothing made up: `a.host(real server)`,
   `let inside = b.join(code of a)`, `let posing = b.host(address of inside)`, `c.join(code of posing)`, with three
   `Lilypad`s. A client that has a seat in the saved game comes through `c`: the real server has to refuse it, and must
   not give it a new seat. The same client through `a`'s code gets its seat.
6. After `hosting.new_code()`, a guest who is inside drops the game's connection and connects again to the same
   `joining.url()`: they get their seat.
7. The host drops its `Hosting` and hosts again, while the game server goes on: a guest who joins with the new code gets
   their seat.
8. A signature made without a host is refused on the guests' listener, and one with a host on the normal listener.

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
  missing is the host: `signed_words` in `handshake.rs` covers the version, the challenge and the bay's id only, so a
  stranger can pass on the greeting of your friend's bay and sign in there as you. Add the host as above: one byte, and the
  32 bytes of the key or zeros, at the end. `Identity::answer` gets it from `joining.host_id()`, `verify` from the
  listener. It changes the handshake, so raise `PROTOCOL_VERSION`.
* `known` files bays by URL. For joined games use `lilypad:` and the `host_id`, not `127.0.0.1:port`. A friend's bay then has
  a new address every session, and `doubt` answers `Moved`. **Until the host is signed, keep that question**: it is all
  that stops the stranger. Afterwards it need not be asked any more for games joined by code. For those joined by
  address it stays.
* Version: `PROTOCOL_VERSION`; the hash of the content stays in the greeting. The `password` works as before, and is not
  needed with a code.

### Tusk & Tide

* `crates/server/src/conn.rs`, `handle(hub, tcp, peer)`: `hub.admit_socket(peer.ip())` and `client_ip(.., peer.ip())` are the
  two places. Loopback has no special rights, but without the change all guests count as one address for
  `max_connections_per_ip` and share its rate limits.
* `Embedded::start(bind, data_dir)` listens once. Let it take a second listener with its `Who`, served by the same hub, or
  replace the address in `Server::run` before `conn::handle`. In the client (`client.rs`) do not set `lan`: loopback is enough.
* `Config::embedded` allows 32 connections and closes the room when the local player has left; both are fine.
* Tokens for coming back are filed by server (`LOCAL` for the own one). File those of joined games under
  `lilypad:` and the `host_id`, never under `LOCAL`, the URL or the code. That is for one session: for saved games sign the
  host's key, see [coming back](#coming-back-to-a-saved-game). If you have already begun to sign the code, replace it by
  the 32 bytes of `host_id`: with the code, guests who are inside cannot reconnect after `new_code()`.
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
