#!/bin/sh
# Starts Redis, the .NET image and the Rust image, then requires equal answers and equal stored data.
#
#   src-rs/parity/run.sh           builds both images from this checkout
#   KEEP=1 src-rs/parity/run.sh    leaves the containers up for a look afterwards
#
# Needs Docker on a Linux host; no toolchain. PYTHON_IMAGE names another driver image.
set -eu
cd "$(dirname "$0")/.."
name="parity-${GITHUB_RUN_ID:-$$}"
cleanup() {
  [ -n "${KEEP:-}" ] || { docker rm -f "$name-redis" "$name-net" "$name-rs" >/dev/null 2>&1; docker network rm "$name" >/dev/null 2>&1; }
}
trap cleanup EXIT
docker build -q -t "$name-net" .. >/dev/null
docker build -q -t "$name-rs" . >/dev/null
docker network create "$name" >/dev/null
docker run -d --name "$name-redis" --network "$name" redis:7-alpine >/dev/null
for side in net rs; do
  docker run -d --name "$name-$side" --network "$name" -e ConnectionStrings__Redis="$name-redis:6379" -e ENVIRONMENT="$side" \
    -e 'TemplateHistory__Rules__0__Pattern=promotion-*' -e TemplateHistory__Rules__0__RetentionDays=1 \
    -e TemplateHistory__Rules__0__MinVersions=5 -e TemplateHistory__Rules__0__ExpiredRuleRetentionDays=380 \
    "$name-$side" >/dev/null
done
# The driver runs inside the network, so no port is published and nothing depends on the host.
docker run --rm -i --network "$name" -e SEED="${SEED:-1}" -e ROUNDS="${ROUNDS:-150}" "${PYTHON_IMAGE:-python:3.13-alpine}" sh -c '
  for side in net rs; do
    for i in $(seq 60); do wget -qO- "http://'"$name"'-$side:8080/health" >/dev/null 2>&1 && break; sleep 1; done
  done
  exec python3 -I - "$@"' sh "http://$name-net:8080" "http://$name-rs:8080" "$name-redis:6379" net rs < parity/parity.py
