#!/usr/bin/env bash
# 构建「无头 Web 端」产物（给 NAS / 容器部署用）。
#
# 与桌面端不同，gezi-server 不链接 GTK/WebKit，因此不需要装 webkit2gtk。
#
# 用法:
#   ./scripts/build-server.sh              # 为本机架构构建（release）
#   ./scripts/build-server.sh --musl       # Linux 静态链接（Alpine/精简镜像）
#   ./scripts/build-server.sh --desktop    # 顺带构建桌面端安装包（需要 webkit2gtk-4.1）
#   ./scripts/build-server.sh --help
#
# 输出: ../../output/target/<os>.<arch>/web/
#   gezi-server   无头服务端
#   dist/         前端静态产物
#   start.sh      启动脚本
set -euo pipefail

AppDir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$AppDir"

usage() {
  sed -n '2,18p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

BuildDesktop=0
UseMusl=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --desktop) BuildDesktop=1 ;;
    --musl) UseMusl=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
  esac
  shift
done

case "$(uname -s)" in
  Darwin) OS=macos ;;
  Linux) OS=linux ;;
  *) echo "不支持的宿主系统: $(uname -s)" >&2; exit 1 ;;
esac

case "$(uname -m)" in
  x86_64|amd64) Arch=x64 ;;
  aarch64|arm64) Arch=arm64 ;;
  *) Arch="$(uname -m)" ;;
esac

command -v node >/dev/null 2>&1 || { echo "错误: 未找到 node" >&2; exit 1; }
command -v cargo >/dev/null 2>&1 || { echo "错误: 未找到 cargo" >&2; exit 1; }

RustArgs=()
BinPath="target/release/gezi-server"
if [[ $UseMusl == 1 ]]; then
  if [[ $OS != Linux ]]; then
    echo "错误: --musl 只能在 Linux 上构建" >&2
    exit 1
  fi
  case "$Arch" in
    x64) Target=x86_64-unknown-linux-musl ;;
    arm64) Target=aarch64-unknown-linux-musl ;;
    *) echo "错误: 未知架构 $Arch" >&2; exit 1 ;;
  esac
  if command -v rustup >/dev/null 2>&1 && ! rustup target list --installed | grep -qx "$Target"; then
    echo "错误: 未安装 target '$Target'（rustup target add $Target）" >&2
    exit 1
  fi
  RustArgs=(--target "$Target")
  BinPath="target/$Target/release/gezi-server"
fi

OutDir="$AppDir/../../output/target/$OS.$Arch/web"

echo "==> 构建前端"
npm run build

echo "==> 构建无头服务端（release）"
cargo build --release -p gezi-server "${RustArgs[@]}"

echo "==> 收集产物到 $OutDir"
mkdir -p "$OutDir"
cp "$BinPath" "$OutDir/gezi-server"
chmod +x "$OutDir/gezi-server"
rm -rf "$OutDir/dist"
cp -R dist "$OutDir/dist"

cat > "$OutDir/start.sh" <<'EOS'
#!/bin/sh
# 用法: ./start.sh [--port 8787] [--host 0.0.0.0] [--data-dir /data/gezi]
cd "$(dirname "$0")"
exec ./gezi-server --web --dist ./dist "$@"
EOS
chmod +x "$OutDir/start.sh"

if [[ $BuildDesktop == 1 ]]; then
  echo "==> 构建桌面端安装包（需要 libwebkit2gtk-4.1-dev / libgtk-3-dev 等）"
  npm run tauri -- build
fi

echo
echo "完成。Web 端产物: $OutDir"
echo "启动: cd \"$OutDir\" && ./start.sh --port 8787"
