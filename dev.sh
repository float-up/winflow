#!/usr/bin/env bash
# Stable development identity; no TCC resets, sudo, or certificate creation.
set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"
APP="$HOME/Applications/winflow-dev.app"
EXE="$APP/Contents/MacOS/winflow"
DATA="$HOME/Library/Application Support/winflow-dev"
LOG="$HOME/Library/Logs/winflow-dev.log"
STAGE=""
cleanup() { if [[ -n "$STAGE" ]]; then rm -rf "$STAGE"; fi; }
trap cleanup EXIT
fail() { echo "$*" >&2; exit 1; }
read_requirement() {
  # codesign prefixes implicit requirements with '# ' on some macOS versions.
  codesign -d -r- "$1" 2>/dev/null | sed -n 's/^# //; /^designated => /p'
}

usage() {
  cat <<'USAGE'
./dev.sh test                 Unit tests, without live event-tap permission test
./dev.sh doctor               Show signing identities and installed dev signature
./dev.sh build                Debug build + certificate signing -> dist/dev/winflow-dev.app
./dev.sh run [--show|--panel|--force-perm-dialog]
                             Build, verify, replace and restart fixed dev app
./dev.sh stop                 Stop only the installed development app
./dev.sh logs                 Follow development diagnostic log

build/run require WINFLOW_SIGN_IDENTITY=<40-character certificate SHA-1>.
Use the SAME certificate on every build. See docs/testing.md for first setup.
Set WINFLOW_DEV_RELEASE=1 for an optimized build. run accepts only one UI flag.
USAGE
}

dev_pids() {
  ps -axo pid=,comm= | awk -v exe="$EXE" '
    { pid=$1; sub(/^[[:space:]]*[0-9]+[[:space:]]+/, ""); if ($0 == exe) print pid }'
}

stop_dev() {
  local pid attempt
  for pid in $(dev_pids); do
    kill -TERM "$pid"
    for ((attempt=0; attempt<50; attempt++)); do
      if ! kill -0 "$pid" 2>/dev/null; then break; fi
      sleep 0.1
    done
    if kill -0 "$pid" 2>/dev/null; then fail "Dev process $pid did not exit; app has not been replaced."; fi
  done
}

build_dev() {
  local identity="${WINFLOW_SIGN_IDENTITY:-}" profile="debug" requirement
  [[ "$identity" =~ ^[[:xdigit:]]{40}$ ]] || fail 'Set WINFLOW_SIGN_IDENTITY to a certificate SHA-1 from: security find-identity -v -p codesigning'
  identity="$(printf '%s' "$identity" | tr '[:lower:]' '[:upper:]')"
  security find-identity -v -p codesigning | awk '{print $2}' | grep -Fxq "$identity" || fail 'Signing identity is not available/valid. See docs/testing.md.'
  if [[ "${WINFLOW_DEV_RELEASE:-0}" == 1 ]]; then
    profile=release
    cargo build --locked --release --target-dir "$ROOT/target/dev"
  else
    cargo build --locked --target-dir "$ROOT/target/dev"
  fi
  mkdir -p "$ROOT/dist/dev"
  STAGE="$(mktemp -d "$ROOT/dist/dev/.stage.XXXXXX")"
  local bundle="$STAGE/winflow-dev.app"
  mkdir -p "$bundle/Contents/MacOS"
  cp "$ROOT/target/dev/$profile/winflow" "$bundle/Contents/MacOS/winflow"
  cat > "$bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.winflow.dev</string>
<key>CFBundleName</key><string>winflow-dev</string>
<key>CFBundleDisplayName</key><string>winflow-dev</string>
<key>CFBundleExecutable</key><string>winflow</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>LSUIElement</key><true/>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
  codesign --force --sign "$identity" --timestamp=none "$bundle"
  codesign --verify --strict "$bundle"
  requirement="$(read_requirement "$bundle")"
  [[ "$requirement" == 'designated => '* && "$requirement" != *cdhash* ]] || fail 'Signature is not certificate-stable; refusing to install.'
  if [[ -d "$APP" ]]; then
    # Check compatibility BEFORE stopping the running app or overwriting it.
    local old_requirement
    old_requirement="$(read_requirement "$APP")"
    [[ "$old_requirement" == 'designated => '* ]] || fail 'Cannot read installed dev identity.'
    codesign --verify --strict -R="${old_requirement#designated => }" "$bundle" || fail 'New build does not match installed identity; keep the original signing certificate.'
  fi
  ditto "$bundle" "$ROOT/dist/dev/winflow-dev.app"
  echo "Built: $ROOT/dist/dev/winflow-dev.app"
}

command="${1:-help}"
if [[ $# -gt 0 ]]; then shift; fi
if [[ "$command" != run && $# -gt 0 ]]; then usage; exit 2; fi
case "$command" in
  help|--help|-h) usage ;;
  test) cargo test --locked --all-targets ;;
  doctor)
    security find-identity -v -p codesigning
    if [[ -d "$APP" ]]; then
      codesign -d -r- --verbose=2 "$APP"
      codesign --verify --strict "$APP"
    else
      echo "Dev app has not been installed: $APP"
    fi
    echo 'Signature diagnostics only. TCC status is checked by the app at launch.'
    ;;
  build) build_dev ;;
  run)
    [[ $# -le 1 ]] || fail 'run accepts at most one UI flag.'
    case "${1:-}" in ''|--show|--panel|--force-perm-dialog) ;; *) fail 'Unknown UI flag.' ;; esac
    # Two HID taps would make manual results ambiguous. Never kill production.
    others="$(ps -axo pid=,comm= | awk -v exe="$EXE" '
      { pid=$1; sub(/^[[:space:]]*[0-9]+[[:space:]]+/, ""); if ($0 != exe && ($0 ~ /\/winflow$/ || $0 == "winflow")) print pid " " $0 }')"
    [[ -z "$others" ]] || fail "Quit the other winflow instance from its menu before testing:
$others"
    build_dev
    stop_dev
    mkdir -p "$HOME/Applications" "$DATA" "$(dirname "$LOG")"
    ditto "$ROOT/dist/dev/winflow-dev.app" "$APP"
    codesign --verify --strict "$APP"
    # LaunchServices keeps TCC attribution consistent with normal .app launches.
    open -n "$APP" --env "WINFLOW_LOG_FILE=$LOG" \
      --env "WINFLOW_CONFIG_FILE=$DATA/settings.conf" --args "$@"
    echo "Launched: $APP"
    echo "Diagnostics: $LOG (./dev.sh logs)"
    ;;
  stop) stop_dev ;;
  logs) touch "$LOG"; tail -F "$LOG" ;;
  *) usage; exit 2 ;;
esac
