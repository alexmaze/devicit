#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$ROOT/dist/Devicit.app"
BIN="$ROOT/target/release/devicit"

cd "$ROOT"

if [[ ! -f "$ROOT/assets/AppIcon.icns" ]]; then
  if python3 -c "import PIL" >/dev/null 2>&1; then
    python3 "$ROOT/scripts/make-app-icon.py"
  else
    echo "缺少 assets/AppIcon.icns，且当前 Python 没有 Pillow" >&2
    exit 1
  fi
fi

cargo build --release

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/devicit"
cp "$ROOT/packaging/Info.plist" "$APP/Contents/Info.plist"
cp "$ROOT/assets/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"
cp "$ROOT/NOTICE" "$APP/Contents/Resources/NOTICE"
printf 'APPL????' > "$APP/Contents/PkgInfo"
chmod +x "$APP/Contents/MacOS/devicit"

codesign --force --deep --sign - "$APP"
echo "built $APP"
