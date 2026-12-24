# How Lilypad works

```
 host's computer                      lilypad-server (one forwarded port)              guest's computer
 game server <-TCP- lilypad ---HTTPS: "I host tumblefire"--> directory <--HTTPS: "7K3M-QX9D?"--- lilypad <-TCP- game
                       \------- encrypted packets ----------> relay <------ encrypted packets ------/
                        \------ "what is my address?" (UDP) -> discovery <- "what is my address?" -/
                         \===================== direct, encrypted (UDP) ==========================/
```

1. **Register.** The host has an Ed25519 key: a new one for every session, or for dedicated servers one from a file.
   It signs `game, version, time` and posts that to `/v1/register`. The answer has the code, and a token for the
   relay. It repeats this every 20 seconds; after 70 seconds of silence the server forgets the host.
2. **Join.** The guest posts code, game and version to `/v1/join`. Only if all fit, it gets the host's public key and
   a relay token of its own. The directory does not give any addresses to anybody.
3. **Connect.** The guest opens a QUIC connection to that key through the relay. TLS 1.3 proves on both sides that
   the other has the key. The guest says code, game and version once more, and the host checks them itself.
4. **Punch.** Inside that connection both tell each other the addresses they know of themselves: those of all their
   network interfaces, local ones included, and what discovery saw from outside. They try them all. When one works, the game
   moves over without noticing. UPnP and NAT-PMP are asked for a port as well,
   unless the game has turned that off.
5. **Tunnel.** Every TCP connection of the game is a QUIC stream of its own, starting with one zero byte that
   announces it. Closing one direction, and resets, are passed on. A slow reader slows down the writer; at most
   2 MiB per guest and direction are on their way.

Steps 3 to 5 are [iroh](https://www.iroh.computer) 1.7, configured to know no server but this one: no public relays,
no DNS or DHT discovery, and names are looked up by the operating system only.

## The port

| | |
| --- | --- |
| TCP | HTTPS: directory (`/v1/…`), relay (`/relay`, a WebSocket), `/ping`. Without TLS only `/status` and `/healthz` |
| UDP | QUIC address discovery, always with the server's own key |

Both parts of iroh insist on TLS, but not on a domain. By default the certificate is self-signed with the server's
Ed25519 key, and games compare that key with the one in their configured address. Nothing else about the certificate
counts, so it cannot expire. With a real certificate or a reverse proxy, games check TCP the usual way, and learn the
key for UDP from the directory.

## Address format

`HOST[:PORT][/PIN]`

* `HOST` is a name, an IPv4 address, or an IPv6 address in brackets. `PORT` is 5459 if missing.
* `PIN` is the server's public key: 52 characters of lowercase base32. Without it the server needs a certificate for
  `HOST` from a public authority.

## `/status`

For launchers and monitoring. No library needed:

* address with `PIN`: `GET http://HOST:PORT/status`
* address without: `GET https://HOST:PORT/status`, with the usual certificate check

```json
{"service":"lilypad","status":"ok","version":"0.1.6"}
```

| | |
| --- | --- |
| 200 `ok` | The directory answers, and the relay has let a test connection through within the last half minute |
| 503 `draining` | Shutting down |
| 503 `degraded` | The self-check failed, or the server is full |
| 429 | Asked too often |

Online play is available if the answer is 200 with `service` = `lilypad` and `status` = `ok`; ignore fields you do not
know. Anything else, or nothing within 5 seconds, means that it is not. Ask at most every 30 seconds. It is sent with
`Cache-Control: no-store`, and says nothing about games or players. Over plain HTTP somebody in between could forge it,
so show it and nothing more: games check the key themselves. It cannot tell whether UDP arrives from outside.

`/healthz` is the same, for containers.

## Codes

Eight characters without I, L, O and U; case, spaces and dashes do not matter, and I, L and O are read as 1, 1 and 0.
That is 40 bits.

* **A code is a keyed hash** (BLAKE3) of the host's public key and the game, with a secret derived from the server's
  key. Nobody else can compute the code of a key, so nobody can search for a key with somebody's code on their own
  computer. They would have to register each key, which is limited.
* **A code belongs to one key at a time.** If two keys have the same code by chance, whoever has it keeps it, and the
  other gets the next one from the same hash. For sessions from inside a game that is while they are online.
* **Dedicated servers keep theirs while offline.** Hosts with an identity file ask for that, and the server writes it
  to `codes.txt`. Players of an offline server are told that nobody is there, never sent to somebody else. There are
  10 000 places. When they are used up, those unused for 60 days make room; without a free place a server still gets
  its code, but it is not held while it is offline.
* **A new code** for a session without an identity file: the host counts up a number that goes into the hash, and into
  the signature of the registration. The server forgets the old code before it looks for the new one. The host does not
  wait for that: it refuses the old code from the moment the game asks for another, also from somebody who still knows
  its key. The number only goes up, so a late request brings no old code back. New codes count as new hosts for the
  limits (20 at once, then one every 10 seconds per address), or one key could be used to try for the codes of others.
* **After a restart** of the server hosts register again by themselves and have the same codes.

## What it protects against

| Who | |
| --- | --- |
| **Somebody without a code** | Learns nothing: not whether a game is online, nor any address. Guessing is slow: see below |
| **Somebody on the way** | Sees encrypted traffic. Cannot pose as the server (pin or certificate) or the host (its key) |
| **The server itself, or who takes it over** | Sees who plays with whom, when and how much. **It can also get in between**: see below |
| **A guest** | May open 16 connections at once and 5 new ones per second (20 at first). Everything else is up to the game: a guest reaches the game server's port, and only that one |
| **A malicious host** | Is a game server run by a stranger: the same danger as joining any address |
| **Other software looking for a free relay** | The relay wants a token that the directory gives to hosts and guests, bound to their key and good for 48 hours. Per connection and in total its traffic is limited. Somebody determined can register as a host and get one; the limits then bound what it costs |

### The server has to be trusted, unless the game checks the host

The server turns codes into keys, and knows all codes. One that is dishonest can answer a guest with a key of its own, join
the real host as a guest with the right code, and pass everything on, reading and changing it on the way. The host and the
guest only check the code, so **Lilypad by itself does not notice**. If it stays honest, it sees encrypted traffic only.

What it cannot do is to have the host's key. Both sides can ask the library for it (`Hosting::host_id`,
`Joining::host_id`; on the guest it is the key that TLS has checked), and with somebody in between they differ. A game
notices if players sign in with a signature that covers it: [INTEGRATING.md](INTEGRATING.md#who-is-the-host) says how. That
protects players the game knows already. For new ones the two keys have to be compared in some other way.

### After a new code

Somebody who had the code before knows the host's key, and has tokens for the relay that are good for up to 48 hours. A
new code does not take these away. The host does not let them in, and keeps them from being in the way of others:

* Guests make a new key whenever they join. So every key gets one connection per session, and is refused after that. The
  relay makes sure of the key.
* A guest has to come through the relay at first; whoever comes directly is ignored.
* At most 32 may wait who have not said hello. When there are more, the one who has waited longest has to go, not the
  newcomer. Nobody waits longer than 10 seconds.

What remains possible: each token is one more try, and right codes cost nothing, so somebody could have collected
thousands of them while the code was valid. (Without a code, a token takes registering a game, which is limited to one
every 10 seconds per address.) By using them up at some 100 per second they could still
push out newcomers for as long as they last. They can ask the host for its addresses, and they can send data to the host
through the relay, within the limits of the relay for each connection and in total. If somebody does that, end the session
and host again: that is another key, and the tokens lead nowhere. With an identity file it takes another file.

### Registrations

A registration is signed, but does not say for which lilypad server it is. A dishonest server could pass on those of its
hosts to another one, within two minutes. The host would seem to be online there, too: with a code that only
the dishonest server learns, and that leads to a host that does not answer. The same goes for taking a host
offline, if it uses both servers with the same key. It gives access to nothing, as everything else takes the host's key,
and it takes a server that the host has chosen itself. So it stays as it is: servers would have to refuse
registrations from older games for a change to be of use.

### What else is not protected

Host and guest learn each other's addresses, those in their local networks included, unless one of them is
[relay only](#relay-only). Enough traffic from enough addresses can fill the server or its line, as with any home server.

### Relay only

An endpoint that is relay only has no UDP sockets and asks no router, so it has no addresses to give away. A guest who
chooses that hides their own. **If the host does, it goes for all guests**, since 0.1.5:

1. The host says so with `"relay_only": true` in its registration. The signature covers it: `\nrelay only` at the end of
   the message. Older servers do not know that part, find the signature wrong, and refuse. So such a host cannot be
   online by mistake on a server that would not tell the guests.
2. Guests say `"obeys_relay_only": true` when they ask for the host. Who does not is refused, with the error `version` that
   every version understands. A wrong version is still reported first.
3. The answer has `"relay_only": true`, and the guest makes its endpoint accordingly. That comes after the answer: an
   endpoint with addresses would send them as soon as it is connected.
4. Such a host speaks `lilypad/1 relay only` instead of `lilypad/1` (ALPN). Whoever has not been told, by an answer that is
   out of date for example, fails in the TLS handshake, before any addresses are sent.

The host repeats it with every registration, and the server keeps it only together with the host. So after a restart of the
server either the host is not there yet, or it is relay only. Requests without the new parts look the way 0.1.0 wrote them,
apart from `obeys_relay_only`, which older servers ignore.

What it does not do: **the server sees the addresses of everybody** who talks to it. It is trusted to pass this on truthfully.
A lie about a genuine host only keeps guests from connecting, but a dishonest server could send them to a host of its own; it
gains little, as it knows the public addresses already, only those in local networks would be new. Somebody who changes their
own copy can show nobody's address but their own.

### Guessing codes

Only wrong codes count. An address has 10, and gets another every 6 seconds. That alone does not stop somebody with many
addresses, so there is an allowance for everybody together: 2000, and 100 more per second. **When it is used up, nobody
who has not guessed is turned away.** Instead whole networks count (IPv4 /24, IPv6 /48): one wrong code, and the network
waits for a minute. Refusing everybody would be tighter, but then a few hundred addresses could keep all players from
joining, and that is the likelier attack, as it takes much less.

What it comes to: there are 2^40 codes, some 10^12. With 100 games online somebody needs 10^10 tries on average to find
any of them. From 1000 networks at once that is more than 2 years. The server remembers 20 000 networks; if more than that
guess within a minute, it does refuse everybody, as it can no longer tell them apart, so there are never more than some
430 tries per second, which would take 9 months. The prize is a place in a stranger's game, who can remove the guest and
get a new code. More digits would make every code harder to say for little gain.

Limits per address count an IPv6 /64 as one. The server keeps no log of addresses or codes.

## Versions

0.1.0 to 0.1.6 work together, in any combination of host, guest and server, except for hosts since 0.1.5 that are relay
only: those need 0.1.5 everywhere. What needs a newer one:

| | | |
| --- | --- | --- |
| A new code during a session | 0.1.1 | Host and server. With an older server the host is told at once, and keeps its code |
| "The host removed you", "not letting anybody new in" | 0.1.1 | The guest. Older ones say that the host has closed the game |
| `host_id` | 0.1.2 | Each side for itself; the other one and the server may be older |
| Strangers cannot block newcomers | 0.1.2 | The host |
| A full game makes room for somebody who comes back after a crash | 0.1.3 | The host |
| Guests who never connect to the game are let go | 0.1.4 | The host. Older guests say that the host has closed the game |
| A relay-only host hides the guests, too | 0.1.5 | Everybody. Older servers and guests are refused, see [above](#relay-only) |
