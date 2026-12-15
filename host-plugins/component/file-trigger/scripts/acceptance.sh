#!/usr/bin/env bash
# Acceptance check for the file trigger, on Cosmonic Desktop with the plugin
# installed (plugins.yaml entry `file-trigger`, daemon restarted after install).
#
#   scripts/acceptance.sh [inbox-dir]
#
# 1. A PDF dropped in the watched folder calls the workload once, after settle.
# 2. A file still being written is not delivered early.
# 3. After a restart with startup-scan, unprocessed files are redelivered and
#    processed ones are skipped. "Restart" here is deleting and re-applying the
#    workload: the plugin unbinds it and forgets everything it held, so what it
#    knows afterwards comes only from the workload's `source.load-state`.
# 4. An unknown binding key fails the deploy.
# 5. The project builds and tests from a clean checkout.
#
# Needs: wash, cargo + wasm32-wasip2, python3 with PyYAML (or uv), curl, git.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$(pwd)
INBOX=${1:-"$ROOT/.cache/acceptance-inbox"}
SOCK=${COSMONIC_SOCK:-"$HOME/Library/Application Support/Cosmonic/cosmonicd.sock"}
GW=http://127.0.0.1:8200
H="Host: drop-notify.localhost"
TAG=${TAG:-acceptance}
mkdir -p .cache "$INBOX"; INBOX=$(cd "$INBOX" && pwd)
fail=0
ok()  { echo "   ok   $*"; }
bad() { echo "   FAIL $*"; fail=1; }

yaml2json() { if command -v uv >/dev/null; then uv run -q --with pyyaml python -c 'import json,sys,yaml; print(json.dumps(yaml.safe_load(open(sys.argv[1]))))' "$1"; else python3 -c 'import json,sys,yaml; print(json.dumps(yaml.safe_load(open(sys.argv[1]))))' "$1"; fi; }
apply()  { curl -fsS --unix-socket "$SOCK" -X POST -H 'content-type: application/json' -H 'x-cosmonic-origin: cli' --data-binary "$(yaml2json "$1")" http://d/v1/workloads -o /dev/null; }
delete() { curl -sS --unix-socket "$SOCK" -X DELETE -H 'x-cosmonic-origin: cli' "http://d/v1/workloads/default/$1" -o /dev/null || true; }
status() { curl -fsS --unix-socket "$SOCK" "http://d/v1/workloads/default/$1" | python3 -c 'import json,sys; s=json.load(sys.stdin)["status"]; print(s.get("state",""), s.get("message",""))'; }
wait_running() { for _ in $(seq 1 60); do case "$(status "$1" 2>/dev/null)" in running*) curl -fsS -o /dev/null -H "$H" "$GW/" && return 0;; esac; sleep 2; done; echo "   $1 never ran: $(status "$1")"; return 1; }
events() { curl -fsS -H "$H" "$GW/events?after=0"; }
names()  { events | python3 -c 'import json,sys; print("\n".join(e["name"] for e in json.load(sys.stdin)["events"]))'; }

echo "== plugin loaded?"
curl -fsS --unix-socket "$SOCK" http://d/v1/plugins | python3 -c '
import json,sys
p=[x for x in json.load(sys.stdin)["plugins"] if x.get("id")=="file-trigger"]
sys.exit(0 if p and p[0].get("state")=="loaded" else 1)' && ok "file-trigger loaded" || { bad "file-trigger is not loaded (install it and restart the daemon)"; exit 1; }

echo "== build and deploy examples/drop-notify (inbox $INBOX)"
(cd examples/drop-notify && cargo build -q --release --target wasm32-wasip2)
REF="oci.localhost:8200/apps/drop-notify:$TAG"
wash oci push --insecure "$REF" examples/drop-notify/target/wasm32-wasip2/release/drop_notify.wasm >/dev/null
DIGEST=$(curl -fsS -H 'Host: oci' -H 'Accept: application/vnd.oci.image.manifest.v1+json' -D - -o /dev/null \
  "$GW/v2/apps/drop-notify/manifests/$TAG" | tr -d '\r' | awk -F': ' 'tolower($1)=="docker-content-digest"{print $2}')
sed -e "s#__IMAGE__#$REF@$DIGEST#" -e "s#__INBOX_DIR__#$INBOX#" examples/drop-notify/deploy/workload.yaml > .cache/drop-notify.yaml
grep -q 'startup-scan: "true"' .cache/drop-notify.yaml || { bad "manifest lacks startup-scan: \"true\""; }
delete drop-notify; rm -f "$INBOX"/* "$INBOX"/.watch-state-* 2>/dev/null || true; sleep 3
apply .cache/drop-notify.yaml; wait_running drop-notify; ok "deployed $REF@${DIGEST:0:19}"

echo "== checks 1+2: a PDF once after settle; a slow writer not early (tests/e2e.rs)"
if DROP_INBOX="$INBOX" cargo test -q --test e2e -- --ignored --test-threads 1 > .cache/e2e.txt 2>&1; then
  ok "$(grep -E 'test result' .cache/e2e.txt | head -1)"
else bad "e2e: $(grep -E 'panicked|FAILED|assert' .cache/e2e.txt | head -3)"; fi

echo "== check 3: restart with startup-scan"
# drop-notify keeps its event log in /inbox/.events across restarts, so only
# events with a higher seq than the last one before the restart count.
since() { curl -fsS -H "$H" "$GW/events?after=$1" | python3 -c 'import json,sys; print("\n".join(e["name"] for e in json.load(sys.stdin)["events"]))'; }
lastseq() { events | python3 -c 'import json,sys; e=json.load(sys.stdin)["events"]; print(max([x["seq"] for x in e] or [0]))'; }
printf 'processed before the restart %s\n' "$(date +%s%N)" > "$INBOX/before.txt"
BEFORE_ID="sha256:$(shasum -a 256 "$INBOX/before.txt" | cut -d' ' -f1)"
for _ in $(seq 1 20); do names | grep -qx before.txt && break; sleep 1; done
names | grep -qx before.txt && ok "before.txt delivered before the restart" || bad "before.txt never delivered"
# Processed means handled and recorded: wait for the plugin's next save (once
# per poll). A restart inside that window redelivers (at-least-once).
for _ in $(seq 1 15); do grep -qx "$BEFORE_ID" "$INBOX/.watch-state-inbox" 2>/dev/null && break; sleep 1; done
grep -qx "$BEFORE_ID" "$INBOX/.watch-state-inbox" && ok "its hash is in the workload's .watch-state-inbox" || bad "before.txt's hash was never saved"
MARK=$(lastseq)
delete drop-notify; sleep 4
printf 'arrived while the workload was down %s\n' "$(date +%s%N)" > "$INBOX/during.txt"
apply .cache/drop-notify.yaml; wait_running drop-notify
for _ in $(seq 1 25); do since "$MARK" | grep -qx during.txt && break; sleep 1; done
sleep 5
after=$(since "$MARK")
echo "$after" | grep -qx during.txt && ok "during.txt (unprocessed) delivered after the restart" || bad "during.txt not delivered after the restart"
echo "$after" | grep -qx before.txt && bad "before.txt (processed) was delivered again" || ok "before.txt (processed) skipped"
echo "$after" | grep -q 'e2e-' && bad "files from checks 1+2 were delivered again" || ok "files from checks 1+2 skipped"

echo "== check 4: an unknown binding key fails the deploy"
python3 - .cache/drop-notify.yaml .cache/badkey.yaml <<'PY'
import re, sys
s = open(sys.argv[1]).read()
s = re.sub(r"(?m)^  name: drop-notify$", "  name: drop-notify-badkey", s)
s = s.replace("host: drop-notify.localhost", "host: drop-notify-badkey.localhost")
s = re.sub(r"(?m)^(\s*)poll-interval: (.*)$", lambda m: f'{m.group(1)}poll-interval: {m.group(2)}\n{m.group(1)}no-such-key: "1"', s, count=1)
open(sys.argv[2], "w").write(s)
PY
grep -q 'no-such-key' .cache/badkey.yaml || bad "could not add the unknown key"
apply .cache/badkey.yaml
seen=""; for _ in $(seq 1 20); do s=$(status drop-notify-badkey); case "$s" in running*) break;; *"unknown binding key"*) seen=$s; break;; esac; sleep 1; done
[ -n "$seen" ] && ok "refused: $(echo "$seen" | grep -o 'unknown binding key[^|]*' | head -c 120)" || bad "badkey workload: $s"
delete drop-notify-badkey

echo "== check 5: clean checkout"
CLEAN=$(mktemp -d "${TMPDIR:-/tmp}/acceptance-clean.XXXXXX")
TOP=$(git rev-parse --show-toplevel)
SUB=$(git rev-parse --show-prefix)
git clone -q "file://$TOP" "$CLEAN/repo"
if ( cd "$CLEAN/repo/$SUB" \
     && cargo test -q > "$ROOT/.cache/clean-test.txt" 2>&1 \
     && cargo build -q --release --target wasm32-wasip2 \
     && (cd examples/drop-notify && cargo build -q --release --target wasm32-wasip2) ); then
  ok "clone builds the plugin and the example; $(grep -E 'test result' .cache/clean-test.txt | head -1)"
else bad "clean checkout (see .cache/clean-test.txt)"; fi

[ $fail = 0 ] && echo "ACCEPTANCE PASS" || { echo "ACCEPTANCE FAIL"; exit 1; }
