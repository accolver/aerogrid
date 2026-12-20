#!/usr/bin/env bash
set -euo pipefail
app="${1:?supply an output directory}/AeroGridFixture.app"
mkdir -p "$app/Contents/MacOS"
mode=single
source_file=Fixture.swift
if [[ ${2:-} == --multi ]]; then
    mode=multi
    source_file=MultiFixture.swift
fi
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>AeroGridFixture</string>
<key>CFBundleIdentifier</key><string>io.aerogrid.test.fixture.$mode</string>
<key>CFBundleName</key><string>AeroGridFixture</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
</dict></plist>
PLIST
xcrun swiftc -parse-as-library "$(dirname "$0")/$source_file" -o "$app/Contents/MacOS/AeroGridFixture"
codesign --force --sign - "$app"
codesign --verify --strict "$app"
