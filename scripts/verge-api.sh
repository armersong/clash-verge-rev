#!/bin/bash
# Clash Verge Rev 本地控制接口的命令行客户端。
#
# 通过应用内置的本地 HTTP 服务（127.0.0.1，端口记录在应用数据目录的
# singleton-instance.json 中）管理订阅与切换节点。
#
# 用法:
#   verge-api.sh list                       列出所有订阅
#   verge-api.sh add <URL> [名称]           添加订阅（导入并解析）
#   verge-api.sh delete <uid>               删除订阅
#   verge-api.sh refresh <uid>              刷新指定订阅
#   verge-api.sh servers                    列出策略组与节点
#   verge-api.sh refresh-servers            刷新当前订阅并重新列出节点
#   verge-api.sh select <策略组> <节点>      切换节点（选择会持久化）
#
# 环境变量:
#   VERGE_API_HOST   服务地址（默认 127.0.0.1）
#   VERGE_API_PORT   服务端口（默认从 singleton-instance.json 读取）
set -euo pipefail

APP_ID="io.github.clash-verge-rev.clash-verge-rev"
HOST="${VERGE_API_HOST:-127.0.0.1}"
PORT="${VERGE_API_PORT:-}"

usage() {
    grep '^#   ' "$0" | sed 's/^#   //'
    exit 0
}

find_record_file() {
    local base
    case "$(uname -s)" in
        Darwin) base="$HOME/Library/Application Support" ;;
        Linux) base="${XDG_DATA_HOME:-$HOME/.local/share}" ;;
        *) base="$(printf '%s' "${APPDATA:-$HOME/AppData/Roaming}" | tr '\\' '/')" ;;
    esac
    local dir
    for dir in "$base/$APP_ID" "$base/$APP_ID.dev"; do
        if [ -f "$dir/singleton-instance.json" ]; then
            printf '%s\n' "$dir/singleton-instance.json"
            return 0
        fi
    done
    echo "未找到 $base 下的 singleton-instance.json，请确认应用已启动" >&2
    return 1
}

resolve_port() {
    if [ -n "$PORT" ]; then
        printf '%s\n' "$PORT"
        return 0
    fi
    local record
    record=$(find_record_file) || return 1
    local port
    port=$(sed -n 's/.*"port"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$record" | head -n1)
    if [ -z "$port" ]; then
        echo "无法从 $record 解析端口" >&2
        return 1
    fi
    printf '%s\n' "$port"
}

escape_json() {
    printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

request() {
    local method=$1 path=$2 body=${3:-}
    # The local service must never be reached through an HTTP proxy.
    local args=(-fsS --noproxy '*' -X "$method" -H 'Content-Type: application/json')
    [ -n "$body" ] && args+=(-d "$body")
    curl "${args[@]}" "http://$HOST:$PORT$path"
}

json_or_raw() {
    if command -v jq >/dev/null 2>&1; then
        jq . 2>/dev/null || cat
    else
        cat
    fi
}

fail_usage() {
    echo "用法错误：$1" >&2
    echo "运行 '$0'（不带参数）查看用法" >&2
    exit 2
}

[ $# -eq 0 ] && usage

command=$1
shift

PORT=$(resolve_port)

case "$command" in
    list)
        request GET /api/subscriptions | json_or_raw
        ;;
    add)
        [ $# -ge 1 ] || fail_usage "add <URL> [名称]"
        url=$(escape_json "$1")
        body="{\"url\":\"$url\"}"
        if [ $# -ge 2 ]; then
            name=$(escape_json "$2")
            body="{\"url\":\"$url\",\"name\":\"$name\"}"
        fi
        request POST /api/subscriptions "$body" | json_or_raw
        ;;
    delete)
        [ $# -eq 1 ] || fail_usage "delete <uid>"
        uid=$(escape_json "$1")
        request DELETE "/api/subscriptions/$uid" | json_or_raw
        ;;
    refresh)
        [ $# -eq 1 ] || fail_usage "refresh <uid>"
        uid=$(escape_json "$1")
        request POST "/api/subscriptions/$uid/refresh" '{}' | json_or_raw
        ;;
    servers)
        request GET /api/servers | json_or_raw
        ;;
    refresh-servers)
        request POST /api/servers/refresh '{}' | json_or_raw
        ;;
    select)
        [ $# -eq 2 ] || fail_usage "select <策略组> <节点>"
        group=$(escape_json "$1")
        node=$(escape_json "$2")
        request POST /api/servers/select "{\"group\":\"$group\",\"node\":\"$node\"}" | json_or_raw
        ;;
    *)
        fail_usage "未知命令：$command"
        ;;
esac
