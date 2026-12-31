export LANG=C.UTF-8
export PATH=/usr/bin:/bin HOME=/root DISPLAY=:0 FONTCONFIG_FILE=/etc/fonts.conf
export USER=root LOGNAME=root SHELL=/bin/sh XDG_DATA_DIRS=/usr/share XDG_CONFIG_HOME=/root/.config
export XDG_CONFIG_DIRS=/etc/xdg XDG_CURRENT_DESKTOP=XFCE XDG_SESSION_TYPE=x11 XDG_MENU_PREFIX=xfce-
export GIO_USE_VFS=local
unset SESSION_MANAGER
set -e
if [ -x /mount-home ]; then
    mkdir -p /run/starry-disk/ubuntu
    chmod 700 /run/starry-disk
    /mount-home
    if [ ! -d /home/starry ]; then
        cp -R /etc/skel /home/starry
        chown -R 1000:1000 /home/starry
    fi
else
    chown -R 1000:1000 /home/starry
fi
mkdir -p /home/.login /run/user/1000
chmod 700 /root /home/.login /run/user/1000 /home/starry
chown 1000:1000 /run/user/1000
chmod 1777 /tmp
mkdir -p /var/lib/dbus /run/user/0 /tmp/.X11-unix
export XDG_RUNTIME_DIR=/run/user/0 GSETTINGS_BACKEND=memory NO_AT_BRIDGE=1
dbus-uuidgen --ensure
mkdir -p /run/dbus /tmp/.ICE-unix
chmod 1777 /tmp/.ICE-unix /tmp/.X11-unix
dbus-daemon --system
dbus-send --system --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.ListNames && echo "System bus ready"
sh /seed-input.sh
cat /usr/lib/os-release
ls /dev/dri /dev/tty* /dev/fb* /dev/input || true
set -- /usr/lib/xorg/Xorg :0 -nolisten tcp -noreset -verbose 4 -logfile /tmp/Xorg.log vt1
if [ -x /usr/bin/mali-gles ]; then
    export MESA_SHADER_CACHE_DISABLE=true
    /usr/bin/mali-gles || { echo "Mali GLES check failed"; exit 1; }
    # Keep shader compatibility and CPU affinity local to Xorg. One
    # scheduler interval per refresh avoids a 5 ms signal storm under load.
    force_glsl_version=130 taskset -c 4-7 "$@" -schedInterval 16 &
else
    "$@" &
fi
server=$!
trap 'kill "$server" 2>/dev/null || true' TERM
tries=0
until xdpyinfo 2>/dev/null | grep dimensions; do
    if ! kill -0 "$server" || [ "$tries" -ge 30 ]; then
        cat /tmp/Xorg.log
        kill "$server" 2>/dev/null || true
        wait "$server" || true
        exit 1
    fi
    tries=$((tries + 1))
    sleep 1
done
if [ -x /usr/bin/mali-gles ] && ! grep -Fq 'glamor X acceleration enabled on Mali-G610 (Panfrost)' /tmp/Xorg.log; then
    echo "Xorg Mali acceleration failed"
    kill "$server" || true
    wait "$server" || true
    exit 1
fi
xset s off
xset -dpms || true
xsetroot -solid '#224061'
/login || echo "Greeter ended without a session"
sync
kill "$server" || true
wait "$server" || true
echo "Xfce session ended"
