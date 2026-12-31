#!/bin/bash
# 既存 Node 版 unit を Rust バイナリ起動へ書き換える移行スクリプト（冪等）。
# 使い方: migrate-to-rust.sh <サービス名> <Rustバイナリ絶対パス>
set -u
SERVICE="${1:-selfrss}"
BIN="${2:-}"
UNIT="/etc/systemd/system/${SERVICE}.service"
[ -n "$BIN" ] || exit 0
[ -f "$UNIT" ] || exit 0
[ -f "$BIN" ] || exit 0
chmod +x "$BIN" 2>/dev/null || true
EXEC_LINE="$(grep -m1 '^ExecStart=' "$UNIT" || true)"
case "$EXEC_LINE" in
  *"$BIN"*) exit 0 ;;
  *node*) ;;
  *) exit 0 ;;
esac
cp -n "$UNIT" "${UNIT}.bak-node" 2>/dev/null || true
TMP="$(mktemp)"
sed "s|^ExecStart=.*|ExecStart=${BIN}|" "$UNIT" > "$TMP" || { rm -f "$TMP"; exit 1; }
cat "$TMP" > "$UNIT" || { rm -f "$TMP"; exit 1; }
rm -f "$TMP"
systemctl daemon-reload
systemctl restart "$SERVICE"
