#!/usr/bin/env bash
# Shell logic for action.yml.
#   action.sh hash   print a hash of the hornet sources and the OS release
#   action.sh        run hornet with the HORNET_* environment variables
set -euo pipefail

if [ "${1:-}" = "hash" ]; then
  root=$(cd "$(dirname "$0")" && pwd)
  sources() {
    cd "$root"
    find . -path ./target -prune -o -path ./.git -prune -o -type f \
      \( -name Cargo.toml -o -name Cargo.lock -o -name '*.rs' -o -name '*.css' \) -print |
      LC_ALL=C sort |
      while IFS= read -r f; do
        printf '%s\n' "$f"
        cat "$f"
      done
  }
  if command -v sha256sum >/dev/null 2>&1; then
    src_hash=$(sources | sha256sum | cut -d' ' -f1)
  else
    src_hash=$(sources | shasum -a 256 | cut -d' ' -f1)
  fi
  case "$(uname -s)" in
    Linux)
      if [ -r /etc/os-release ]; then
        os=$(
          . /etc/os-release
          printf '%s-%s' "${ID:-linux}" "${VERSION_ID:-unknown}"
        )
      else
        os=linux-unknown
      fi
      ;;
    Darwin)
      os="macos-$(sw_vers -productVersion 2>/dev/null || printf unknown)"
      ;;
    *)
      os=$(uname -sr | tr ' ' '-')
      ;;
  esac
  printf '%s-%s\n' "$src_hash" "$os"
  exit 0
fi

: "${HORNET_FILE:?HORNET_FILE is required}"
args=(run "$HORNET_FILE")

add_lines() {
  local flag=$1 value=$2 line
  while IFS= read -r line; do
    line=${line%$'\r'}
    case "$line" in
      *[!$' \t']*)
        args+=("$flag" "$line")
        ;;
    esac
  done <<< "$value"
}

add_lines -w "${HORNET_WORKFLOWS:-}"
add_lines -i "${HORNET_INPUTS:-}"
if [ -n "${HORNET_BASE_URL:-}" ]; then
  args+=(--base-url "$HORNET_BASE_URL")
fi
if [ -n "${HORNET_JUNIT:-}" ]; then
  args+=(--junit "$HORNET_JUNIT")
fi
if [ -n "${HORNET_HTML:-}" ]; then
  args+=(--html "$HORNET_HTML")
fi

exec "${HORNET_BIN:-hornet}" "${args[@]}"
