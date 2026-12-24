#!/bin/sh
# Builds Jhon.app next to this script, signed with a self-signed certificate that stays the same
# between builds. macOS ties its privacy grants to that certificate, so they survive a rebuild.
set -e
cd "$(dirname "$0")"
KC="$HOME/Library/Keychains/jhon-signing.keychain-db"
if [ ! -f "$KC" ]; then
  T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
  PW=$(/usr/bin/openssl rand -hex 24)
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=Jhon Local Signing" \
    -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=critical,codeSigning" \
    -keyout "$T/k.pem" -out "$T/c.pem" 2>/dev/null
  /usr/bin/openssl pkcs12 -export -inkey "$T/k.pem" -in "$T/c.pem" -out "$T/i.p12" -passout "pass:$PW"
  security create-keychain -p "$PW" "$KC"
  security set-keychain-settings "$KC"
  security import "$T/i.p12" -k "$KC" -P "$PW" -T /usr/bin/codesign >/dev/null
  security set-key-partition-list -S apple-tool:,apple: -s -k "$PW" "$KC" >/dev/null
  security add-generic-password -U -a jhon -s jhon-signing -w "$PW"
fi
security unlock-keychain -p "$(security find-generic-password -s jhon-signing -w)" "$KC"
ID=$(security find-identity -p codesigning "$KC" | awk '/Jhon Local Signing/ {print $2; exit}')
cargo build --release
rm -rf Jhon.app
mkdir -p Jhon.app/Contents/MacOS
cp Info.plist Jhon.app/Contents/
cp target/release/jhon Jhon.app/Contents/MacOS/
codesign --force --sign "$ID" --keychain "$KC" Jhon.app
du -sh Jhon.app
