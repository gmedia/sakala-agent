#!/usr/bin/env bash
# Runs sakala-egress-watch under its example systemd unit on a real kernel, next
# to a real Docker, and checks what it counts. CI runs it on a fresh runner.
#
#   SAKALA_DISPOSABLE_HOST=yes scripts/smoke-egress-watch.sh <folder with the built binaries>
#
# It changes the machine: it installs packages and a systemd unit, restarts
# Docker, and shrinks the connection table for a moment. Never run it on a node.
# Every connection goes to a network namespace on this machine that owns the
# documentation and benchmark ranges; nothing leaves the machine.
#
# With RUNSC=yes the gVisor release GVISOR_RELEASE is installed and a workload
# runs under it as well.
# shellcheck disable=SC2016 # $a in the conditions belongs to jq
set -euo pipefail

if [ "${SAKALA_DISPOSABLE_HOST:-}" != yes ] || [ "$#" -ne 1 ]; then
    sed -n '2,14s/^# \{0,1\}//p' "$0" >&2
    exit 2
fi

binaries=$(realpath "$1")
repository=$(realpath "$(dirname "$0")/..")
unit=sakala-egress-watch.service
summary=/run/sakala-egress-watch/summary.json
image=python:3.12-alpine
agent=smoke
target=198.51.100.7
name_server=198.51.100.53
project=ff66ed4a-6303-4be6-8ef4-63c28b112680
deployment=4f1f21ef-730d-42d5-a46d-d965353cb993
next_project=33333333-3333-4333-8333-333333333333
next_deployment=44444444-4444-4444-8444-444444444444
runsc_project=11111111-1111-4111-8111-111111111111
runsc_deployment=22222222-2222-4222-8222-222222222222
# The capabilities the agent leaves a workload; NET_RAW is not among them.
workload_options=(--security-opt no-new-privileges:true --cap-drop ALL --cap-add CHOWN
    --cap-add DAC_OVERRIDE --cap-add FOWNER --cap-add SETGID --cap-add SETUID)

step() { printf '\n=== %s\n' "$*"; }
fail() {
    printf 'FAILED: %s\n' "$*" >&2
    sudo cat "$summary" >&2 || true
    sudo journalctl --no-pager -u "$unit" | tail -n 40 >&2
    exit 1
}
# check <what must hold> <jq condition on the summary> [jq arguments]
check() {
    local what=$1 condition=$2
    shift 2
    jq -e "$@" "$condition" "$summary" >/dev/null || fail "$what: $condition"
    printf 'ok: %s\n' "$what"
}
# Waits for the summary of the next window that ends.
next_window() {
    local before
    before=$(jq -r .last_minute.ended_at "$summary" 2>/dev/null || true)
    for _ in $(seq 80); do
        sleep 1
        if [ "$(jq -r .last_minute.ended_at "$summary" 2>/dev/null || true)" != "$before" ]; then
            return
        fi
    done
    fail "no new summary within 80 seconds"
}
# Runs one of the agent's smoke tests. A name that matches none passes as well,
# so the count is checked.
agent_test() { # <start of the test's name>
    (cd "$repository" && cargo test -q -p sakala-agent --test egress_watch_smoke_test -- \
        --ignored --nocapture "$1") | tee "$work/test"
    grep -q '1 passed' "$work/test" || fail "the test $1 did not run"
}
address() { docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$1"; }
start_workload() { # <name> <project> <deployment> [docker options]
    local name=$1 owner=$2 release=$3
    shift 3
    docker run -d --name "$name" --restart unless-stopped --network "sakala-project-$owner" \
        "${workload_options[@]}" --dns "$name_server" --dns-opt timeout:1 --dns-opt attempts:1 \
        --label dev.sakala.managed=true --label "dev.sakala.project-id=$owner" \
        --label "dev.sakala.deployment-id=$release" --label dev.sakala.workload-kind=web "$@" \
        -v "$work:/work:ro" "$image" sleep infinity >/dev/null
}
create_network() { # <project>
    docker network create --label dev.sakala.managed=true --label dev.sakala.network-kind=project \
        --label "dev.sakala.project-id=$1" --label "dev.sakala.agent-id=$agent" \
        "sakala-project-$1" >/dev/null
}

work=$(mktemp -d)
chmod 0755 "$work"
cp "$binaries/examples/flood" "$work/flood"
cat >"$work/scan.py" <<'PYTHON'
import socket, sys

host, first, last = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
for port in range(first, last + 1):
    with socket.socket() as connection:
        connection.settimeout(1)
        connection.connect_ex((host, port))
PYTHON

step "a target on this machine only"
sudo apt-get install -y -q conntrack jq >/dev/null
conntrack --version
uname -r
sudo ip netns add target
sudo ip link add totarget type veth peer name target0 netns target
sudo ip addr add 192.0.2.1/30 dev totarget
sudo ip link set totarget up
sudo ip -n target addr add 192.0.2.2/30 dev target0
sudo ip -n target link set target0 up
sudo ip -n target link set lo up
for range in 198.51.100.0/24 198.18.0.0/15; do
    sudo ip route add "$range" via 192.0.2.2
    sudo ip -n target route add local "$range" dev lo
done
sudo ip -n target route add default via 192.0.2.1

step "the example unit"
sudo install -D -m 0755 "$binaries/sakala-egress-watch" /opt/sakala/bin/sakala-egress-watch
sudo install -m 0644 "$repository/examples/egress-watch/$unit" "/etc/systemd/system/$unit"
systemd-analyze verify "/etc/systemd/system/$unit"
systemd-analyze security --no-pager "$unit" | tail -n 1 || true
sudo systemctl daemon-reload
sudo systemctl start "$unit"
sleep 3
systemctl is-active "$unit" || fail "the unit does not run"
watcher=$(systemctl show -p MainPID --value "$unit")
reader=$(pgrep -P "$watcher" conntrack) || fail "conntrack does not run"
for process in "$watcher" "$reader"; do
    grep -E '^(Uid|CapEff|CapBnd)' "/proc/$process/status"
    [ "$(awk '/^Uid/ { print $2 }' "/proc/$process/status")" != 0 ] || fail "it runs as root"
done

step "workloads"
docker pull -q "$image"
create_network "$project"
start_workload app "$project" "$deployment"
docker run -d --name router --network "sakala-project-$project" -v "$work:/work:ro" "$image" \
    python -m http.server 8000 >/dev/null
runsc_address=
if [ "${RUNSC:-}" = yes ]; then
    base="https://storage.googleapis.com/gvisor/releases/release/${GVISOR_RELEASE:?}/x86_64"
    (
        cd "$work"
        curl -fsSL --retry 3 -O "$base/gvisor.tar.zstd" -O "$base/gvisor.tar.zstd.sha512"
        sha512sum -c gvisor.tar.zstd.sha512
        sudo tar --zstd -xf gvisor.tar.zstd -C /usr/local/bin --no-same-owner
        rm gvisor.tar.zstd
    )
    sudo /usr/local/bin/runsc install -- --platform=systrap
    sudo systemctl reload docker
    create_network "$runsc_project"
    start_workload runsc-app "$runsc_project" "$runsc_deployment" --runtime runsc
    docker exec runsc-app dmesg | sed -n 1p
    runsc_address=$(address runsc-app)
fi
app_address=$(address app)
printf 'app %s, router %s, runsc %s, bridge-nf-call-iptables %s\n' "$app_address" \
    "$(address router)" "${runsc_address:-none}" \
    "$(cat /proc/sys/net/bridge/bridge-nf-call-iptables 2>/dev/null || echo absent)"

step "one of each kind of traffic, as raw events"
# The agent names an owner only for connections 10 seconds after its network was
# created.
sleep 12
# shellcheck disable=SC2024 # the file is this user's
sudo timeout 15 conntrack -E -e NEW >"$work/events" 2>/dev/null &
raw=$!
sleep 1
for container in app ${runsc_address:+runsc-app}; do
    docker exec "$container" python -c "
import socket
def tcp(host, port):
    with socket.socket() as connection:
        connection.settimeout(1)
        connection.connect_ex((host, port))
tcp('$target', 80)
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
    udp.sendto(b'x', ('$target', 5353))
try:
    socket.gethostbyname('smoke.invalid')
except OSError:
    pass
tcp('$(address router)', 8000)
try:
    socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_RAW)
    print('raw sockets: allowed')
except OSError as error:
    print('raw sockets:', error)
"
done
sudo iptables -I DOCKER-USER -d "$target" -p tcp --dport 6666 -j REJECT --reject-with tcp-reset
docker exec app python /work/scan.py "$target" 6666 6666
wait "$raw" || true
grep -E "src=($app_address|${runsc_address:-none}) " "$work/events" || true
grep -q "src=$app_address dst=$target .*dport=80 .*dst=192.0.2.1" "$work/events" ||
    fail "the event does not carry the address before NAT"
if grep -q 'dport=6666' "$work/events"; then
    fail "a rejected connection became an event: the documentation is wrong"
fi
printf 'ok: a connection the firewall rejects is no event\n'

step "a port scan"
next_window
docker exec app python /work/scan.py "$target" 1 1200
docker exec app python -c "
import urllib.request
for _ in range(100):
    urllib.request.urlopen('http://$(address router):8000/').read()
"
if [ -n "$runsc_address" ]; then
    docker exec runsc-app python /work/scan.py "$target" 1 300
fi
next_window
jq -c . "$summary"
check "the scan is counted" '.sources[] | select(.address == $a) | .last_minute
    | .new_conns >= 1199 and .new_conns < 1290 and .distinct_dst_pairs >= 1199 and .distinct_dst_ips == 1' \
    --arg a "$app_address"
if [ -n "$runsc_address" ]; then
    check "a gVisor container is counted by its own address" \
        '.sources[] | select(.address == $a) | .last_minute.distinct_dst_pairs == 300' \
        --arg a "$runsc_address"
fi
check "the whole minute was observed and nothing was lost" \
    '.last_minute.observed_seconds == 60 and .last_minute.lost_events == 0'
# Into a file: a reader that stops early would end the pipe with an error, which
# looks like "not found".
# shellcheck disable=SC2024 # the file is this user's
sudo journalctl --no-pager -u "$unit" >"$work/journal"
grep -q 'conntrack started' "$work/journal" || fail "the log could not be read"
if grep -qF -e "$target" -e "$name_server" "$summary" "$work/journal"; then
    fail "a destination address was written"
fi
printf 'ok: no destination address in the summary or the log\n'
sudo -u nobody head -c 1 "$summary" >/dev/null || fail "another user cannot read the summary"
export EGRESS_SMOKE_SUMMARY=$summary EGRESS_SMOKE_AGENT=$agent
EGRESS_SMOKE_DEPLOYMENT=$deployment agent_test a_real_heartbeat

step "conntrack dies, then Docker restarts"
sudo kill -KILL "$reader"
sleep 5
pgrep -P "$watcher" conntrack >/dev/null || fail "conntrack was not started again"
sudo systemctl restart docker
for _ in $(seq 30); do
    if docker exec app true 2>/dev/null; then break; fi
    sleep 1
done
[ "$(systemctl show -p MainPID --value "$unit")" = "$watcher" ] || fail "the watcher was restarted"
printf 'app holds %s now, %s before\n' "$(address app)" "$app_address"
next_window
jq -c .last_minute "$summary"
check "the gap shows" '.last_minute.observed_seconds | . >= 50 and . < 60'
app_address=$(address app)
docker exec app python /work/scan.py "$target" 1 200
next_window
check "connections are counted again" \
    '.sources[] | select(.address == $a) | .last_minute.distinct_dst_pairs == 200' --arg a "$app_address"

step "a full connection table"
limit=$(sysctl -n net.netfilter.nf_conntrack_max)
sudo sysctl -q net.netfilter.nf_conntrack_max=3000
docker exec app /work/flood 1000 8
sudo sysctl -q "net.netfilter.nf_conntrack_max=$limit"
next_window
jq -c '{last_minute, refused_new_conns, conntrack_entries, conntrack_max}' "$summary"
# Most of them already fail in the container: its namespace has a table of its
# own, with the same limit.
check "refused connections are reported" '.refused_new_conns > 100'

step "cost under a flood, watcher and conntrack together, in percent of one CPU"
usage() { systemctl show -p CPUUsageNSec --value "$unit"; }
for rate in 300 1000 5000 20000; do
    before=$(usage)
    docker exec app /work/flood "$rate" 8
    after=$(usage)
    printf '%s per second: %s%%\n' "$rate" "$(((after - before) / 80000000))"
done
systemctl show -p MemoryPeak -p MemoryCurrent "$unit"
next_window
jq -c '{last_minute, conntrack_entries, sources: [.sources[].last_minute | del(.top_dst_ports)]}' "$summary"
check "a flood is marked as capped" 'any(.sources[]; .last_minute.distinct_capped)'

step "Docker gives a removed project's addresses to the next one"
docker exec app python /work/scan.py "$target" 1 1200
docker rm -f app router >/dev/null
docker network rm "sakala-project-$project" >/dev/null
create_network "$next_project"
start_workload next-app "$next_project" "$next_deployment"
printf 'before %s, after %s\n' "$app_address" "$(address next-app)"
[ "$(address next-app)" = "$app_address" ] || fail "the address was not reused, so nothing is shown"
next_window
EGRESS_SMOKE_NEXT_PROJECT=$next_project agent_test a_project_that_took_over

sudo systemctl stop "$unit"
[ ! -e "$summary" ] || fail "the summary outlived the service"
printf '\nall checks passed\n'
