#!/bin/sh
# Run inside the Alpine reference container after installing the listed packages.
set -eu
dest=$1
mkdir -p "$dest/lib" "$dest/terminfo"
cp /usr/bin/jq /usr/bin/tmux "$dest/"
for lib in libgcc_s.so.1 libstdc++.so.6 libjq.so.1 libonig.so.5 libncursesw.so.6 libevent_core-2.1.so.7; do
    cp -L "/usr/lib/$lib" "$dest/lib/"
done
cp -rL /etc/terminfo/. "$dest/terminfo/"
