# The Xfce session manager owns xfwm4, xfsettingsd, the panel, Thunar and xfdesktop.
# Compose a complete window move before Xorg publishes damage. KMS already
# paces updates, so do not add a second GLX or XPresent wait in xfwm4.
xfconf-query -c xfwm4 -p /general/vblank_mode -n -t string -s off
for shadow in show_frame_shadow show_dock_shadow show_popup_shadow; do
    xfconf-query -c xfwm4 -p "/general/$shadow" -n -t bool -s false
done
xfconf-query -c xfwm4 -p /general/use_compositing -n -t bool -s true
xfconf-query -c xsettings -p /Net/IconThemeName -n -t string -s elementary-xfce-dark
xfconf-query -c xsettings -p /Net/ThemeName -n -t string -s Greybird
xfconf-query -c xfwm4 -p /general/theme -n -t string -s Greybird
xfce4-session &
session=$!
# Wait for real application windows, not the hidden 10x10 GTK helpers.
# A slow startup must not prevent the lab operator from logging out.
geometry() {
    printf '%s\n' "$tree" | grep -Eo -m 1 "$1"
}
ready() {
    tree=$(xwininfo -root -tree) || return 1
    panel=$(geometry '\("xfce4-panel" "Xfce4-panel"\)  1920x[1-9][0-9]*') &&
    desktop=$(geometry '\("xfdesktop" "Xfdesktop"\)  1920x1080') &&
    terminal=$(geometry '\("xfce4-terminal" "Xfce4-terminal"\)  [1-9][0-9]{2,}x[1-9][0-9]{2,}') &&
    files=$(geometry '\("Thunar" "Thunar"\)  [1-9][0-9]{2,}x[1-9][0-9]{2,}') || return 1
    # Limit each serial record to a verified class and size. A full tree
    # includes user titles and can be split by unrelated kernel messages.
    printf '%s\n' "$panel" "$desktop" "$terminal" "$files"
}
tries=0
windows=ready
until ready; do
    if ! kill -0 "$session"; then echo "Xfce session failed"; exit 1; fi
    if [ "$tries" -ge 45 ]; then echo "Xfce startup incomplete"; windows=incomplete; break; fi
    tries=$((tries + 1))
    sleep 1
done
xfconf-query -c xfce4-panel -p /plugins/plugin-4
xprop -root _NET_SUPPORTING_WM_CHECK
check-desktop < /etc/xfce-icons || echo "Xfce desktop check failed"
if [ "$windows" = ready ] && [ -x /usr/bin/check-drag ]; then
    /usr/bin/check-drag || echo "DRAG failed"
fi
dbus-send --session --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.ListNames
if [ -f /etc/serial-logout ]; then
    # Opt-in lab control, running as the desktop user on the session bus.
    # Only accept a complete, literal command. Never pass serial input to sh.
    (
        echo "GUI serial logout ready"
        while IFS= read -r request; do
            if [ "$request" = xfce-logout ]; then
                xfce4-session-logout --logout --fast && break
            fi
        done
    ) </dev/ttyS2 &
    listener=$!
fi
wait "$session"
status=$?
if [ -n "$listener" ]; then
    kill "$listener" 2>/dev/null || true
    wait "$listener" 2>/dev/null || true
fi
exit "$status"
