#!/bin/sh
set -eu

# Linux-only, root-only network-namespace rig. It creates no host routes or
# host nftables rules; every rule lives inside a namespace deleted on exit.

RIG=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
: "${PEER:?the program of examples/nat_peer.rs}" "${AGENTHUB_REFERENCE:?the folder of the version to compare with}"
RUN_ROOT=${RUN_ROOT:-"$RIG/runs/$(date -u +%Y%m%dT%H%M%SZ)-$$"}
MODES=${MODES:-"open consistent random"}
CASES=${CASES:-"nn nr rn"}
REPEATS=${REPEATS:-2}
SCENARIO_TIMEOUT=${SCENARIO_TIMEOUT:-60}
TAG="s1$$"
INET="$TAG-inet"
R1="$TAG-r1"
R2="$TAG-r2"
H1="$TAG-h1"
H1B="$TAG-h1b"
H2="$TAG-h2"
PIDS=""
LINK_INDEX=0
EP_PID=""

need() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "missing required command: $1" >&2
    exit 2
  }
}

cleanup() {
  trap - EXIT INT TERM
  for pid in $PIDS; do kill -9 "$pid" 2>/dev/null || true; done
  for pid in $PIDS; do wait "$pid" 2>/dev/null || true; done
  for ns in "$H1" "$H1B" "$H2" "$R1" "$R2" "$INET"; do
    ip netns del "$ns" 2>/dev/null || true
  done
}
trap cleanup EXIT INT TERM

[ "$(uname -s)" = Linux ] || { echo "this rig runs only on Linux" >&2; exit 2; }
[ "$(id -u)" -eq 0 ] || { echo "run as root (network namespaces and nftables)" >&2; exit 2; }
for cmd in ip nft conntrack node python3 jq timeout openssl awk sed grep seq; do need "$cmd"; done
mkdir -p "$RUN_ROOT/logs" "$RUN_ROOT/probes" "$RUN_ROOT/home/h1" "$RUN_ROOT/home/h2"

make_link() {
  LINK_INDEX=$((LINK_INDEX + 1))
  tmpa="v${TAG}${LINK_INDEX}a"
  tmpb="v${TAG}${LINK_INDEX}b"
  nsa=$1; ifa=$2; addra=$3; nsb=$4; ifb=$5; addrb=$6
  ip link add "$tmpa" type veth peer name "$tmpb"
  ip link set "$tmpa" netns "$nsa"
  ip link set "$tmpb" netns "$nsb"
  ip -n "$nsa" link set "$tmpa" name "$ifa"
  ip -n "$nsb" link set "$tmpb" name "$ifb"
  ip -n "$nsa" addr add "$addra" dev "$ifa"
  ip -n "$nsb" addr add "$addrb" dev "$ifb"
  ip -n "$nsa" link set "$ifa" up
  ip -n "$nsb" link set "$ifb" up
}

for ns in "$INET" "$R1" "$R2" "$H1" "$H1B" "$H2"; do
  ip netns add "$ns"
  ip -n "$ns" link set lo up
done
make_link "$INET" r1pub 198.18.1.1/24 "$R1" wan0 198.18.1.2/24
make_link "$INET" r2pub 198.18.2.1/24 "$R2" wan0 198.18.2.2/24
make_link "$R1" lan0 10.1.0.1/24 "$H1" eth0 10.1.0.2/24
make_link "$R1" lan1 10.1.0.254/32 "$H1B" eth0 10.1.0.3/32
make_link "$R2" lan0 10.2.0.1/24 "$H2" eth0 10.2.0.2/24

for address in $(seq -f 203.0.113.%g 10 23); do
  ip -n "$INET" addr add "$address/32" dev lo
done

ip netns exec "$INET" sysctl -qw net.ipv4.ip_forward=1
for router in "$R1" "$R2"; do
  ip netns exec "$router" sysctl -qw net.ipv4.ip_forward=1
  ip netns exec "$router" sysctl -qw net.ipv4.conf.all.rp_filter=0
done
ip -n "$H1" route add default via 10.1.0.1
ip -n "$H1" route add 10.1.0.3/32 via 10.1.0.1
ip -n "$H1B" route add 10.1.0.2/32 via 10.1.0.254 dev eth0 onlink
ip -n "$H1B" route add default via 10.1.0.254 dev eth0 onlink
ip -n "$R1" route add 10.1.0.3/32 dev lan1
ip -n "$H2" route add default via 10.2.0.1
ip -n "$R1" route add default via 198.18.1.1
ip -n "$R2" route add default via 198.18.2.1
ip -n "$INET" route add 10.1.0.0/24 via 198.18.1.2
ip -n "$INET" route add 10.2.0.0/24 via 198.18.2.2

apply_nat() {
  router=$1; subnet=$2; mode=$3
  if [ "$mode" = open ]; then
    ip netns exec "$router" nft -f - <<'NFT'
flush ruleset
table inet filter {
  chain forward {
    type filter hook forward priority filter; policy accept;
  }
}
NFT
  else
    if [ "$mode" = consistent ]; then nat_stmt='masquerade persistent'
    elif [ "$mode" = random ]; then nat_stmt='masquerade random,fully-random'
    else echo "unknown NAT mode: $mode" >&2; exit 2
    fi
    ip netns exec "$router" nft -f - <<NFT
flush ruleset
table inet filter {
  chain forward {
    type filter hook forward priority filter; policy drop;
    iifname { "lan0", "lan1" } oifname "wan0" accept
    iifname "wan0" oifname { "lan0", "lan1" } ct state established,related accept
    iifname "lan0" oifname "lan1" ip daddr 10.1.0.3 accept
    iifname "lan1" oifname "lan0" ip daddr 10.1.0.2 accept
  }
  # What nobody asked for is dropped, as a router does: taken in, it would keep the port that the way out needs.
  chain input {
    type filter hook input priority filter; policy drop;
    iifname { "lan0", "lan1", "lo" } accept
    ct state established,related accept
  }
}
table ip nat {
  chain postrouting {
    type nat hook postrouting priority srcnat; policy accept;
    oifname "wan0" ip saddr $subnet $nat_stmt
  }
}
NFT
  fi
  ip netns exec "$router" conntrack -F >/dev/null 2>&1 || true
}

configure_hairpin() {
  mode=$1
  if [ "$mode" = on ]; then verdict=accept
  elif [ "$mode" = off ]; then verdict=drop
  else echo "unknown hairpin mode: $mode" >&2; exit 2
  fi
  ip netns exec "$R1" nft insert rule inet filter forward \
    iifname "lan0" oifname "lan1" ct status dnat "$verdict"
  ip netns exec "$R1" nft insert rule inet filter forward \
    iifname "lan1" oifname "lan0" ct status dnat "$verdict"
  if [ "$mode" = on ]; then
    ip netns exec "$R1" nft add rule ip nat postrouting \
      oifname '{ "lan0", "lan1" }' ip saddr 10.1.0.0/24 ct status dnat masquerade
  fi
}

wait_file() {
  file=$1; seconds=$2; elapsed=0
  while [ ! -s "$file" ]; do
    [ "$elapsed" -lt "$((seconds * 10))" ] || return 1
    sleep 0.1
    elapsed=$((elapsed + 1))
  done
}

start_bg() {
  ns=$1; log=$2; shift 2
  ip netns exec "$ns" "$@" >"$log" 2>&1 &
  EP_PID=$!
  PIDS="$PIDS $EP_PID"
}

remove_pid() {
  remove=$1
  kept=""
  for pid in $PIDS; do
    [ "$pid" = "$remove" ] || kept="$kept $pid"
  done
  PIDS=$kept
}

start_bg "$INET" "$RUN_ROOT/logs/dht-bootstrap.log" node "$RIG/dht-node.mjs" 203.0.113.10 49737
wait_file "$RUN_ROOT/logs/dht-bootstrap.log" 20 || { echo "bootstrap DHT did not start" >&2; exit 1; }
# A router is told apart by what more than four of them see of it.
for number in $(seq 1 13); do
  start_bg "$INET" "$RUN_ROOT/logs/dht-$number.log" node "$RIG/dht-node.mjs" "203.0.113.$((10 + number))" 49737 203.0.113.10:49737
done
for number in $(seq 1 13); do log="$RUN_ROOT/logs/dht-$number.log"; wait_file "$log" 20 || { echo "DHT node failed: $log" >&2; exit 1; }; done

probe_nat() {
  router=$1; hostns=$2; private_ip=$3; public_ip=$4; mode=$5; label=$6
  apply_nat "$router" "${private_ip%.*}.0/24" "$mode"
  dir="$RUN_ROOT/probes/$label-$mode"
  mkdir -p "$dir"
  start_bg "$INET" "$dir/observer-1.log" python3 "$RIG/nat_probe.py" observe --bind 203.0.113.11:41001 --count 1 --out "$dir/observer-1.json"
  o1=$EP_PID
  start_bg "$INET" "$dir/observer-2.log" python3 "$RIG/nat_probe.py" observe --bind 203.0.113.12:41002 --count 1 --out "$dir/observer-2.json"
  o2=$EP_PID
  start_bg "$INET" "$dir/observer-3.log" python3 "$RIG/nat_probe.py" observe --bind 203.0.113.13:41003 --count 1 --out "$dir/observer-3.json"
  o3=$EP_PID
  start_bg "$hostns" "$dir/client.log" python3 "$RIG/nat_probe.py" client \
    --bind "$private_ip:41000" \
    --target 203.0.113.11:41001 --target 203.0.113.12:41002 --target 203.0.113.13:41003 \
    --map-out "$dir/map.json" --out "$dir/result.json" --timeout 8 --unsolicited-wait 3
  client_pid=$EP_PID
  wait_file "$dir/map.json" 12 || { echo "NAT probe mapping failed: $label/$mode" >&2; exit 1; }
  external_port=$(jq -r '.observed[0].source_port' "$dir/map.json")
  if [ "$mode" = open ]; then unsolicited_target="$private_ip:41000"
  else unsolicited_target="$public_ip:$external_port"
  fi
  ip netns exec "$INET" python3 "$RIG/nat_probe.py" send \
    --bind 203.0.113.10:42000 --target "$unsolicited_target" --message UNSOLICITED
  wait "$client_pid"
  wait "$o1" "$o2" "$o3"
  remove_pid "$client_pid"
  remove_pid "$o1"
  remove_pid "$o2"
  remove_pid "$o3"

  hosts=$(jq -r '[.observed[].source_host] | unique | join(",")' "$dir/result.json")
  ports=$(jq -r '[.observed[].source_port] | unique | length' "$dir/result.json")
  unsolicited=$(jq -r '.unsolicited_received' "$dir/result.json")
  case "$mode" in
    open)
      [ "$hosts" = "$private_ip" ] && [ "$ports" -eq 1 ] && [ "$unsolicited" = true ] || {
        echo "open probe failed for $label: hosts=$hosts ports=$ports unsolicited=$unsolicited" >&2; exit 1; }
      ;;
    consistent)
      [ "$hosts" = "$public_ip" ] && [ "$ports" -eq 1 ] && [ "$unsolicited" = false ] || {
        echo "consistent probe failed for $label: hosts=$hosts ports=$ports unsolicited=$unsolicited" >&2; exit 1; }
      ;;
    random)
      [ "$hosts" = "$public_ip" ] && [ "$ports" -gt 1 ] && [ "$unsolicited" = false ] || {
        echo "random probe failed for $label: hosts=$hosts ports=$ports unsolicited=$unsolicited" >&2; exit 1; }
      ;;
  esac
  printf '%s\t%s\t%s\t%s\t%s\n' "$label" "$mode" "$hosts" "$ports" "$unsolicited" >> "$RUN_ROOT/nat-probes.tsv"
}

printf 'router\tmode\tobserved_hosts\tdistinct_ports\tunsolicited_received\n' > "$RUN_ROOT/nat-probes.tsv"
for mode in $MODES; do
  probe_nat "$R1" "$H1" 10.1.0.2 198.18.1.2 "$mode" router-a
  probe_nat "$R2" "$H2" 10.2.0.2 198.18.2.2 "$mode" router-b
done

start_endpoint() {
  kind=$1; ns=$2; bind_ip=$3; topic=$4; server=$5; client=$6; name=$7; run_id=$8; log=$9
  mkdir -p "$RUN_ROOT/home/$name"
  if [ "$kind" = node ]; then
    start_bg "$ns" "$log" env HOME="$RUN_ROOT/home/$name" node "$RIG/real-hub-linux.mjs" \
      203.0.113.10:49737 "$bind_ip" "$topic" "$server" "$client" "$name"
  else
    start_bg "$ns" "$log" env HOME="$RUN_ROOT/home/$name" "$PEER" \
      203.0.113.10:49737 "$bind_ip" "$topic" "$server" "$client" "$name"
  fi
}

endpoint_ok() {
  kind=$1; log=$2
  if [ "$kind" = node ]; then
    grep -q '"event":"connected"' "$log" && grep -q '"event":"frame"' "$log"
  else
    grep -q '"event":"connected"' "$log"
  fi
}

printf 'run\tcase\tnat_a\tnat_b\tstatus\tseconds\n' > "$RUN_ROOT/results.tsv"
run_number=0
for repeat in $(seq 1 "$REPEATS"); do
  for mode_a in $MODES; do
    for mode_b in $MODES; do
      apply_nat "$R1" 10.1.0.0/24 "$mode_a"
      apply_nat "$R2" 10.2.0.0/24 "$mode_b"
      for scenario in $CASES; do
        run_number=$((run_number + 1))
        topic=$(openssl rand -hex 32)
        case "$scenario" in
          nn) kind_a=node; kind_b=node ;;
          nr) kind_a=node; kind_b=rust ;;
          rn) kind_a=rust; kind_b=node ;;
          rr) kind_a=rust; kind_b=rust ;;
          *) echo "unknown case: $scenario" >&2; exit 2 ;;
        esac
        dir="$RUN_ROOT/logs/run-$run_number-$scenario-$mode_a-$mode_b"
        mkdir -p "$dir"
        start=$(date +%s)
        start_endpoint "$kind_a" "$H1" 10.1.0.2 "$topic" 0 1 "a-$scenario" "$run_number" "$dir/a.log"
        pid_a=$EP_PID
        sleep 2
        start_endpoint "$kind_b" "$H2" 10.2.0.2 "$topic" 1 0 "b-$scenario" "$run_number" "$dir/b.log"
        pid_b=$EP_PID
        status=timeout
        elapsed=0
        while [ "$elapsed" -lt "$((SCENARIO_TIMEOUT * 2))" ]; do
          if endpoint_ok "$kind_a" "$dir/a.log" && endpoint_ok "$kind_b" "$dir/b.log"; then
            status=pass
            break
          fi
          sleep 0.5
          elapsed=$((elapsed + 1))
        done
        seconds=$(( $(date +%s) - start ))
        kill -9 "$pid_a" "$pid_b" 2>/dev/null || true
        wait "$pid_a" "$pid_b" 2>/dev/null || true
        remove_pid "$pid_a"
        remove_pid "$pid_b"
        printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$repeat" "$scenario" "$mode_a" "$mode_b" "$status" "$seconds" >> "$RUN_ROOT/results.tsv"
      done
    done
  done
done

printf 'run\tcase\thairpin\tstatus\tseconds\n' > "$RUN_ROOT/lan-results.tsv"
for repeat in $(seq 1 "$REPEATS"); do
  for hairpin in off on; do
    apply_nat "$R1" 10.1.0.0/24 consistent
    configure_hairpin "$hairpin"
    for scenario in $CASES; do
      run_number=$((run_number + 1))
      topic=$(openssl rand -hex 32)
      case "$scenario" in
        nn) kind_a=node; kind_b=node ;;
        nr) kind_a=node; kind_b=rust ;;
        rn) kind_a=rust; kind_b=node ;;
        rr) kind_a=rust; kind_b=rust ;;
        *) echo "unknown case: $scenario" >&2; exit 2 ;;
      esac
      dir="$RUN_ROOT/logs/run-$run_number-lan-$scenario-$hairpin"
      mkdir -p "$dir"
      start=$(date +%s)
      start_endpoint "$kind_a" "$H1" 10.1.0.2 "$topic" 0 1 "lan-a-$scenario" "$run_number" "$dir/a.log"
      pid_a=$EP_PID
      sleep 2
      start_endpoint "$kind_b" "$H1B" 10.1.0.3 "$topic" 1 0 "lan-b-$scenario" "$run_number" "$dir/b.log"
      pid_b=$EP_PID
      status=timeout
      elapsed=0
      while [ "$elapsed" -lt "$((SCENARIO_TIMEOUT * 2))" ]; do
        if endpoint_ok "$kind_a" "$dir/a.log" && endpoint_ok "$kind_b" "$dir/b.log"; then
          status=pass
          break
        fi
        sleep 0.5
        elapsed=$((elapsed + 1))
      done
      seconds=$(( $(date +%s) - start ))
      kill -9 "$pid_a" "$pid_b" 2>/dev/null || true
      wait "$pid_a" "$pid_b" 2>/dev/null || true
      remove_pid "$pid_a"
      remove_pid "$pid_b"
      printf '%s\t%s\t%s\t%s\t%s\n' "$repeat" "$scenario" "$hairpin" "$status" "$seconds" >> "$RUN_ROOT/lan-results.tsv"
    done
  done
done

cat "$RUN_ROOT/nat-probes.tsv"
if command -v column >/dev/null 2>&1; then
  column -t -s "$(printf '\t')" "$RUN_ROOT/results.tsv"
  column -t -s "$(printf '\t')" "$RUN_ROOT/lan-results.tsv"
else
  cat "$RUN_ROOT/results.tsv"
  cat "$RUN_ROOT/lan-results.tsv"
fi
awk -F '\t' 'NR > 1 && $5 != "pass" { failed = 1 } END { exit failed }' "$RUN_ROOT/results.tsv"
awk -F '\t' 'NR > 1 && $4 != "pass" { failed = 1 } END { exit failed }' "$RUN_ROOT/lan-results.tsv"
