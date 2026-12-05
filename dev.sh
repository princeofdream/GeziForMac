#!/usr/bin/env bash
# GeZi 开发调试脚本 —— 启动 Tauri dev（Vite 热重载 + Rust debug 构建）。
# 不生成 .app / .dmg 等分发包，直接打开应用窗口，适合日常调试。
set -euo pipefail

ScriptDir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
AppDir="$ScriptDir/gezi-tauri/app"

usage() {
  cat <<'EOF'
用法: ./dev.sh [选项]

  -h, --help    显示本帮助

说明:
  启动 Tauri 开发模式：Vite 热重载 + Rust debug 构建，直接打开应用窗口。
  不打包产物（如需 .app / .dmg 请用 ./build.sh）。
  按 Ctrl+C 退出。
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    *) echo "错误: 未知参数 '$1'" >&2; usage >&2; exit 1 ;;
  esac
done

[[ -f "$AppDir/package.json" ]] || {
  echo "错误: 未找到 Tauri 工程 $AppDir" >&2
  exit 1
}

if ! command -v node >/dev/null 2>&1; then
  echo "错误: 未找到 node，请先安装 Node.js" >&2
  exit 1
fi
if ! command -v cargo >/dev/null 2>&1; then
  echo "错误: 未找到 cargo，请先安装 Rust 工具链" >&2
  exit 1
fi

cd "$AppDir"

if [[ ! -d node_modules ]]; then
  echo "首次运行，安装前端依赖..."
  npm install
fi

echo "启动 Tauri 开发模式（Ctrl+C 退出）..."
exec npm run tauri dev
