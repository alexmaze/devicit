#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$ROOT/dist/Devicit.app"
TARGET="${TARGET:-}"
RELEASE_ARTIFACTS="${RELEASE_ARTIFACTS:-0}"

for arg in "$@"; do
  case "$arg" in
    --release-artifacts)
      RELEASE_ARTIFACTS=1
      ;;
    *)
      echo "未知参数: $arg" >&2
      exit 1
      ;;
  esac
done

cd "$ROOT"

if [[ -z "${VERSION:-}" ]]; then
  VERSION="$(python3 -c 'import pathlib, re; text = pathlib.Path("Cargo.toml").read_text(encoding="utf-8"); m = re.search(r"(?ms)^\[package\].*?^version\s*=\s*\"([^\"]+)\"", text); print(m.group(1) if m else "0.1.0")')"
fi
VERSION="${VERSION#v}"

if [[ ! -f "$ROOT/assets/AppIcon.icns" ]]; then
  if python3 -c "import PIL" >/dev/null 2>&1; then
    python3 "$ROOT/scripts/make-app-icon.py"
  else
    echo "缺少 assets/AppIcon.icns，且当前 Python 没有 Pillow" >&2
    exit 1
  fi
fi

if [[ -n "$TARGET" ]]; then
  DEVICIT_VERSION="$VERSION" cargo build --release --locked --target "$TARGET"
  BIN="$ROOT/target/$TARGET/release/devicit"
else
  DEVICIT_VERSION="$VERSION" cargo build --release
  BIN="$ROOT/target/release/devicit"
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/devicit"
cp "$ROOT/packaging/Info.plist" "$APP/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" "$APP/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $VERSION" "$APP/Contents/Info.plist"
cp "$ROOT/assets/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"
cp "$ROOT/NOTICE" "$APP/Contents/Resources/NOTICE"
printf 'APPL????' > "$APP/Contents/PkgInfo"
chmod +x "$APP/Contents/MacOS/devicit"

codesign --force --deep --sign - "$APP"
codesign --verify --deep --strict "$APP"
echo "built $APP (version $VERSION)"

if [[ "$RELEASE_ARTIFACTS" == "1" ]]; then
  case "${TARGET:-$(uname -m)}" in
    aarch64-apple-darwin|arm64)
      ARCH="arm64"
      ;;
    x86_64-apple-darwin|x86_64)
      ARCH="x86_64"
      ;;
    *)
      ARCH="$(uname -m)"
      ;;
  esac

  ZIP="$ROOT/dist/Devicit-v${VERSION}-macos-${ARCH}.zip"
  DMG="$ROOT/dist/Devicit-v${VERSION}-macos-${ARCH}.dmg"
  SUMS="$ROOT/dist/SHA256SUMS.txt"

  rm -f "$ZIP" "$DMG" "$SUMS"

  ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"

  STAGE="$(mktemp -d "${TMPDIR:-/tmp}/devicit-dmg.XXXXXX")"
  trap 'rm -rf "$STAGE"' EXIT
  ditto "$APP" "$STAGE/Devicit.app"
  ln -s /Applications "$STAGE/Applications"
  hdiutil create -volname "Devicit" -srcfolder "$STAGE" -ov -format UDZO "$DMG"
  rm -rf "$STAGE"
  trap - EXIT

  (
    cd "$ROOT/dist"
    shasum -a 256 "$(basename "$DMG")" "$(basename "$ZIP")" > "$SUMS"
  )

  echo "packaged $DMG"
  echo "packaged $ZIP"
  echo "checksums $SUMS"
fi
