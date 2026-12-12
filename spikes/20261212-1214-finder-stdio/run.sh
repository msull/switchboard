#!/bin/sh
# Build a throwaway .app whose executable records where fd 0-2 point, then
# start it with `open` (LaunchServices, as Finder and login items do).
set -eu
W=$(mktemp -d)
A="$W/Probe.app/Contents"
mkdir -p "$A/MacOS"
cat > "$A/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>probe</string>
<key>CFBundleIdentifier</key><string>test.switchboard.stdio-probe</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
P
cat > "$A/MacOS/probe" <<P
#!/bin/sh
echo "to stdout"
echo "to stderr" >&2
/usr/sbin/lsof -a -p \$\$ -d 0,1,2 -F fn > "$W/fds.tmp" 2>/dev/null
echo "inherited: \${SWITCHBOARD_PROBE:-unset}" >> "$W/fds.tmp"
mv "$W/fds.tmp" "$W/fds"
P
chmod +x "$A/MacOS/probe"
SWITCHBOARD_PROBE=from-caller open -W "$W/Probe.app"
cat "$W/fds"
rm -rf "$W"
