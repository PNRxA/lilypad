# Lilypad

Play multiplayer games with friends without port forwarding.

One small server, `lilypad-server`, has a forwarded port. Everybody else needs nothing: a player hosts from inside the
game, or runs a dedicated server anywhere, and gets a code such as `7K3M-QX9D`. Friends type the code. The two computers
connect directly if their routers allow it, and through the server if not. Everything between them is encrypted end to
end, and an honest server cannot read it ([what a dishonest one could
do](docs/PROTOCOL.md#the-server-has-to-be-trusted-unless-the-game-checks-the-host)).

It carries plain TCP connections, so games that speak WebSocket (or anything else over TCP) need no change to their
protocol. Built on [iroh](https://www.iroh.computer), without using any server of theirs or anybody else's.

* `crates/lilypad`: the library for games. See [docs/INTEGRATING.md](docs/INTEGRATING.md).
* `crates/server`: `lilypad-server`.
* `crates/cli`: `lilypad`, which puts any existing game server online and joins games.
* [docs/PROTOCOL.md](docs/PROTOCOL.md): how it works, what it protects against, and the `/status` page.

## Running the server

It needs one port, **5459, both TCP and UDP**, forwarded in the router to the computer it runs on. No domain and no
certificate: a DDNS name or a plain IP address will do.

```sh
curl -O https://raw.githubusercontent.com/PNRxA/lilypad/main/compose.yaml
# Put your DDNS name or public IP address in LILYPAD_PUBLIC_HOST, then:
docker compose up -d
docker compose exec lilypad /lilypad-server address
```

The last command prints the address to configure games with, such as
`lily.example.net:5459/bu3auhhf…`. The long part is the server's public key. It is how games know that
they talk to your server. The address is not a secret: who has it can use the server within its limits, nothing else.

> [!IMPORTANT]
> **Back up the data volume** (`/data`, two small files). If it is lost, the server gets a new key, and with it a
> new address: **every game has to be given the new address, and the codes of all dedicated servers change.**
>
> * `server.key` is what matters. With it alone the address comes back, and nearly always the codes, too. Keep it
>   private: whoever has it can pose as your server.
> * `codes.txt` remembers which codes belong to dedicated servers, also while they are offline. Those that
>   were online after the server got 0.2.0 then keep their codes even if it gets another key. It is private, too.
>
> `docker compose cp lilypad:/data ./lilypad-backup` copies both.

`compose.yaml` limits memory, processes, open files and the size of the log. If yours is from before 0.2.0, copy those
lines from the new one. Without Docker see to the open files yourself: every connection needs one, and 1024, a common
limit, is not enough for a busy server. 16384 is (`LimitNOFILE=16384` for systemd).

If you mount a folder of the host instead of a volume, it has to be writable for user 1000 (or set `user:`).

Without Docker, the [releases](https://github.com/PNRxA/lilypad/releases) have `lilypad-server` for Linux, Windows
and macOS; it keeps its files in `./data`, or where `--data` says.

To check it from outside, open `http://YOUR-HOST:5459/status` on a phone without Wi-Fi. That covers TCP. Forwarded
UDP shows in games connecting directly: if they are always relayed, look at the UDP rule first.

Every 10 minutes the log has a line with how many games and connections there are, without addresses or codes.

| Variable | Default | |
| --- | --- | --- |
| `LILYPAD_PORT` | 5459 | TCP and UDP |
| `LILYPAD_BIND` | all | The address of this computer to listen on |
| `LILYPAD_UDP_BIND` | the same | Another one for UDP, see below |
| `LILYPAD_PUBLIC_HOST` | | Only for the address in the log |
| `LILYPAD_DATA` | `data` | |
| `LILYPAD_RELAY_MBIT` | 32 | What the relay takes in, in Mbit/s, for everyone together. As much goes out again: set it below your upload. It also sets how many connections the relay takes: 3906 with 32, half with 16, never more than 4000. Every host and every guest who is online holds one, also if they are connected directly |
| `LILYPAD_RELAY_MBIT_EACH` | 8 | The same for one connection |
| `LILYPAD_MAX_HOSTS`, `LILYPAD_MAX_HOSTS_PER_IP` | 2000, 20 | Games online at a time. A network (IPv4 /24, IPv6 /48) may have four times as many as an address. More than 20 per address raise its limits for requests, new games and connections as well |
| `LILYPAD_PUBLIC_UDP_PORT` | | If the router forwards another UDP port number |
| `LILYPAD_SPARE_PIN` | | See [a spare key](#a-spare-key) |
| `LILYPAD_CERT`, `LILYPAD_KEY` | | PEM files, see below |
| `LILYPAD_BEHIND_PROXY` | false | See below |

### With a domain and certificate

Not needed, but possible. The address for games is then only `HOST:PORT`, and a lost `server.key` no longer changes
it (the codes still change, unless `codes.txt` is there).

* `LILYPAD_CERT` and `LILYPAD_KEY`: the server uses that certificate on TCP. Restart it when the files are renewed.
* `LILYPAD_BEHIND_PROXY=true`: a reverse proxy does the HTTPS and passes everything on, including WebSocket upgrades
  on `/relay`, and sets `X-Forwarded-For`. The address for games is the proxy's. **UDP does not go through the
  proxy**: port 5459 UDP still has to be forwarded straight to the server, under the same host name.

  Do not let anybody reach the TCP port other than through the proxy: the server believes the last address in the last
  `X-Forwarded-For` line. If the proxy runs on the same computer, `LILYPAD_BIND=127.0.0.1` and
  `LILYPAD_UDP_BIND=0.0.0.0` (or `::`) see to that. Not in a container with published ports, which could not be reached
  then: there publish the TCP port as `127.0.0.1:5459:5459/tcp` instead.

### A spare key

Optional. An address can have up to four keys, with commas in between, and games trust a server with any of them. So the
key can be changed later without giving every game a new address on the same day. **Games with a Lilypad before 0.2.0
refuse an address with more than one key.**

1. `lilypad-server new-key next.key` makes a key and prints its public half, the pin. Keep the file somewhere else than
   the server.
2. With `LILYPAD_SPARE_PIN` (or `--spare-pin`) set to that pin, `lilypad-server address` prints the address with both.
   Give that to the games.
3. When it is needed, put the file in place of `server.key` in the data folder, where user 1000 has to be able to read
   it, and restart. Leave `codes.txt` there, so that dedicated servers keep their codes.

Hosts with 0.2.0 that know the address with both keys come back by themselves, usually within seconds, and can be joined
again. Those with an identity file have the same code, all others a new one. Direct games go on; relayed ones end, and
the guests have to join again. If the old key was stolen, games trust it until they get an address without it.

With a certificate or a reverse proxy the address has no key in it, but the server still has one. If that changes, hosts
from before 0.2.0 have to be restarted.

### Updating from 0.1

**Update the server first**, then the games. Old and new servers work with old and new games. But guests with 0.1 cannot
join hosts with 0.2.0: they are told to update ([more](docs/PROTOCOL.md#versions)). New guests can join old hosts.

**Dedicated servers with 0.1 that have been up for more than 48 hours have to be restarted after the lilypad server
was**, now and after every later restart. They do not come back by themselves. With 0.2.0 they do.

## The command line tool

```sh
export LILYPAD_SERVER=lily.example.net:5459/bu3auhhf…

# Next to a game server, on the same computer. --identity keeps the code the same for ever: one file for each world.
lilypad --game tumblefire --game-version 9 host --port 7777 --identity world.lilypad.key

# At a friend's
lilypad --game tumblefire --game-version 9 join 7K3M-QX9D
# connect to 127.0.0.1:40123 (ws://127.0.0.1:40123/)
```

Game and version have to be the same on both sides. Start the game within 5 minutes after joining, or the host lets you go.

Some games check who the host is when somebody joins by code from inside the game. They cannot do that with a server that
only has `lilypad host` next to it, and refuse to join. Then use `lilypad join` as above, or a version of the game server
that has Lilypad built in ([more](docs/INTEGRATING.md#without-a-change-to-the-server)).

> [!WARNING]
> The game server sees all guests as coming from its own computer, 127.0.0.1. Many servers give local connections
> special rights or no limits. Only use the tool with a dedicated server that treats everybody alike, never with a
> single-player or hosted game. Games that use the library can tell guests apart.

## Good to know

* **Some networks cannot connect directly**: strict company networks, many mobile networks, two routers that both
  give every connection a new port. Those games go through your server, which costs its bandwidth and adds the way
  there and back.
* **Players who are connected directly see each other's IP address**, as with any direct connection. "Relay only"
  (`--relay-only`, or an option of the library) avoids that. If the host sets it, nobody in the game sees anybody's address; a
  guest who sets it hides their own. It is slower, and the lilypad server sees all addresses in any case. For hosts it needs
  0.1.5 on all sides: older servers and guests are refused.
* **Whoever runs the server has to be trusted**, as long as the games do not check the host's key themselves. It could sit
  in between and read along: [how that works, and what games can do](docs/PROTOCOL.md#what-it-protects-against).
* When the server is down, games with a direct connection go on, and nobody new can join. Relayed games freeze: they
  survive some 10 seconds, such as a restart, but not half a minute. Games may give up sooner by themselves.
* A code lets in whoever has it, while the game is online. Hosting from inside a game makes a new code every time.
* The router is asked for a port by UPnP and the like. `--no-port-mapping`, or an option of the library, turns that off.
* If the server runs in the same home as a player who hosts, their games may stay relayed. That costs little, as the
  server is next door.
* Behind some Docker setups all visitors seem to have one address (the bridge's), so they share the limits per
  address. If people are turned away for no reason, use `network_mode: host`.

## Development

```sh
cargo test --workspace
cargo build --workspace && sudo scripts/nat-test.sh   # Linux: real NATs in network namespaces
```

A release:

1. Set `version` in `Cargo.toml`, run `cargo check` to have it in `Cargo.lock` too, and push.
2. On GitHub, open *Actions*, *Release*, *Run workflow*, and tick *publish*. Or run
   `gh workflow run release.yml -f publish=true`. *notes* is optional: Markdown that comes above GitHub's list of
   changes. The form has a single line for it; for more, give a file:
   `gh workflow run release.yml -f publish=true -F notes=@notes.md`. The text can also be edited on the release
   afterwards.

The workflow builds and tests everything. Once Linux and Windows have succeeded, it pushes
`ghcr.io/pnrxa/lilypad-server` and makes the tag and the release `vX.Y.Z`, with the programs and `SHA256SUMS`. The
programs for macOS are added when they are ready, which can take hours, as GitHub has few Macs. Without *publish* it is
a trial: nothing is published, and *notes* is ignored.

Publishing a release on GitHub by hand, with the tag `vX.Y.Z`, still works: the workflow then attaches the programs to
it and pushes the image. Prereleases can only be made that way.

If something fails on the way, choose *Re-run failed jobs*. If that was only macOS, it is repeated alone and nothing
that is published changes. While a Mac is still awaited, GitHub offers this only after *Cancel workflow*. If `main` got
a change to a workflow file in the meantime, GitHub may refuse to make the release; then start the workflow anew.

## Licence

[MIT](LICENSE)
