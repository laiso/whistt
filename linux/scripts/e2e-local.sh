#!/usr/bin/env bash
#
# Tier 2 end-to-end test: the real capture path, the real OpenAI transcription
# API, and the real output adapter shape.
#
# The trigger is the CLI rather than a key, so no physical keyboard and no
# Hyprland binding are involved. Text goes to a stub `wtype`, so nothing is typed
# into the focused application and the clipboard is never touched.
#
# Microphone mode (you speak):
#   OPENAI_API_KEY=... scripts/e2e-local.sh
#
# Unattended mode (a speech file is played into a loopback device, so the test
# needs neither a speaker nor a human). The output stubs model the production
# clipboard-backed paste without touching the user's real clipboard:
#   OPENAI_API_KEY=... WHISTT_E2E_AUDIO_FILE=speech.wav scripts/e2e-local.sh
#
# Optional: WHISTT_E2E_EXPECTED_TEXT=<substring> to require a phrase,
#           WHISTT_E2E_EXPECTED_ANCHORS_FILE=<path> to require ordered terms,
#           WHISTT_E2E_SECONDS=<n> to change the recording window,
#           WHISTT_E2E_DAEMON_LOG=<path> to retain the diagnostic log,
#           WHISTT_PROVIDER=<openai|gemini> to choose the provider,
#           WHISTT_MODEL=<model> to override the default model.
#
# Exits non-zero unless exactly one non-empty transcript is delivered.

set -euo pipefail

linux_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
repo_root="$(cd "$linux_dir/.." && pwd)"
seconds="${WHISTT_E2E_SECONDS:-6}"
audio_file="${WHISTT_E2E_AUDIO_FILE:-}"
expected="${WHISTT_E2E_EXPECTED_TEXT:-}"
expected_anchors_file="${WHISTT_E2E_EXPECTED_ANCHORS_FILE:-}"
saved_daemon_log="${WHISTT_E2E_DAEMON_LOG:-}"
# after-ready (default) plays the file once the provider session is configured;
# immediate plays it together with `record start`, which is how a person uses
# push-to-talk: they speak while the provider is still connecting.
playback_mode="${WHISTT_E2E_PLAYBACK_MODE:-after-ready}"

provider_lower="$(printf '%s' "${WHISTT_PROVIDER:-}" | tr '[:upper:]' '[:lower:]')"
is_gemini=0
if [[ "$provider_lower" == "gemini" || "${WHISTT_MODEL:-}" == gemini-* ]]; then
  is_gemini=1
fi

if [[ -f "$repo_root/.env" ]]; then
  if (( is_gemini )) && [[ -z "${GEMINI_API_KEY:-}" ]]; then
    set -a
    # shellcheck disable=SC1091
    . "$repo_root/.env"
    set +a
  elif (( ! is_gemini )) && [[ -z "${OPENAI_API_KEY:-}" ]]; then
    set -a
    # shellcheck disable=SC1091
    . "$repo_root/.env"
    set +a
  fi
fi
if (( is_gemini )) && [[ -z "${GEMINI_API_KEY:-}" ]]; then
  echo "GEMINI_API_KEY is required (in the environment or in .env)" >&2
  exit 2
fi
if (( ! is_gemini )) && [[ -z "${OPENAI_API_KEY:-}" ]]; then
  echo "OPENAI_API_KEY is required (in the environment or in .env)" >&2
  exit 2
fi
if [[ -n "$audio_file" && ! -f "$audio_file" ]]; then
  echo "WHISTT_E2E_AUDIO_FILE does not exist: $audio_file" >&2
  exit 2
fi
if [[ -n "$expected_anchors_file" && ! -f "$expected_anchors_file" ]]; then
  echo "WHISTT_E2E_EXPECTED_ANCHORS_FILE does not exist: $expected_anchors_file" >&2
  exit 2
fi

real_runtime="${XDG_RUNTIME_DIR:?XDG_RUNTIME_DIR must be set}"
runtime="$(mktemp -d)"
typed="$runtime/typed"
stub="$runtime/stub-bin"
mkdir -p "$typed" "$stub"

# The daemon gets its own private runtime directory for the control socket,
# while PipeWire keeps using the real one so audio stays reachable.
export XDG_RUNTIME_DIR="$runtime"
export PIPEWIRE_RUNTIME_DIR="${PIPEWIRE_RUNTIME_DIR:-$real_runtime}"
export WHISTT_E2E_WTYPE_DIR="$typed"
export WHISTT_E2E_CLIPBOARD="$runtime/clipboard"
export WHISTT_E2E_CLIPBOARD_TRACE="$runtime/clipboard.trace"
export PATH="$stub:$PATH"
export WHISTT_LOG="${WHISTT_LOG:-debug}"
printf 'clipboard before Whistt' > "$WHISTT_E2E_CLIPBOARD"

cat > "$stub/wtype" <<'STUB'
#!/bin/sh
# Stands in for Ctrl+V: keep exactly what the clipboard-backed paste delivers.
cat "$WHISTT_E2E_CLIPBOARD" > "$WHISTT_E2E_WTYPE_DIR/$(date +%s%N)"
STUB
cat > "$stub/wl-copy" <<'STUB'
#!/bin/sh
printf 'wl-copy' >> "$WHISTT_E2E_CLIPBOARD_TRACE"
printf ' <%s>' "$@" >> "$WHISTT_E2E_CLIPBOARD_TRACE"
printf '\n' >> "$WHISTT_E2E_CLIPBOARD_TRACE"
if [ "${1:-}" = "--clear" ]; then
  : > "$WHISTT_E2E_CLIPBOARD"
  exit 0
fi
cat > "$WHISTT_E2E_CLIPBOARD"
STUB
cat > "$stub/wl-paste" <<'STUB'
#!/bin/sh
printf 'wl-paste' >> "$WHISTT_E2E_CLIPBOARD_TRACE"
printf ' <%s>' "$@" >> "$WHISTT_E2E_CLIPBOARD_TRACE"
printf '\n' >> "$WHISTT_E2E_CLIPBOARD_TRACE"
if [ "${1:-}" = "--list-types" ]; then
  printf 'text/plain;charset=utf-8\n'
  exit 0
fi
cat "$WHISTT_E2E_CLIPBOARD"
STUB
printf '#!/bin/sh\nexit 0\n' > "$stub/hyprctl"
chmod +x "$stub/wtype" "$stub/wl-copy" "$stub/wl-paste" "$stub/hyprctl"

cleanup() {
  for pid in "${playback_pid:-}" "${loopback_pid:-}" "${daemon_pid:-}"; do
    [[ -n "$pid" ]] && kill "$pid" 2>/dev/null || true
  done
  for pid in "${playback_pid:-}" "${loopback_pid:-}" "${daemon_pid:-}"; do
    [[ -n "$pid" ]] && wait "$pid" 2>/dev/null || true
  done
  if [[ -n "$saved_daemon_log" && -f "${daemon_log:-}" ]]; then
    mkdir -p "$(dirname "$saved_daemon_log")"
    cp "$daemon_log" "$saved_daemon_log"
  fi
  rm -rf "$runtime"
}
trap cleanup EXIT

if [[ -n "$audio_file" ]]; then
  # A virtual sink/source pair: play into the sink, capture from the source.
  sink="whistt-e2e-sink-$$"
  source="whistt-e2e-mic-$$"
  pw-loopback -m '[FL, FR]' \
    --capture-props="node.name=$sink media.class=Audio/Sink" \
    --playback-props="node.name=$source media.class=Audio/Source" \
    >"$runtime/loopback.log" 2>&1 &
  loopback_pid=$!
  export WHISTT_DEVICE="${WHISTT_DEVICE:-$source}"
  sleep 1
  echo "loopback ready: play into $sink, capturing $source"
fi

echo "building linux/ ..."
cargo build --quiet --manifest-path "$linux_dir/Cargo.toml"
binary="$linux_dir/target/debug/whistt"

daemon_log="$runtime/daemon.log"
"$binary" daemon >"$daemon_log" 2>&1 &
daemon_pid=$!

socket="$runtime/whistt/daemon.sock"
for _ in $(seq 1 60); do
  [[ -S "$socket" ]] && break
  sleep 0.1
done
if [[ ! -S "$socket" ]]; then
  echo "FAIL: the daemon did not create $socket" >&2
  cat "$daemon_log" >&2
  exit 1
fi
echo "daemon listening on $socket (device: ${WHISTT_DEVICE:-default})"

if [[ -n "$audio_file" ]]; then
  echo "playing $audio_file into the loopback for about ${seconds} seconds"
else
  echo "Speak for about ${seconds} seconds."
fi

"$binary" record start

if [[ -n "$audio_file" && "$playback_mode" == "immediate" ]]; then
  # Audio that arrives before the provider session is configured must be
  # buffered and transcribed, not dropped.
  pw-cat --playback --target "$sink" "$audio_file" >/dev/null 2>&1 &
  playback_pid=$!
  echo "playback started with the recording, before the provider was ready"
fi

for _ in $(seq 1 200); do
  grep -q "provider session ready" "$daemon_log" 2>/dev/null && break
  sleep 0.05
done
if ! grep -q "provider session ready" "$daemon_log" 2>/dev/null; then
  echo "FAIL: the provider session never became ready" >&2
  cat "$daemon_log" >&2
  exit 1
fi
echo "provider session ready; recording"

if [[ -n "$audio_file" ]]; then
  if [[ "$playback_mode" != "immediate" ]]; then
    pw-cat --playback --target "$sink" "$audio_file" >/dev/null 2>&1 &
    playback_pid=$!
  fi
  for _ in $(seq 1 $((seconds * 10))); do
    kill -0 "$playback_pid" 2>/dev/null || break
    sleep 0.1
  done
  # Capture a little past the end of the file, then release.
  sleep 0.5
else
  sleep "$seconds"
fi
"$binary" record stop

for _ in $(seq 1 200); do
  [[ -n "$(ls -A "$typed" 2>/dev/null)" ]] && break
  sleep 0.25
done

insertions="$(ls -A "$typed" 2>/dev/null | wc -l)"
if [[ "$insertions" -eq 0 ]]; then
  echo "FAIL: nothing was typed" >&2
  cat "$daemon_log" >&2
  exit 1
fi
if [[ "$insertions" -ne 1 ]]; then
  echo "FAIL: expected exactly one insertion, saw $insertions" >&2
  cat "$daemon_log" >&2
  exit 1
fi

file="$typed/$(ls -A "$typed" | head -1)"
bytes="$(wc -c < "$file")"
if [[ "$bytes" -eq 0 ]]; then
  echo "FAIL: the transcript was empty" >&2
  cat "$daemon_log" >&2
  exit 1
fi

status="$("$binary" status)"
echo
echo "--- transcript (bytes written to the stdin of stub wtype) ---"
cat "$file"
echo
echo "--- checks ---"
echo "insertions      : $insertions"
echo "bytes           : $bytes"
if [[ "$(tail -c 1 "$file" | od -An -tu1 | tr -d ' ')" == "10" ]]; then
  echo "trailing newline: yes (from the model, not appended by Whistt)"
else
  echo "trailing newline: no"
fi
echo "final state     : $status"
echo "commits         : $(grep -c 'turn committed' "$daemon_log" || true)"
echo "interim events  : $(grep -c 'interim transcript received' "$daemon_log" || true)"

captured_bytes="$(sed -n 's/.*capture ended after \([0-9][0-9]*\) PCM bytes.*/\1/p' "$daemon_log" | tail -1)"
sent_bytes="$(sed -n 's/.*committing after [0-9][0-9]* audio chunks, \([0-9][0-9]*\) PCM bytes sent.*/\1/p' "$daemon_log" | tail -1)"
if [[ -z "$captured_bytes" || -z "$sent_bytes" ]]; then
  echo "FAIL: could not audit captured and sent PCM byte counts" >&2
  cat "$daemon_log" >&2
  exit 1
fi
if [[ "$captured_bytes" != "$sent_bytes" ]]; then
  echo "FAIL: captured $captured_bytes PCM bytes but sent $sent_bytes" >&2
  cat "$daemon_log" >&2
  exit 1
fi
echo "PCM byte audit   : $captured_bytes captured = $sent_bytes sent"

if [[ "${WHISTT_LOG_PROVIDER_EVENTS:-}" =~ ^(1|true|yes)$ ]]; then
  python3 - "$daemon_log" "$is_gemini" <<'PY'
import json
import sys

is_gemini = sys.argv[2] == "1"
deltas = []
completed = []
gemini_setup = 0
gemini_interims = []
gemini_finals = []

decoder = json.JSONDecoder()
lines = open(sys.argv[1]).read().splitlines()
i = 0
while i < len(lines):
    line = lines[i]
    if "whistt[provider]:" not in line or "{" not in line:
        i += 1
        continue
    chunk = line[line.index("{"):]
    while True:
        try:
            event, _ = decoder.raw_decode(chunk)
            break
        except json.JSONDecodeError:
            i += 1
            if i >= len(lines):
                raise
            chunk += "\n" + lines[i]
    i += 1
    if is_gemini:
        if "setupComplete" in event:
            gemini_setup += 1
        sc = event.get("serverContent") or {}
        if "interimInputTranscription" in sc:
            text = (sc["interimInputTranscription"] or {}).get("text", "")
            if text:
                gemini_interims.append(text)
        if "inputTranscription" in sc:
            text = (sc["inputTranscription"] or {}).get("text", "")
            if text:
                gemini_finals.append(text)
    else:
        kind = event.get("type")
        if kind == "conversation.item.input_audio_transcription.delta":
            deltas.append(event.get("delta", ""))
        elif kind == "conversation.item.input_audio_transcription.completed":
            completed.append(event.get("transcript", ""))

if is_gemini:
    if gemini_setup != 1:
        raise SystemExit(f"FAIL: expected one Gemini setupComplete event, saw {gemini_setup}")
    if len(gemini_finals) != 1:
        raise SystemExit(f"FAIL: expected one Gemini inputTranscription event, saw {len(gemini_finals)}")
    print(f"provider audit   : Gemini setupComplete=1, interims={len(gemini_interims)}, final=1")
else:
    if len(completed) != 1:
        raise SystemExit(f"FAIL: expected one completed provider transcript, saw {len(completed)}")
    if "".join(deltas) != completed[0]:
        raise SystemExit("FAIL: provider deltas do not concatenate to the completed transcript")
    print("provider audit   : deltas = completed transcript")
PY
fi

for _ in {1..50}; do
  [[ "$(cat "$WHISTT_E2E_CLIPBOARD")" == "clipboard before Whistt" ]] && break
  sleep 0.1
done
if [[ "$(cat "$WHISTT_E2E_CLIPBOARD")" != "clipboard before Whistt" ]]; then
  echo "FAIL: Whistt did not restore the previous clipboard contents" >&2
  cat "$WHISTT_E2E_CLIPBOARD_TRACE" >&2
  printf 'clipboard now: <%s>\n' "$(cat "$WHISTT_E2E_CLIPBOARD")" >&2
  exit 1
fi
echo "clipboard audit  : previous content restored"

if [[ "$status" != "idle" ]]; then
  echo "FAIL: the session did not return to idle" >&2
  exit 1
fi

# Acceptance item: audio appends must reach the provider before the release.
# The daemon logs the first socket write, so this is independent of when the
# provider chooses to emit interim results.
first_activity="$(grep -n "first audio append sent" "$daemon_log" | head -1 | cut -d: -f1)"
release_line="$(grep -n "capture stopping" "$daemon_log" | head -1 | cut -d: -f1)"
if [[ -z "$first_activity" || -z "$release_line" ]]; then
  echo "FAIL: could not order the first audio append against the release" >&2
  cat "$daemon_log" >&2
  exit 1
fi
if (( first_activity > release_line )); then
  echo "FAIL: the first append came after the release (line $first_activity > $release_line)" >&2
  exit 1
fi
echo "appends before release: yes (first append at line $first_activity, release at line $release_line)"

if [[ -n "$expected" ]]; then
  if ! grep -qiF -- "$expected" "$file"; then
    echo "FAIL: the transcript does not contain '$expected'" >&2
    exit 1
  fi
  echo "expected phrase : found"
fi

if [[ -n "$expected_anchors_file" ]]; then
  python3 - "$file" "$expected_anchors_file" <<'PY'
import sys

transcript = open(sys.argv[1]).read()
position = 0
for line_number, line in enumerate(open(sys.argv[2]), 1):
    alternatives = [item for item in line.strip().split("|") if item]
    if not alternatives:
        continue
    matches = [(transcript.find(item, position), item) for item in alternatives]
    matches = [(index, item) for index, item in matches if index >= 0]
    if not matches:
        raise SystemExit(
            f"FAIL: none of the expected alternatives on line {line_number} "
            f"occur after character {position}: {alternatives}"
        )
    index, item = min(matches)
    position = index + len(item)
print("expected anchors: found in order")
PY
fi

echo
echo "PASS: one finalized transcript, no automatic submission, session idle"
