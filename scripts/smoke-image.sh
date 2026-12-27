#!/usr/bin/env bash
set -euo pipefail

: "${TEST_IMAGE:?缺少待验证的镜像}"
: "${EXPECTED_ARCH:?缺少待验证的架构}"
name="tv-rust-smoke-${EXPECTED_ARCH}-$$"
work=$(mktemp -d)
cleanup() {
  docker logs "$name" 2>/dev/null || true
  docker rm --force --volumes "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

test "$(docker run --rm --entrypoint dpkg "$TEST_IMAGE" --print-architecture)" = "$EXPECTED_ARCH"
test "$(docker run --rm --entrypoint id "$TEST_IMAGE" -u)" = "10001"
docker image inspect "$TEST_IMAGE" | jq -e '.[0].Config.Env | all(startswith("TV_BUNDLED_PLUGINS=") | not)'
docker run --detach --name "$name" --init \
  --publish 127.0.0.1::3000 --read-only \
  --tmpfs /tmp:size=256m,mode=1777 \
  --security-opt no-new-privileges:true --cap-drop ALL "$TEST_IMAGE"
port=$(docker inspect --format '{{(index (index .NetworkSettings.Ports "3000/tcp") 0).HostPort}}' "$name")
base="http://127.0.0.1:$port"
docker exec "$name" find /app /usr/local/bin /data -name plugin.json -o -name 'tv-plugin-*' > "$work/bundled"
test ! -s "$work/bundled"
curl --fail --silent --show-error --retry 30 --retry-all-errors --retry-delay 1 \
  --retry-max-time 60 --connect-timeout 2 --max-time 5 \
  --output "$work/health.json" "$base/api/health"
jq -e '.ok == true and .plugins == {}' "$work/health.json"
version_url="$base/v/api/v1/sys/version"
test "$(curl -sS -o /dev/null -w '%{http_code}' --max-time 5 "$version_url")" = 404
curl --fail --silent --show-error --max-time 5 "$base/api/status" | jq -e '.initialized == false'
curl --fail --silent --show-error --max-time 5 "$base/" > "$work/index.html"
[[ "$(<"$work/index.html")" == *'id="root"'* ]]
docker exec "$name" ffprobe -version

# 所有写操作都只针对本脚本启动的容器及临时数据卷。
api() {
  local route=$1
  shift
  curl -fsS --max-time 45 --cookie "$work/cookie" -H 'X-TV-Request: 1' "$base/api/$route" "$@"
}

expect_import_blocked() {
  local status
  status=$(curl -sS -o /dev/null -w '%{http_code}' --max-time 5 --cookie "$work/cookie" \
    -H 'X-TV-Request: 1' --json "@$work/subscription.json" "$base/api/subscriptions")
  [[ "$status" == 400 || "$status" == 503 ]]
}

openssl rand -hex 18 | jq -R '{username:"smoke", password:.}' > "$work/account.json"
api setup --json "@$work/account.json" | jq -e '.ok'
api login --json "@$work/account.json" --cookie-jar "$work/cookie" | jq -e '.user.admin'
api plugins | jq -e '.plugins == []'
api subscriptions | jq -e '.importers == [] and .subscriptions == []'
jq -n '{
  plugin_id:"lunatv", name:"示例",
  content:({api_site:{demo:{name:"示例源", api:"https://example.com/api"}}} | tojson)
}' > "$work/subscription.json"
expect_import_blocked

# 单独验证宿主可省略插件包目录。CI 使用独立打包任务生成的同一批发布附件。
if [[ -z "${PLUGIN_PACKAGE_DIR:-}" ]]; then
  exit 0
fi
for id in fntv lunatv; do
  archives=("$PLUGIN_PACKAGE_DIR"/tv-plugin-"$id"-*.tar.gz)
  if [[ ${#archives[@]} -ne 1 || ! -f "${archives[0]}" ]]; then
    echo "插件目录中必须恰好有一个 $id 安装包" >&2
    exit 1
  fi
  file=${archives[0]##*/}
  size=$(wc -c < "${archives[0]}")
  sha256=$(awk -v file="$file" 'NF == 2 && $2 == file {print $1}' "$PLUGIN_PACKAGE_DIR/SHA256SUMS")
  [[ $sha256 =~ ^[0-9a-f]{64}$ ]]
  api plugins/preview --data-binary "@${archives[0]}" -H 'Content-Type: application/octet-stream' \
    | jq -e --arg id "$id" --arg file "$file" --arg sha256 "$sha256" --argjson size "$size" '
        select(.id == $id and .installed_version == null and $file == "tv-plugin-\($id)-\(.version).tar.gz"
               and .sha256 == $sha256 and .size == $size) | {token}' > "$work/install.json"
  api plugins/install --json "@$work/install.json" | jq -e '.ok'
  api health | jq -e --arg id "$id" '.plugins[$id] == "ready"'
  if [[ "$id" == fntv ]]; then
    curl -fsS --max-time 5 "$version_url" \
      | jq -e '.code == 0 and .data.serverName == "TV Rust" and (.data.version | type) == "string"'
    expect_import_blocked
  fi
done
api plugins | jq -e '.plugins | length == 2 and all(.origin == "local" and .status == "ready")'
api subscriptions | jq -e '.importers | map(.id) == ["lunatv"]'
api subscriptions --json "@$work/subscription.json" | jq -e '.id | length > 0'
api sources | jq -e '.sources | map(.name) == ["示例源"]'
api plugins/lunatv/disable --json '{}' | jq -e '.ok'
api subscriptions | jq -e '.importers == []'
expect_import_blocked
api plugins/lunatv/enable --json '{}' | jq -e '.ok'
api sources | jq -e '.sources | map(.name) == ["示例源"]'
api plugins/lunatv -X DELETE | jq -e '.ok'
api subscriptions | jq -e '.importers == [] and (.subscriptions | length == 1)'
api sources | jq -e '.sources == []'
expect_import_blocked
api plugins/fntv -X DELETE | jq -e '.ok'
api health | jq -e '.plugins == {}'
test "$(curl -sS -o /dev/null -w '%{http_code}' --max-time 5 "$version_url")" = 404
