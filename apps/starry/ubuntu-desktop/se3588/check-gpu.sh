#!/bin/sh
# Run inside a local X11 desktop. Refuse software renderers.
set -eu
export DISPLAY=${DISPLAY:-:0}
xrandr --current | grep -E '^HDMI[^ ]* connected (primary )?1920x1080[+]'
result=$(timeout 45 glmark2-es2 -s 1280x720 -b build:duration=6 -b shading:duration=6 -b texture:duration=6)
printf '%s\n' "$result"
printf '%s\n' "$result" | grep -Eq 'GL_RENDERER:[[:space:]]+Mali-G610([[:space:]]|$)'
for scene in build shading texture; do
    printf '%s\n' "$result" | grep -Eq "^\\[$scene\\].*FPS: [1-9][0-9]*"
done
echo "Mali-G610 OpenGL ES OK"
