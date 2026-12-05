#!/usr/bin/env bash
# GeZi 构建脚本 —— macOS / Linux 入口
# 构建 Rust + Tauri 应用（gezi-tauri/app），默认产出可直接运行/分发的执行物。
# 旧的 .NET WPF 工程（src/）已不再由本脚本构建。
set -euo pipefail

ScriptDir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
AppDir="$ScriptDir/gezi-tauri/app"

Target=""
Arch=""
Config="Release"

usage() {
  cat <<'EOF'
用法: ./build.sh [选项]

  -t <target>   目标平台: windows | macos | linux（别名 win / osx）
                省略则自动识别当前系统
  -a <arch>     架构: x64 | arm64
                省略则自动识别当前 CPU
  -c <config>   Release（默认）| Debug
  -h, --help    显示本帮助

输出:
  output/build/<target>.<arch>/   中间编译产物（cargo target）
  output/target/<target>.<arch>/  最终执行物（.app / .dmg / .msi / .deb ...）
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -t|-a|-c)
      [[ $# -ge 2 ]] || { echo "错误: $1 缺少参数" >&2; exit 1; }
      case "$1" in
        -t) Target="$2" ;;
        -a) Arch="$2" ;;
        -c) Config="$2" ;;
      esac
      shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "错误: 未知参数 '$1'" >&2; usage >&2; exit 1 ;;
  esac
done

normalize_target() {
  case "${1,,}" in
    windows|win)          printf 'windows' ;;
    macos|osx|darwin|mac) printf 'macos' ;;
    linux)                printf 'linux' ;;
    *)                    printf '' ;;
  esac
}

normalize_arch() {
  case "${1,,}" in
    x64|amd64|x86_64) printf 'x64' ;;
    arm64|aarch64)    printf 'arm64' ;;
    *)                printf '' ;;
  esac
}

detect_target() {
  case "$(uname -s)" in
    Darwin*)              printf 'macos' ;;
    Linux*)               printf 'linux' ;;
    MINGW*|MSYS*|CYGWIN*) printf 'windows' ;;
    *)                    printf '' ;;
  esac
}

detect_arch() {
  case "$(uname -m)" in
    x86_64|amd64)  printf 'x64' ;;
    arm64|aarch64) printf 'arm64' ;;
    *)             printf '' ;;
  esac
}

if [[ -z "$Target" ]]; then
  Target="$(detect_target)"
  [[ -n "$Target" ]] || { echo "错误: 无法识别当前系统，请用 -t 指定" >&2; exit 1; }
  echo "自动识别目标平台: $Target"
else
  original="$Target"
  Target="$(normalize_target "$Target")"
  [[ -n "$Target" ]] || { echo "错误: 不支持的目标平台 '$original'" >&2; exit 1; }
fi

if [[ -z "$Arch" ]]; then
  Arch="$(detect_arch)"
  [[ -n "$Arch" ]] || { echo "错误: 无法识别当前架构，请用 -a 指定" >&2; exit 1; }
  echo "自动识别架构: $Arch"
else
  original="$Arch"
  Arch="$(normalize_arch "$Arch")"
  [[ -n "$Arch" ]] || { echo "错误: 不支持的架构 '$original'" >&2; exit 1; }
fi

case "$Config" in
  Release|Debug) ;;
  *) echo "错误: 配置只能是 Release 或 Debug（收到 '$Config'）" >&2; exit 1 ;;
esac

case "$Target.$Arch" in
  macos.arm64)   RUST_TARGET="aarch64-apple-darwin" ;;
  macos.x64)     RUST_TARGET="x86_64-apple-darwin" ;;
  windows.x64)   RUST_TARGET="x86_64-pc-windows-msvc" ;;
  windows.arm64) RUST_TARGET="aarch64-pc-windows-msvc" ;;
  linux.x64)     RUST_TARGET="x86_64-unknown-linux-gnu" ;;
  linux.arm64)   RUST_TARGET="aarch64-unknown-linux-gnu" ;;
  *) echo "错误: 不支持的组合 $Target.$Arch" >&2; exit 1 ;;
esac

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

BuildDir="$ScriptDir/output/build/$Target.$Arch"
TargetDir="$ScriptDir/output/target/$Target.$Arch"
mkdir -p "$ScriptDir/output/build" "$TargetDir"

# 复用既有编译缓存：首次把 app/target 迁移到约定目录（同盘 rename，瞬间完成）。
if [[ ! -e "$BuildDir" && -d "$AppDir/target" ]]; then
  mv "$AppDir/target" "$BuildDir"
fi
mkdir -p "$BuildDir"

# 判断是否本机构建（决定是否加 --target，以及 bundle 子路径）
CurrentTarget="$(detect_target)"
CurrentArch="$(detect_arch)"
if [[ "$Target" == "$CurrentTarget" && "$Arch" == "$CurrentArch" ]]; then
  HostBuild=1
  TauriArgs=()
  BundleSub="release"
else
  HostBuild=0
  TauriArgs=(--target "$RUST_TARGET")
  BundleSub="$RUST_TARGET/release"
  if command -v rustup >/dev/null 2>&1; then
    if ! rustup target list --installed 2>/dev/null | grep -qx "$RUST_TARGET"; then
      echo "错误: 未安装 Rust target '$RUST_TARGET'" >&2
      echo "      请运行: rustup target add $RUST_TARGET" >&2
      exit 1
    fi
  fi
  echo "跨平台构建: 需要对应平台的交叉工具链（Tauri 不保证可直接交叉）" >&2
fi

if [[ "$Config" == "Debug" ]]; then
  TauriArgs+=(--debug)
  BundleSub="${BundleSub%release}debug"
fi

echo "目标:     $Target.$Arch  (Rust target: $RUST_TARGET)"
echo "配置:     $Config"
echo "中间产物: $BuildDir"
echo "最终产物: $TargetDir"

echo "开始构建（Tauri）..."
cd "$AppDir"
CARGO_TARGET_DIR="$BuildDir" npm run tauri -- build "${TauriArgs[@]}"

BundleRoot="$BuildDir/$BundleSub/bundle"
if [[ ! -d "$BundleRoot" ]]; then
  echo "错误: 未找到打包产物目录 $BundleRoot" >&2
  exit 1
fi

# 收集并复制最终产物（只取真正的分发包，排除 bundle_dmg.sh / icon.icns 等辅助文件）
shopt -s nullglob
copied=0
for sub in macos dmg msi nsis deb appimage; do
  for item in "$BundleRoot/$sub"/*; do
    [[ -e "$item" ]] || continue
    case "$item" in
      *.app|*.dmg|*.msi|*.exe|*.deb|*.rpm|*.AppImage)
        base="$(basename "$item")"
        rm -rf "$TargetDir/$base"
        cp -R "$item" "$TargetDir/"
        copied=$((copied + 1))
        ;;
    esac
  done
done
shopt -u nullglob

echo ""
echo "完成。最终产物（$copied 项）位于: $TargetDir"
ls -lh "$TargetDir"
