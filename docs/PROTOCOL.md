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
4. **Punch.** Inside that connection both tell each other the addresses they know of themselves, including what
   discovery saw from outside, and try them all. When one works, the game moves over without noticing. UPnP and
   NAT-PMP are asked for a port as well.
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
{"service":"lilypad","status":"ok","version":"0.1.0"}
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
* **After a restart** of the server hosts register again by themselves and have the same codes.

## What it protects against

| Who | |
| --- | --- |
| **Somebody without a code** | Learns nothing: not whether a game is online, nor any address. Guessing: 10 tries per address, then one every 6 seconds; for everybody together 100 per second. With 100 games online that takes years on average to find any one |
| **Somebody on the way** | Sees encrypted traffic. Cannot pose as the server (pin or certificate) or the host (its key) |
| **The server itself, or who takes it over** | Sees who plays with whom, when and how much, but not what. It could send guests to a host of its own, as it is what turns codes into keys. It could not read or change a game between two honest players |
| **A guest** | May open 16 connections at once and 5 new ones per second (20 at first). Everything else is up to the game: a guest reaches the game server's port, and only that one |
| **A malicious host** | Is a game server run by a stranger: the same danger as joining any address |
| **Other software looking for a free relay** | The relay wants a token that the directory gives to hosts and guests, bound to their key and good for 48 hours. Per connection and in total its traffic is limited. Somebody determined can register as a host and get one; the limits then bound what it costs |

Not protected: players with a direct connection see each other's address ("relay only" avoids it). Enough traffic
from enough addresses can fill the server or its line, as with any home server. Somebody who had a token keeps it for
up to 48 hours.

Limits per address count an IPv6 /64 as one. The server keeps no log of addresses or codes.
