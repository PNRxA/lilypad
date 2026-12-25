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
3. **Connect.** The guest opens a QUIC connection to that key through the relay. TLS 1.3 proves on both sides that the
   other has the key. In the same handshake the guest proves to know the code, before any addresses are exchanged: [see
   below](#the-code-in-the-handshake). Then it says code, game and version once more, and the host checks them itself.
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
| TCP | HTTPS: directory (`/v1/…`), relay (`/relay`, a WebSocket), `/ping`. Without TLS only `/status` and `/healthz`: one answer for each connection, and 10 seconds to ask |
| UDP | QUIC address discovery, always with the server's own key |

Both parts of iroh insist on TLS, but not on a domain. By default the certificate is self-signed with the server's
Ed25519 key, and games compare that key with the one in their configured address. Nothing else about the certificate
counts, so it cannot expire. With a real certificate or a reverse proxy, games check TCP the usual way, and learn the
key for UDP from the directory.

## Address format

`HOST[:PORT][/PIN[,PIN...]]`

* `HOST` is a name, an IPv4 address, or an IPv6 address in brackets. `PORT` is 5459 if missing.
* `PIN` is the server's public key: 52 characters of lowercase base32. Without it the server needs a certificate for
  `HOST` from a public authority.
* There can be up to four `PIN`s, all different, since 0.2.0. A server with any of these keys is trusted. Older versions
  refuse an address with more than one.

## `/status`

For launchers and monitoring. No library needed:

* address with `PIN`: `GET http://HOST:PORT/status`
* address without: `GET https://HOST:PORT/status`, with the usual certificate check

```json
{"service":"lilypad","status":"ok","full":false,"version":"0.2.0"}
```

| | |
| --- | --- |
| 200 `ok` | The directory answers, and the relay has let a test connection through within the last half minute |
| 503 `draining` | Shutting down. Hardly ever seen: usually the connection is refused by then |
| 503 `degraded` | The self-check failed |
| 429 | Asked too often |

`full` is `true` while there is no room for new games or connections; those that are there go on. Servers before 0.2.0
do not have it, and say `degraded` instead. A server that has no TCP connections left, in total or for the address that
asks, cannot say so: it closes new ones without an answer, those for `/status` and `/healthz` included.

Online play is available if the answer is 200 with `service` = `lilypad` and `status` = `ok`, also with `full`: that
only means that new ones may be turned away. Ignore fields you do not know. Anything else, or nothing within 5 seconds,
means that it is not. Ask at most every 30 seconds. It is sent with `Cache-Control: no-store`, and says nothing about
games or players. Over plain HTTP somebody in between could forge it, so show it and nothing more: games check the key
themselves. It cannot tell whether UDP arrives from outside.

`/healthz` is the same, for containers.

## Codes

Eight characters without I, L, O and U; case, spaces and dashes do not matter, and I, L and O are read as 1, 1 and 0.
That is 40 bits.

* **A code is a keyed hash** (BLAKE3) of the host's public key and the game, with a secret derived from the server's
  key. Nobody else can compute the code of a key, so nobody can search for a key with somebody's code on their own
  computer. They would have to register each key, which is limited.
* **A code belongs to one key at a time.** If two keys have the same code by chance, whoever has it keeps it, and the
  other gets the next one from the same hash. For sessions from inside a game that is while they are online.
* **Dedicated servers keep theirs while offline.** Hosts with an identity file ask for that, and the server writes it to
  `codes.txt`. Players of an offline server are told that nobody is there, never sent to somebody else. Since 0.2.0 the
  file has the game, too, so a server that was online since then keeps its code even if the lilypad server gets another
  key. Without the file, or if only an older server wrote it, the code changes with the key. The file is readable for
  its owner only, and damaged lines are left out, with a warning in the log. There are 10 000 places. When they are used
  up, those unused for 60 days make room; without a free place a server still gets its code, but it is not held while it
  is offline.
* **A new code** for a session without an identity file: the host counts up a number that goes into the hash, and into
  the signature of the registration. The server forgets the old code before it looks for the new one. The host does not
  wait for that: it refuses the old code from the moment the game asks for another, also from somebody who still knows
  its key. The number only goes up, so a late request brings no old code back. New codes count as new hosts for the
  limits (20 at once, then one every 10 seconds per address), or one key could be used to try for the codes of others.
* **After a restart** of the server hosts register again by themselves and have the same codes.

## The code in the handshake

iroh tells the other side its addresses as soon as TLS is done. So whoever may not have them has to fail before. Since
0.2.0 the name of the protocol (ALPN) sees to that: it is `lilypad/2 ` and 244 hex digits, a hash (BLAKE3) of the host's
key, whether the host is relay only, and the code. The host offers the one for its code of the moment, and while it has
none, one that nobody knows. A guest with another one fails in the handshake, and is told `CodeNotFound`, as for any
wrong code. That also happens if the host has changed its code or `relay_only` just after the directory has answered.

Before 0.2.0 all hosts spoke `lilypad/1`, or `lilypad/1 relay only`. Whoever knew the key of a host and had any token
for the relay learned its addresses without the code. Guests still offer the old name next to the new one, for older
hosts. Hosts do not.

**Debug logs of iroh contain this name and the host's key**, and with both the code can be found by trying. Treat them
like the code, and do not publish them. The command line tool leaves the name out, whatever `RUST_LOG` says.

## Tokens for the relay

A token is good for one key and 48 hours, and only for a server with the key that made it. The relay looks at it when
somebody connects, not later.

* **Hosts** get a new one with every registration. iroh keeps using the first one for as long as it uses a relay. So when
  the relay refuses it, after a restart of the server for example, a host gives iroh the relay once more, with the token
  of the latest answer and a URL that differs only in its fragment (`#1`, `#2`, ...). That is never sent, so it works with
  every server and proxy, and guests need not know. Hosts before 0.2.0 do not do that: once they have been online for 48
  hours, or if the server gets another key, they cannot come back until they are restarted.
* **Guests** get one when they join, and no other. After 48 hours, or if the server gets another key, a guest who loses
  the relay does not get back to it. A direct game goes on without; a relayed one ends, and the guest has to join again.

## What it protects against
**Debug logs of iroh contain this name and the host's key**, and with both the code can be found by trying. Treat them
like the code, and do not publish them. The command line tool leaves the name out, whatever `RUST_LOG` says.

## Tokens for the relay

A token is good for one key and 48 hours, and only for a server with the key that made it. The relay looks at it when
somebody connects, not later.

* **Hosts** get a new one with every registration. iroh keeps using the first one for as long as it uses a relay. So when
  the relay refuses it, after a restart of the server for example, a host gives iroh the relay once more, with the token
  of the latest answer and a URL that differs only in its fragment (`#1`, `#2`, ...). That is never sent, so it works with
  every server and proxy, and guests need not know. Hosts before 0.2.0 do not do that: once they have been online for 48
  hours, or if the server gets another key, they cannot come back until they are restarted.
* **Guests** get one when they join, and no other. After 48 hours, or if the server gets another key, a guest who loses
  the relay does not get back to it. A direct game goes on without; a relayed one ends, and the guest has to join again.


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
new code does not take these away. But they fail in the handshake, so since 0.2.0 they learn no addresses any more,
except from a handshake that was under way at that moment. And the host keeps them from being in the way of others:

* Guests make a new key whenever they join. So every key gets one connection per session, and is refused after that. The
  relay makes sure of the key. The host remembers at least the last 100 000.
* A guest has to come through the relay at first; whoever comes directly is ignored.
* At most 32 may wait who have not said hello. When there are more, the one who has waited longest has to go, not the
  newcomer. Nobody waits longer than 10 seconds.

What remains possible: each token is one more try, and every successful join gives one, also to a game of one's own.
Since 0.2.0 that is limited: 30, and then one every 2 seconds per address; 120, and then 2 per second per network. That
still is some 43 000 a day for one address. By using them up at some 100 per second somebody could push out newcomers
for as long as they last. And they can send data to the host through the relay, within the limits of the relay for each
connection and in total. If somebody does that, end the session and host again: that is another key, and the tokens lead
nowhere. With an identity file it takes another file.

Who knows the key can also guess the code at the host itself, some 250 at a time in one handshake. Each takes traffic:
with all that the relay lets through by default it takes more than a year on average, and a new code starts it over.

### Registrations

A registration is signed, but does not say for which lilypad server it is. A dishonest server could pass on those of its
hosts to another one. They are good for two minutes before and after the time they are signed for, but hosts sign
whatever time the server claims to have, so it can collect some for any later time. The host would seem to be online
there, too: with a code that only the dishonest server learns, and that leads to a host that does not answer. The same
goes for taking a host offline, if it uses both servers with the same key. It gives access to nothing, as everything
else takes the host's key, and it takes a server that the host has chosen itself. So it stays as it is: servers would
have to refuse registrations from older games for a change to be of use.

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
4. That the host is relay only is part of the [name of the protocol](#the-code-in-the-handshake) (before 0.2.0:
   `lilypad/1 relay only` instead of `lilypad/1`). Whoever has not been told, by an answer that is out of date for
   example, fails in the TLS handshake, before any addresses are sent.

The host repeats it with every registration, and the server keeps it only together with the host. So after a restart of the
server either the host is not there yet, or it is relay only. Requests without the new parts look the way 0.1.0 wrote them,
apart from `obeys_relay_only`, `knows_tag` and `needs_tag`, which older servers ignore.

What it does not do: **the server sees the addresses of everybody** who talks to it. It is trusted to pass this on truthfully.
A lie about a genuine host only keeps guests from connecting, but a dishonest server could send them to a host of its own; it
gains little, as it knows the public addresses already, only those in local networks would be new. Somebody who changes their
own copy can show nobody's address but their own.

### Guessing codes

Wrong codes count. An address has 10, and gets another every 6 seconds. That alone does not stop somebody with many
addresses, so there is an allowance for everybody together: 2000, and 100 more per second. **When it is used up, nobody
who has not guessed is turned away.** Instead whole networks count (IPv4 /24, IPv6 /48): one wrong code, and the network
waits for a minute. Refusing everybody would be tighter, but then a few hundred addresses could keep all players from
joining, and that is the likelier attack, as it takes much less.

What it comes to: there are 2^40 codes, some 10^12. With 100 games online somebody needs 10^10 tries on average to find
any of them. From 1000 networks at once that is more than 2 years. The server remembers 20 000 networks; if more than that
guess within a minute, it does refuse everybody, as it can no longer tell them apart, so there are never more than some
430 tries per second, which would take 9 months. The prize is a place in a stranger's game, who can remove the guest and
get a new code. More digits would make every code harder to say for little gain.

Right codes have [an allowance of their own](#after-a-new-code). When any allowance is used up, the answer is the same
for every code, right or wrong.

### Other limits

Limits per address count an IPv6 /64 as one. A network (IPv4 /24, IPv6 /48) may have four times as much as an address,
so that nobody with many addresses gets everything. With more than 20 games per address (`LILYPAD_MAX_HOSTS_PER_IP`) it
also gets more connections, twice as many as games and 24, and its allowances for requests and new games grow as well:

| At a time | Address | Network | Everybody |
| --- | --- | --- | --- |
| Games online | 20 | 80 | 2000 |
| Connections, for TCP, relay and UDP each | 64 | 256 | 4000 |

* Behind a reverse proxy all TCP connections come from the proxy, so for those only the total counts.
* The relay takes as many connections as its budget has 1024 bytes per second for, so 3906 with 32 Mbit/s. Every host
  and guest who is online holds one, also with a direct connection. What packets and pings take besides their content
  counts.

The server keeps no log of addresses or codes. Every 10 minutes it writes down how many games and connections there are.

## Versions

| | |
| --- | --- |
| Servers | Any version works with any host and guest, except for hosts that are relay only: those need 0.1.5. **Update the server first** |
| Guests with 0.2.0 | Can join hosts of any version |
| Guests before 0.2.0 | Cannot join hosts with 0.2.0 or later. A server with 0.2.0 refuses them with the error `version`, and they are told to update. With an older server they only see that the host could not be reached |
| Hosts and guests before 0.2.0 | Work together as before. Hosts that are relay only need guests with 0.1.5 |

For this hosts say `"needs_tag": true` when they register, and guests `"knows_tag": true` when they ask for a host. The
first is not covered by the signature, as older servers would refuse it then. Whoever changes it only changes what older
guests are told.

What needs a newer version:

| | | |
| --- | --- | --- |
| A new code during a session | 0.1.1 | Host and server. With an older server the host is told at once, and keeps its code |
| "The host removed you", "not letting anybody new in" | 0.1.1 | The guest. Older ones say that the host has closed the game |
| `host_id` | 0.1.2 | Each side for itself; the other one and the server may be older |
| Strangers cannot block newcomers | 0.1.2 | The host |
| A full game makes room for somebody who comes back after a crash | 0.1.3 | The host |
| Guests who never connect to the game are let go | 0.1.4 | The host. Older guests say that the host has closed the game |
| A relay-only host hides the guests, too | 0.1.5 | Everybody. Older servers and guests are refused, see [above](#relay-only) |
| Nobody gets the host's addresses without the code | 0.2.0 | The host. Older guests cannot join it |
| Back online after 48 hours, or with another key of the server | 0.2.0 | The host. Older ones have to be restarted, see [above](#tokens-for-the-relay) |
| More than one `PIN` in an address | 0.2.0 | Everybody who is given that address |
| Dedicated servers keep their codes if the server's key changes | 0.2.0 | The server, before that happens |
| Back online after 48 hours, or with another key of the server | 0.2.0 | The host. Older ones have to be restarted, see [above](#tokens-for-the-relay) |
