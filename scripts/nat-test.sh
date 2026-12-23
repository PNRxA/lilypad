#!/bin/bash
# Host and guest behind a router each, the server on the "internet" between them, all in network namespaces.
# Checks which kinds of router get a direct connection, and that the others are relayed.
# Needs root, iproute2, iptables, python3 and Linux. Usage: scripts/nat-test.sh [case...]
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=${BIN:-target/debug}
DELAY=${DELAY:-10ms}   # each way, at each router
CASES=(${@:-forwarded cone symmetric mixed udp-blocked server-dies relay-only relay-restarts})
TMP=$(mktemp -d)
N=lily$$
FAILED=0

cleanup() {
    for ns in srv host guest ra rb net; do
        ip netns pids "$N$ns" 2>/dev/null | xargs -r kill -9 2>/dev/null || true
        ip netns del "$N$ns" 2>/dev/null || true
    done
}
trap 'cleanup; rm -rf "$TMP"' EXIT
in_ns() { local ns=$1; shift; ip netns exec "$N$ns" "$@"; }

# plug NS DEV ADDRESS NS2 DEV2: a cable, with the address on the first end.
plug() {
    ip link add "$2" netns "$N$1" type veth peer name "$5" netns "$N$4"
    in_ns "$1" ip addr add "$3" dev "$2"
    in_ns "$1" ip link set "$2" up
    in_ns "$4" ip link set "$5" up
}

# router NS KIND: how it maps ports, and what it lets in: only answers.
router() {
    in_ns "$1" sysctl -qw net.ipv4.ip_forward=1
    local random=(); [ "$2" = symmetric ] && random=(--random-fully)
    in_ns "$1" iptables -t nat -A POSTROUTING -o wan -j MASQUERADE "${random[@]}"
    for chain in INPUT FORWARD; do in_ns "$1" iptables -A $chain -i wan -m conntrack --ctstate NEW,INVALID -j DROP; done
    if [ "$2" = udp-blocked ]; then in_ns "$1" iptables -I FORWARD -p udp -j DROP; fi
    in_ns "$1" tc qdisc add dev wan root netem delay "$DELAY" 2>/dev/null || echo "  (no netem: no delay)"
}

setup() { # KIND of the host's router, KIND of the guest's
    cleanup
    for ns in srv host guest ra rb net; do ip netns add "$N$ns"; in_ns $ns ip link set lo up; done
    in_ns net ip link add lan0 type bridge; in_ns net ip link set lan0 up
    plug srv wan 203.0.113.10/24 net srv
    plug ra wan 203.0.113.1/24 net ra
    plug rb wan 203.0.113.2/24 net rb
    for dev in srv ra rb; do in_ns net ip link set $dev master lan0; done
    plug host lan 10.1.0.2/24 ra lan; in_ns ra ip addr add 10.1.0.1/24 dev lan
    plug guest lan 10.2.0.2/24 rb lan; in_ns rb ip addr add 10.2.0.1/24 dev lan
    in_ns host ip route add default via 10.1.0.1
    in_ns guest ip route add default via 10.2.0.1
    router ra "$1"; router rb "$2"
    # On public addresses nobody routes to the private ones.
    in_ns guest ping -c1 -W1 10.1.0.2 >/dev/null 2>&1 && { echo "the networks are not separate"; exit 1; }
    in_ns host python3 -c '
import socket, threading
def echo(c):
    c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    while d := c.recv(65536): c.sendall(d)
s = socket.create_server(("", 7777))
while True: threading.Thread(target=echo, args=(s.accept()[0],), daemon=True).start()' &
    disown
    serve
}

serve() {
    export LILYPAD_SERVER
    LILYPAD_SERVER=$("$BIN/lilypad-server" --data "$TMP/data" --public-host 203.0.113.10 address)
    : >"$TMP/server.log"
    in_ns srv "$BIN/lilypad-server" --data "$TMP/data" >>"$TMP/server.log" 2>&1 &
    disown
    wait_for 'listening' "$TMP/server.log"
}

wait_for() { # PATTERN FILE [SECONDS]
    for _ in $(seq $((${3:-20} * 10))); do grep -q "$1" "$2" 2>/dev/null && return; sleep 0.1; done
    echo "  no '$1' in $(basename "$2"):"; sed 's/^/    /' "$2"; return 1
}

play() { # [OPTIONS for the guest]: both online, ADDR is where the guest's game connects
    : >"$TMP/host.log"; : >"$TMP/guest.log"
    in_ns host "$BIN/lilypad" host --port 7777 >"$TMP/host.log" 2>&1 &
    disown
    wait_for ^online "$TMP/host.log"
    CODE=$(sed -n 's/^code //p' "$TMP/host.log")
    in_ns guest "$BIN/lilypad" join "$CODE" "$@" >"$TMP/guest.log" 2>&1 &
    disown
    wait_for '^connect to' "$TMP/guest.log"
    ADDR=$(sed -n 's/^connect to \([^ ]*\).*/\1/p' "$TMP/guest.log")
}

# Small messages there and back at 60 per second for some seconds, on one connection.
latency() { # SECONDS
    in_ns guest python3 - "$ADDR" "$1" <<'P'
import socket, statistics, sys, time
host, port = sys.argv[1].split(":")
s = socket.create_connection((host, int(port)), 5); s.settimeout(15)
s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
times = []
for n in range(int(float(sys.argv[2]) * 60)):
    message = n.to_bytes(4, "big") * 30
    start = time.monotonic(); s.sendall(message); got = b""
    while len(got) < len(message):
        part = s.recv(4096)
        if not part: sys.exit("  the connection was lost")
        got += part
    if got != message: sys.exit("  wrong answer")
    times.append((time.monotonic() - start) * 1000)
    time.sleep(max(0, 1 / 60 - times[-1] / 1000))
times.sort()
print(f"  round trip: median {statistics.median(times):.1f} ms, 99% {times[int(len(times) * .99)]:.1f} ms, worst {times[-1]:.1f} ms, {len(times)} messages")
P
}

now() { grep -E '^(direct|relayed)' "$TMP/guest.log" | tail -1 | cut -d, -f1; }
expect() { # direct|relayed after a while, and stays so
    if [ "$1" = direct ]; then wait_for ^direct "$TMP/guest.log" 15; else sleep 10; fi
    [ "$(now)" = "$1" ] || { echo "  expected $1, is $(now)"; return 1; }
}

one() {
    case $1 in
        forwarded) # For comparison: no lilypad, but a forwarded port.
            setup cone cone; ADDR=203.0.113.1:7777
            in_ns ra iptables -t nat -A PREROUTING -i wan -p tcp --dport 7777 -j DNAT --to 10.1.0.2
            in_ns ra iptables -I FORWARD -p tcp --dport 7777 -j ACCEPT
            latency 5 ;;
        cone) setup cone cone; play; expect direct; latency 5 ;;
        symmetric) setup symmetric symmetric; play; expect relayed; latency 5; expect relayed ;;
        mixed) setup cone symmetric; play; sleep 8; echo "  one symmetric router: $(now)"; latency 3 ;;
        udp-blocked) setup udp-blocked udp-blocked; play; expect relayed; latency 5 ;;
        relay-only) setup cone cone; play --relay-only; expect relayed; latency 3 ;;
        server-dies)
            setup cone cone; play; expect direct
            latency 45 & local playing=$!
            sleep 3; ip netns pids "${N}srv" | xargs kill -9; echo "  server killed"
            wait_for ^offline "$TMP/host.log" 40
            wait $playing; expect direct
            serve; echo "  server started again"
            for _ in $(seq 400); do [ "$(grep -c ^online "$TMP/host.log")" = 2 ] && break; sleep 0.1; done
            : >"$TMP/guest2.log"
            in_ns guest "$BIN/lilypad" join "$CODE" >"$TMP/guest2.log" 2>&1 & disown
            wait_for '^connect to' "$TMP/guest2.log"; echo "  same code works again"
            latency 2 ;;
        relay-restarts)
            setup symmetric symmetric; play; expect relayed
            latency 20 & local playing=$!
            sleep 3; ip netns pids "${N}srv" | xargs kill -9; sleep 2; serve; echo "  server killed and started again"
            wait $playing ;;
        *) echo "unknown case $1"; return 1 ;;
    esac
}

for c in "${CASES[@]}"; do
    echo "$c"
    (set -e; one "$c") & # In the background, or bash ignores -e.
    if wait $!; then echo "  ok"; else echo "  FAILED"; FAILED=1; sed 's/^/    server: /' "$TMP/server.log" | tail -5; fi
done
exit $FAILED
