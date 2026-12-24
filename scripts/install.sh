#!/bin/sh
# Adds the app to the applications menu, which is also where Linux takes its icon from. No administrator needed.
set -e
cd "$(dirname "$0")"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
install -Dm755 can-you-see-my-screen "$HOME/.local/bin/can-you-see-my-screen"
install -Dm644 icon.png "$data/icons/hicolor/256x256/apps/can-you-see-my-screen.png"
mkdir -p "$data/applications"
cat > "$data/applications/can-you-see-my-screen.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Can you see my screen?
Comment=Share your screen with friends
Exec="$HOME/.local/bin/can-you-see-my-screen"
Icon=can-you-see-my-screen
StartupWMClass=can-you-see-my-screen
Categories=Network;
EOF
echo "Done. Look for \"Can you see my screen?\" in the applications menu."
