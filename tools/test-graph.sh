#!/usr/bin/env bash
# A complete Batahola audio graph with no audio hardware.
#
# Starts a private PipeWire whose only sink is a null-audio-sink, then a
# session D-Bus, the daemon, and one mock source plugin. Everything runs under
# its own runtime directory, so the developer's desktop audio and session bus
# are untouched and the whole rig disappears with the temp directory.
#
# The graph is real: real nodes, real links, the real resampling plan. Only
# the speaker is missing. That makes it the right place to test routing,
# crossfades, arbitration and volume, and the wrong place to judge how
# anything sounds.
#
#   tools/test-graph.sh up            start it, print how to talk to it
#   tools/test-graph.sh env           shell exports to drive it from elsewhere
#   tools/test-graph.sh status        graph and daemon state
#   tools/test-graph.sh record [s]    capture the sink monitor to a wav
#   tools/test-graph.sh down          stop everything
#
# MOCK_PROFILE=bluetooth gives the mock the capabilities the Bluetooth plugin
# advertises (OWN_VOLUME, REMOTE_DRIVEN), which is what selects the daemon's
# forward-the-level volume path instead of the attenuate-in-the-graph one.
#
# Everything it starts is logged under $BATAHOLA_TEST_DIR (default
# /tmp/batahola-test).
set -euo pipefail

DIR="${BATAHOLA_TEST_DIR:-/tmp/batahola-test}"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SINK_NAME="batahola.test.sink"
SINK_RATE="${BATAHOLA_TEST_RATE:-48000}"
# Quoted TOML strings; "bluetooth" is the shorthand for what the Bluetooth
# plugin actually advertises.
case "${MOCK_PROFILE:-plain}" in
bluetooth) MOCK_CAPS='"play", "pause", "own_volume", "remote_driven"' ;;
*) MOCK_CAPS='"play", "pause", "stop", "next", "previous"' ;;
esac
export PIPEWIRE_RUNTIME_DIR="$DIR/pipewire"
export XDG_RUNTIME_DIR="$DIR/run"

# The daemon and plugins find each other on this bus; the address is written
# out so `test-graph.sh env` can hand it to a test process.
bus_address() { cat "$DIR/bus-address" 2>/dev/null || true; }

# pw-dump rather than pw-cli throughout: pw-cli does not reliably exit after
# a one-shot command, which turns a readiness loop into a hang.
nodes() {
    timeout 5 pw-dump 2>/dev/null | python3 -c "
import json, sys
try:
    objects = json.load(sys.stdin)
except Exception:
    sys.exit(0)
for obj in objects:
    props = (obj.get('info') or {}).get('props') or {}
    media = props.get('media.class', '')
    if media.startswith('Audio/') or media.startswith('Stream/'):
        print(f\"{obj['id']:>4}  {media:<20} {props.get('node.name', '?')}\")
"
}

sink_present() {
    nodes | grep -q "$SINK_NAME"
}

# Ports, not just nodes: an adapter node exists long before it has anything
# to link, and the daemon cannot attach until it does.
ports_present() {
    timeout 5 pw-dump 2>/dev/null | python3 -c "
import json, sys
try:
    objects = json.load(sys.stdin)
except Exception:
    sys.exit(1)
sys.exit(0 if any('Port' in obj.get('type', '') for obj in objects) else 1)
"
}

need() {
    command -v "$1" >/dev/null 2>&1 || {
        echo "missing required tool: $1" >&2
        exit 1
    }
}

up() {
    need pipewire
    need wireplumber
    need dbus-daemon
    need pw-dump

    mkdir -p "$DIR" "$PIPEWIRE_RUNTIME_DIR" "$XDG_RUNTIME_DIR"
    chmod 700 "$XDG_RUNTIME_DIR"

    # A PipeWire config with exactly one sink, which is a null sink. Naming it
    # explicitly matters: batahola's `sink.device` matches on node.name, and
    # an empty device would take "the first Audio/Sink seen" — fine here, but
    # it would silently follow a different node the moment anything else
    # appears in the graph.
    cat >"$DIR/pipewire.conf" <<EOF
context.properties = {
    default.clock.rate = $SINK_RATE
    default.clock.quantum = 1024
    core.daemon = true
    # Deliberately the default socket name: PIPEWIRE_RUNTIME_DIR already
    # isolates this instance, and renaming the core would mean every client —
    # pw-cli, the daemon's backend — needed PIPEWIRE_REMOTE set to match.
    core.name = pipewire-0
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-rt flags = [ ifexists nofail ] }
    { name = libpipewire-module-protocol-native }
    # Not optional even though nothing here reads metadata: pw-dump and
    # pw-cli block waiting for the metadata object, so without this the
    # instance runs perfectly and every client appears to hang.
    { name = libpipewire-module-metadata }
    # Also not optional: this is what confirms a connecting client's
    # permissions. Without it the socket accepts the connection and then the
    # client waits forever, which looks exactly like the daemon being wedged.
    { name = libpipewire-module-access }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
    # No device factories and no session manager policy: the point of this
    # rig is that the only sink is the null one below, and a monitor would
    # pull the developer's real sound card into the graph.
]
context.objects = [
    # Through the adapter factory, not spa-node-factory directly: a bare
    # null-audio-sink has no converter in front of it and fails to start as
    # an Audio/Sink, and the adapter is also what gives the node the ports
    # the daemon links to.
    {   factory = adapter
        args = {
            factory.name    = support.null-audio-sink
            node.name       = "$SINK_NAME"
            node.description = "Batahola test sink"
            media.class     = "Audio/Sink"
            object.linger   = true
            audio.position  = [ FL FR ]
        }
    }
]
EOF

    echo "starting pipewire (rate ${SINK_RATE}, sink ${SINK_NAME})"
    pipewire -c "$DIR/pipewire.conf" >"$DIR/pipewire.log" 2>&1 &
    echo $! >"$DIR/pipewire.pid"

    for _ in $(seq 50); do
        if sink_present; then break; fi
        sleep 0.2
    done
    if ! sink_present; then
        echo "the test sink never appeared; see $DIR/pipewire.log" >&2
        # Leaving it running would make the next attempt fail on the socket
        # lock with a far less obvious message.
        down >/dev/null 2>&1
        exit 1
    fi

    # WirePlumber, with every hardware monitor off. It is here for one job:
    # setting PortConfig on the nodes so they actually get ports. A bare
    # adapter node has none until something configures it, and the daemon
    # then retries an attach forever against a node with nothing to link.
    # Production runs WirePlumber too, so this makes the rig more faithful,
    # not less.
    mkdir -p "$DIR/xdg/wireplumber/wireplumber.conf.d"
    cat >"$DIR/xdg/wireplumber/wireplumber.conf.d/50-test.conf" <<'EOF'
wireplumber.profiles = {
  main = {
    # No device monitors: the only sink must be the null one, or a developer's
    # real sound card joins the graph and the test starts depending on it.
    hardware.audio = disabled
    hardware.bluetooth = disabled
    hardware.video-capture = disabled
    # No seat: this runs headless, and seat monitoring would disable the
    # session logic the same way it disables the BlueZ monitor over SSH.
    support.logind = disabled
    monitor.bluez.seat-monitoring = disabled
  }
}
EOF

    echo "starting wireplumber"
    XDG_CONFIG_HOME="$DIR/xdg" wireplumber >"$DIR/wireplumber.log" 2>&1 &
    echo $! >"$DIR/wireplumber.pid"

    for _ in $(seq 50); do
        if ports_present; then break; fi
        sleep 0.2
    done
    if ! ports_present; then
        echo "the sink never got ports; see $DIR/wireplumber.log" >&2
        down >/dev/null 2>&1
        exit 1
    fi

    echo "starting dbus"
    # stdout and stderr go to a file: a forked child that keeps this
    # script's stdout open would hang any caller reading our output through
    # a pipe.
    dbus-daemon --session --print-address=3 --fork \
        --print-pid=4 3>"$DIR/bus-address" 4>"$DIR/dbus.pid" \
        >"$DIR/dbus.log" 2>&1
    export DBUS_SESSION_BUS_ADDRESS="$(bus_address)"
    export BATAHOLA_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"

    # Two separate directories, as on a real system: config.d holds daemon
    # drop-ins, plugins.d holds each plugin's own settings. Putting a plugin's
    # settings in config.d makes the daemon reject it as an unknown field.
    mkdir -p "$DIR/config.d" "$DIR/plugins.d"
    cat >"$DIR/batahola.toml" <<EOF
[sink]
rate_hz = $SINK_RATE
device = "$SINK_NAME"
# The null sink negotiates freely; pinning the rate here would be asserting
# a hardware constraint that does not exist on this rig.
force_rate = false
quantum_frames = 1024
EOF

    # Capabilities decide which volume path the daemon takes, so they have to
    # be settable: an OWN_VOLUME source is forwarded its level and must not be
    # attenuated in the graph, everything else is attenuated in the graph and
    # never forwarded. Testing the Bluetooth path means the former.
    cat >"$DIR/plugins.d/mock.toml" <<EOF
source_id = "mock"
display_name = "Mock Source"
capabilities = [$MOCK_CAPS]
tone_hz = ${MOCK_TONE_HZ:-440.0}
amplitude = ${MOCK_AMPLITUDE:-0.5}
set_volume_delay_ms = ${MOCK_VOLUME_DELAY_MS:-0}
EOF

    echo "starting batahola-daemon"
    BATAHOLA_CONFIG="$DIR/batahola.toml" \
    BATAHOLA_CONFIG_DIR="$DIR/config.d" \
        "$REPO/target/debug/batahola-daemon" \
        --audio pipewire --log "${BATAHOLA_LOG:-info}" \
        >"$DIR/daemon.log" 2>&1 &
    echo $! >"$DIR/daemon.pid"
    sleep 1

    echo "starting the mock plugin"
    BATAHOLA_PLUGIN_ID=mock \
    BATAHOLA_PLUGIN_SETTINGS_DIR="$DIR/plugins.d" \
    RUST_LOG="${BATAHOLA_LOG:-info}" \
        "$REPO/target/debug/batahola-plugin-mock" \
        >"$DIR/mock.log" 2>&1 &
    echo $! >"$DIR/mock.pid"
    sleep 1

    echo
    echo "up. drive it with:"
    echo "  eval \"\$($0 env)\""
    echo "  busctl --user --address=\"\$BATAHOLA_BUS_ADDRESS\" call \\"
    echo "    org.batahola.Plugin.mock.mock /org/batahola/Plugin/mock/Control \\"
    echo "    org.batahola.MockControl1 StartStreaming"
    echo
    echo "logs: $DIR/{pipewire,wireplumber,daemon,mock}.log"
}

env_cmd() {
    echo "export PIPEWIRE_RUNTIME_DIR='$PIPEWIRE_RUNTIME_DIR'"
    echo "export XDG_RUNTIME_DIR='$XDG_RUNTIME_DIR'"
    echo "export DBUS_SESSION_BUS_ADDRESS='$(bus_address)'"
    echo "export BATAHOLA_BUS_ADDRESS='$(bus_address)'"
}

# Record what actually reaches the sink.
#
# The null sink discards its input but still exposes monitor ports, so a
# capture stream on them sees exactly the samples the speaker would have
# played. That is the only way to check a claim about how something *sounds*
# without a speaker in the room.
record() {
    seconds="${1:-5}"
    out="${2:-$DIR/capture.wav}"
    need pw-record
    echo "recording ${seconds}s of $SINK_NAME to $out"
    timeout "$((seconds + 5))" pw-record \
        --target "$SINK_NAME" --rate "$SINK_RATE" --channels 2 --format f32 \
        "$out" >"$DIR/record.log" 2>&1 &
    recorder=$!
    sleep "$seconds"
    kill -INT "$recorder" 2>/dev/null || true
    wait "$recorder" 2>/dev/null || true
    ls -l "$out" 2>/dev/null || {
        echo "nothing was recorded; see $DIR/record.log" >&2
        return 1
    }
}

status() {
    echo "== audio nodes =="
    nodes || true
    echo
    echo "== daemon =="
    busctl --address="$(bus_address)" \
        get-property org.batahola.Daemon /org/batahola/Daemon \
        org.batahola.Control1 ActiveSource Status Suspended Volume 2>/dev/null || true
}

down() {
    for name in mock daemon dbus wireplumber pipewire; do
        pidfile="$DIR/$name.pid"
        [ -f "$pidfile" ] || continue
        pid="$(cat "$pidfile")"
        kill "$pid" 2>/dev/null || true
        rm -f "$pidfile"
    done
    echo "down (logs kept in $DIR)"
}

case "${1:-up}" in
up) up ;;
env) env_cmd ;;
status) status ;;
record) shift; record "$@" ;;
down) down ;;
*)
    echo "usage: $0 {up|env|status|record [seconds] [file]|down}" >&2
    exit 2
    ;;
esac
