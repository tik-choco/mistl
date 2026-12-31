#!/bin/bash
# Checks the published Linux x86-64 releases: which commands exist, and what runs.
# Usage: check.sh WORKDIR   (WORKDIR: an empty directory, about 1.1 GB)
# Needs curl, go 1.26+, bwrap, sha256sum. Downloads first; the run itself has no network.
set -u
PRE="v0.4.0-beta.2 v0.4.0-beta.3 v0.4.0-beta.4"
ALL="v0.3.0 v0.4.0-beta.1 $PRE"
OLD_SIGN=c7ae0b19b402 NEW_SIGN=489c12a126e9
MODEL=qwen3:0.6b
bad=0
row() { # version, check, expected (ok|fail), required text, command...
  local v=$1 n=$2 want=$3 text=$4 out code verdict=PASS; shift 4
  out=$("$@" 2>&1 </dev/null); code=$?
  { [ $want = ok ] && [ $code -ne 0 ]; } || { [ $want = fail ] && [ $code -eq 0 ]; } && verdict=FAIL
  [ $code -eq 124 ] && verdict=FAIL
  grep -qE -- "$text" <<<"$out" || verdict=FAIL
  [ $verdict = PASS ] || bad=1
  printf '%s | %s | exit %s | %s | %s\n' "$verdict" "$v" "$code" "$n" \
    "$(grep -E -- "$text" <<<"$out" | head -1 | sed -E 's/^ *//; s/did:key:z[A-Za-z0-9]+/<DID omitted>/g' | cut -c1-150)"
  [ $verdict = PASS ] || sed 's/^/    /' <<<"$out" | tail -8
}

inside() { # runs in the sandbox, one release per call
  v=$1; export HOME=/tmp/h; mkdir -p $HOME /tmp/w; cd /tmp/w || exit 1
  M="/w/$v/mistl --instance check --state-dir /tmp/s --no-tray"; LM="$M lm --cache-dir /cache"
  echo dummy-pass > /tmp/pw; echo data > a.txt; echo data > b.txt
  row $v "daemon start" ok '"channel": "stable"' timeout 40 $M daemon start
  row $v "diag storage" ok '"ok": true' $M diag storage
  row $v "agent register" ok 'registered alice' $M agent register alice
  row $v "board post" ok '"body": "hello"' $M board post general hello --json
  row $v "board ls" ok 'hello' $M board ls
  row $v "board task add" ok . $M board task add general "do it"
  row $v "board task claim" ok 'claimed until' $M board task claim
  row $v "vm templates (list only)" ok '^openclaw' $M vm templates
  row $v "companion ls (empty)" ok 'No companions' $M companion ls
  row $v "lm search" ok "$MODEL" $LM --offline search
  row $v "lm run" ok '[A-Za-z]' timeout 60 $LM --offline run --device cpu $MODEL "Reply with the word ok"
  row $v "lm serve" ok "Serving $MODEL" timeout 60 $LM --offline serve $MODEL --device cpu
  row $v "lm stop" ok "Stopped serve $MODEL" $LM stop
  # Which mistsign links with this release; the other one must be refused.
  if [ $v = v0.4.0-beta.4 ]; then good=$NEW_SIGN other=$OLD_SIGN; else good=$OLD_SIGN other=$NEW_SIGN; fi
  sign_with() { export MISTL_MISTSIGN=/w/mistsign-$1/mistsign MISTSIGN_HOME=/tmp/key-$1
    row $v "mistsign $1 key generate" ok 'did:key:' $MISTL_MISTSIGN key generate --storage password --password-file /tmp/pw; }
  sign_with $other
  row $v "key link-mistsign with $other (refused)" fail '委任' $M key link-mistsign
  sign_with $good
  row $v "key link-mistsign with $good" ok 'linked mistsign key' $M key link-mistsign
  did=$($M key did | grep -oE 'did:key:[A-Za-z0-9]+' | head -1)
  row $v "sign" ok 'a.txt.tcsig' $M sign --password-file /tmp/pw a.txt
  row $v "verify --expect this identity" ok '有効' $M verify --expect "${did:-missing}" a.txt
  echo tampered >> a.txt
  row $v "verify a changed file (refused)" fail . $M verify --expect "${did:-missing}" a.txt
  # An OpenAI-compatible server with a real model, set up as in docs/first-run.md.
  /cache/engines/b*-linux-x86_64/llama-server -m "$(find /cache/models -name '*.gguf' | head -1)" \
    --port 11434 --alias tiny -c 4096 -t 6 --reasoning-budget 0 >/tmp/server.log 2>&1 &
  server=$!
  for _ in $(seq 100); do (exec 3<>/dev/tcp/127.0.0.1/11434) 2>/dev/null && break; sleep .2; done; sleep 3
  row $v "config ai.providers" ok '"saved": true' $M config set ai.providers '[{"id":"local","label":"Local","base_url":"http://127.0.0.1:11434/v1","api_key":"","enabled":true,"models":["tiny"]}]'
  row $v "config ai.default_ref" ok '"saved": true' $M config set ai.default_ref '{"provider_id":"local","model":"tiny"}'
  row $v "config agentnet.enabled" ok '"saved": true' $M config set agentnet.enabled true
  row $v "network on" ok '"state": "on"' timeout 40 $M network on
  row $v "diag ai" ok '"ok": true' timeout 60 $M diag ai
  row $v "agentnet status" ok '"enabled": true' $M agentnet status
  row $v "agentnet net create" ok '"name": "demo"' $M agentnet net create demo
  row $v "daemon stop" ok '"stopping": true' timeout 30 $M daemon stop
  kill $server
  exit $bad
}
if [ "${1:-}" = --inside ]; then inside "$2"; fi

W=$(realpath "${1:?usage: check.sh WORKDIR}"); self=$(realpath "$0"); cd "$W" || exit 1
mkdir -p home cache
clean() { env -i HOME="$W/home" PATH=/usr/bin:/bin "$@"; }

echo "# Downloads"
for v in $ALL; do (
  mkdir -p $v; cd $v || exit 1; a=mistl-$v-x86_64-unknown-linux-gnu.tar.gz
  for f in $a SHA256SUMS.txt; do
    curl -fsSL -o $f https://github.com/tik-choco/mistl/releases/download/$v/$f || exit 1
  done
  grep " [*]\?$a\$" SHA256SUMS.txt | sha256sum -c --status || exit 1
  tar xzf $a && f=$(find . -type f -name 'mistl*' ! -name '*.gz' | head -1) && [ "$f" = ./mistl ] || mv "$f" mistl
) || { echo "FAIL | $v | download or checksum"; exit 1; }
  echo "PASS | $v | SHA256SUMS.txt | $(sha256sum < $v/mistl-$v-x86_64-unknown-linux-gnu.tar.gz | cut -c1-64) | $(clean $v/mistl --version | head -1)"
done
for c in $OLD_SIGN $NEW_SIGN; do
  GOBIN=$W/mistsign-$c GOPATH=$W/gopath GOFLAGS=-modcacherw go install github.com/tik-choco/tc-sign/cmd/mistsign@$c 2>/dev/null || { echo "FAIL | mistsign $c"; exit 1; }
  echo "PASS | mistsign | $(go version -m mistsign-$c/mistsign | awk '$1=="mod"{print $3}')"
done
for v in $PRE; do
  row $v "lm pull $MODEL (online)" ok 'verified and ready' clean timeout 300 $v/mistl --instance pull --state-dir "$W/pull" --no-tray lm --cache-dir "$W/cache" pull $MODEL --device cpu
done

echo; echo "# Commands listed by --help (yes/no)"
for v in $ALL; do
  line=
  for c in "diag" "lm" "board" "agentnet" "sign" "companion" "vm templates" "tunnel invite" "tunnel join"; do
    if clean $v/mistl $c --help 2>&1 | grep -qE "^Usage: [^ ]+ $c( |\$)"; then a=yes; else a=no; fi
    case $v in v0.3.0|v0.4.0-beta.1) want=no;; *) want=yes;; esac
    [ $a = $want ] || { bad=1; a="$a(UNEXPECTED)"; }
    line="$line $c=$a;"
  done
  echo "$v |$line"
done

echo; echo "# Runs, without network"
for v in $PRE; do
  timeout 200 bwrap --unshare-net --unshare-pid --die-with-parent --clearenv --setenv PATH /usr/bin:/bin \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --ro-bind /etc /etc --proc /proc --dev /dev --tmpfs /tmp --ro-bind "$W" /w \
    --overlay-src "$W/cache" --tmp-overlay /cache --ro-bind "$self" /check.sh \
    bash /check.sh --inside $v > run-$v.txt 2>&1 &
  pids="${pids:-} $!"
done
for p in $pids; do wait $p || bad=1; done
for v in $PRE; do cat run-$v.txt; done
echo; echo "result: $([ $bad = 0 ] && echo OK || echo FAILED)"
exit $bad
