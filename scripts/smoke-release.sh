#!/usr/bin/env bash
# Exercise the extracted release binaries on their native runner.
set -euo pipefail
BIN_DIR="$(cd "${1:?extracted binary directory}" && pwd)"
RUN_DIR="$(mktemp -d "/tmp/hm-smoke-XXXXXX")"
DAEMON_PID=""
cleanup() {
  if [[ -n "$DAEMON_PID" ]]; then kill "$DAEMON_PID" 2>/dev/null || true; wait "$DAEMON_PID" 2>/dev/null || true; fi
  rm -rf "$RUN_DIR"
}
trap cleanup EXIT
HM="$BIN_DIR/hivemind"
"$HM" --version
"$BIN_DIR/hivemindd" --version
"$HM" --dir "$RUN_DIR/store" --json remember "Release smoke durable memory" --scope project:release > "$RUN_DIR/receipt.json"
"$HM" --dir "$RUN_DIR/store" --json recall "Release smoke" > "$RUN_DIR/recall.json"
python3 - "$RUN_DIR" <<'PY'
import json, pathlib, sys
p=pathlib.Path(sys.argv[1]); receipt=json.loads((p/'receipt.json').read_text()); recall=json.loads((p/'recall.json').read_text())
assert any(c['id']==receipt['claim'] for c in recall['cards']), recall
PY
"$HM" --dir "$RUN_DIR/store" verify
"$HM" --dir "$RUN_DIR/store" backup "$RUN_DIR/backup"
"$HM" --dir "$RUN_DIR/backup" verify
"$HM" --dir "$RUN_DIR/backup" --json recall "Release smoke" > "$RUN_DIR/restored.json"
python3 - "$RUN_DIR/restored.json" <<'PY'
import json, sys
assert json.load(open(sys.argv[1]))['cards']
PY
"$BIN_DIR/hivemindd" --dir "$RUN_DIR/store" --idle-timeout 0 > "$RUN_DIR/daemon.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 100); do
  [[ -S "$RUN_DIR/store/run/hivemindd.sock" ]] && break
  kill -0 "$DAEMON_PID"
  sleep 0.05
done
"$HM" --dir "$RUN_DIR/store" --json remember "Second agent shares this daemon" --scope project:release > "$RUN_DIR/daemon-receipt.json"
"$HM" --dir "$RUN_DIR/store" --json recall "Second agent" > "$RUN_DIR/daemon-recall.json"
"$HM" --dir "$RUN_DIR/store" --json watch --once --wait-ms 0 --from 0 --scope project:release > "$RUN_DIR/watch.json"
printf '{"prompt":"Second agent","cwd":"%s"}\n' "$RUN_DIR" | "$HM" --dir "$RUN_DIR/store" brief --scope project:release --hook-json > "$RUN_DIR/brief-hook.json"
python3 - "$RUN_DIR" <<'PY'
import json, pathlib, sys
p=pathlib.Path(sys.argv[1]); receipt=json.loads((p/'daemon-receipt.json').read_text()); recall=json.loads((p/'daemon-recall.json').read_text())
brief=json.loads((p/'brief-hook.json').read_text())
assert any(c['id']==receipt['claim'] for c in recall['cards']), recall
assert 'Second agent shares this daemon' in brief.get('additionalContext', ''), brief
page=json.loads((p/'watch.json').read_text())
assert page['events'][-1]['offset']==receipt['offset']
assert page['next_offset']==page['head_offset']==receipt['offset']+1
PY
python3 - "$HM" "$RUN_DIR" <<'PY'
import json, os, pathlib, socket, subprocess, sys, time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

hm, temp = sys.argv[1:]
root = pathlib.Path(temp) / 'server'
env = {k: v for k, v in os.environ.items() if not k.startswith('HIVEMIND_')}
with socket.socket() as sock:
    sock.bind(('127.0.0.1', 0))
    addr = '127.0.0.1:' + str(sock.getsockname()[1])
base = 'http://' + addr
def rpc(method, params, token):
    body = json.dumps({'method': method, 'params': params}).encode()
    req = Request(base + '/v1/tenants/default/rpc', data=body, headers={
        'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'})
    with urlopen(req, timeout=5) as response:
        return json.load(response)

for start in range(2):
    proc = subprocess.Popen([hm, 'serve', '--root', str(root), '--managed-credentials',
                             '--listen', addr, '--no-grpc'], env=env,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(100):
            if proc.poll() is not None:
                raise RuntimeError('managed server exited before becoming ready')
            try:
                with urlopen(base + '/readyz', timeout=1) as response:
                    if response.status == 200:
                        break
            except URLError:
                pass
            time.sleep(0.05)
        else:
            raise RuntimeError('managed server did not become ready')
        if start == 0:
            creds = json.loads((root / 'server-credentials.json').read_text())
            form = urlencode({'grant_type': 'client_credentials', 'client_id': 'hivemind-cli',
                              'client_secret': creds['oauth_client_secret']}).encode()
            with urlopen(base + '/oauth/token', data=form, timeout=5) as response:
                token = json.load(response)['access_token']
            receipt = rpc('remember', {'statement': 'Workers prefer JSON', 'kind': 'preference',
                                       'scope': 'project:release'}, token)
            store = rpc('hello', {}, token)['store_id']
        else:
            out = subprocess.check_output([hm, '--json', 'watch', '--remote', base,
                '--scope', 'project:release', '--kind', 'preference', '--once', '--wait-ms', '0',
                '--from', str(receipt['offset']), '--store-id', store],
                env={**env, 'HIVEMIND_TOKEN': token}, timeout=10)
            page = json.loads(out)
            assert page['events'][0]['event']['id'] == receipt['event']
            assert page['next_offset'] == receipt['offset'] + 1
            try:
                urlopen(base + '/v1/tenants/default/watch?from=0', timeout=2)
            except HTTPError as err:
                assert err.code == 401
            else:
                raise AssertionError('watch unexpectedly allowed unauthenticated access')
    finally:
        proc.terminate()
        proc.wait(timeout=5)
PY
printf 'Release smoke passed: durable memory, backup/restore, local watch, authenticated remote watch after restart.\n'
