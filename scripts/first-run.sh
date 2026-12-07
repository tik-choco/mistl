#!/bin/sh
set -eu
umask 077

fail() {
    printf 'first-run: %s\n' "$*" >&2
    exit 1
}

[ "$#" -eq 0 ] || fail 'Run without arguments. Set MISTL_FIRST_RUN_BASE_URL and MISTL_FIRST_RUN_MODEL.'
[ -n "${MISTL_FIRST_RUN_BASE_URL:-}" ] || fail 'Set MISTL_FIRST_RUN_BASE_URL to an OpenAI-compatible base URL, such as http://127.0.0.1:11434/v1.'
[ -n "${MISTL_FIRST_RUN_MODEL:-}" ] || fail 'Set MISTL_FIRST_RUN_MODEL to the exact model ID your endpoint serves.'
command -v python3 >/dev/null 2>&1 || fail 'Install Python 3 to run this script.'

config=$(python3 - <<'PY'
import json
import os
from urllib.parse import urlsplit

base_url = os.environ['MISTL_FIRST_RUN_BASE_URL'].strip()
model = os.environ['MISTL_FIRST_RUN_MODEL'].strip()
try:
    url = urlsplit(base_url)
    valid_url = (url.scheme in ('http', 'https') and url.hostname
                 and url.username is None and url.port != 0
                 and not any(c.isspace() or ord(c) < 32 or c in '\\?#' for c in base_url))
except ValueError:
    valid_url = False
if not valid_url:
    raise SystemExit('first-run: MISTL_FIRST_RUN_BASE_URL must be an HTTP(S) base URL without credentials, a query or a fragment.')
if not model:
    raise SystemExit('first-run: Set MISTL_FIRST_RUN_MODEL to the exact model ID your endpoint serves.')

base_url, model, key = (json.dumps(value, ensure_ascii=False) for value in (
    base_url, model, os.environ.get('MISTL_FIRST_RUN_API_KEY', '')))
print(f'''[ai]
default_ref = {{ provider_id = "first-run-http", model = {model} }}
api_listen = "127.0.0.1:0"

[[ai.providers]]
id = "first-run-http"
base_url = {base_url}
api_key = {key}
models = [{model}]

[ui]
enabled = false
[web]
enabled = false
[update]
auto_check = false
auto_apply = false
auto_restart = false''')
PY
)
unset MISTL_FIRST_RUN_API_KEY
command -v mistl >/dev/null 2>&1 || fail 'Put the mistl executable on PATH.'

repo=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
demo=$(mktemp -d "${TMPDIR:-/tmp}/mistl-first-run.XXXXXXXX")
notes="$demo/notes"
restored="$demo/restored"
mkdir "$notes" "$restored"
cp "$repo"/examples/first-run/*.md "$notes/"
printf 'First-run files: %s\n' "$demo"

first_run() {
    mistl --instance first-run --state-dir "$demo/state" --no-tray "$@"
}

build_info=$(first_run build-info)
channel=$(printf '%s\n' "$build_info" | python3 -c 'import json, sys; print(json.load(sys.stdin)["channel"])')
config_dir="$demo/state/$channel/first-run/config"
mkdir -p "$config_dir"
printf '%s\n' "$config" > "$config_dir/config.toml"
unset config

first_run autostart disable
trap 'first_run daemon stop >/dev/null || true' 0
trap 'exit 130' INT
trap 'exit 143' TERM
first_run daemon start
first_run network status

save() {
    cid=$(first_run store put "$1") || return 1
    case "$cid" in
        *[!a-z2-7]*|b|'') fail "Expected a CID from store put for $1." ;;
        b*) ;;
        *) fail "Expected a CID from store put for $1." ;;
    esac
    name=${1##*/}
    printf '%s\t%s\n' "$cid" "$name" >> "$demo/cids.tsv"
    printf '%s  %s\n' "$cid" "$name"
}

for note in "$notes"/*.md; do save "$note"; done

first_run network on
# daemon status leaves startup to the restarting daemon.
attempt=0
until first_run daemon status 2>/dev/null | grep -q '"state": "on"'; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 30 ] || fail 'The connection switch did not complete. Check daemon status and the daemon log in the first-run files.'
    sleep 1
done
first_run ai serve start
first_run ai status

cd "$notes"
first_run agent --approval ask -p 'Use read_file to read desk-garden.md, reading-corner.md and weekend-plan.md. Summarize the plans in three Markdown bullets and include the first Saturday task. Return only the summary.' > "$demo/summary.md"
grep -q '[^[:space:]]' "$demo/summary.md" || fail 'The Agent returned an empty summary. Check the configured endpoint and model.'
save "$demo/summary.md"

first_run daemon restart
first_run store ls
while IFS="$(printf '\t')" read -r cid name; do
    first_run store get "$cid" --output "$restored/$name"
    original="$notes/$name"
    [ "$name" != summary.md ] || original="$demo/summary.md"
    cmp "$original" "$restored/$name" || fail "Restored $name differs from the original."
done < "$demo/cids.tsv"

cd "$restored"
first_run agent --approval ask -p 'Use read_file to read the restored summary.md and weekend-plan.md. What is the first Saturday task? Answer in one sentence.' > "$demo/follow-up.txt"
grep -q '[^[:space:]]' "$demo/follow-up.txt" || fail 'The Agent returned an empty follow-up answer.'
cat "$demo/follow-up.txt"
printf 'Summary and all notes were restored and matched the originals. Files: %s\n' "$demo"
