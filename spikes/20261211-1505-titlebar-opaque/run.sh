#!/bin/zsh
# Usage: run.sh <mode> <theme> <outdir>   (needs Screen Recording for screencapture)
# Starts the yellow backdrop, then the spike; captures the root, overlay and pop-out
# windows by id and prints title-bar / overlay-corner pixels (rgba, window capture
# keeps alpha) plus a region screenshot of what the eye sees.
HERE=${0:A:h}; TOOLS=${TOOLS:-$HERE/tools}; BIN=${BIN:?path to spike binary}
mode=$1 theme=$2 out=$3; mkdir -p $out
$TOOLS/backdrop >/dev/null 2>&1 & BP=$!
sleep 1.5
SPIKE_MODE=$mode SPIKE_THEME=$theme $BIN >/dev/null 2>&1 & AP=$!
sleep 4
$TOOLS/windows > $out/$mode-$theme.windows
rid=$(awk '/ Root /{print $1}' $out/$mode-$theme.windows | head -1)
cid=$(awk '/ Captions /{print $1}' $out/$mode-$theme.windows | head -1)
pid=$(awk '/ Popout /{print $1}' $out/$mode-$theme.windows | head -1)
screencapture -x -o -l $rid $out/$mode-$theme-root.png
screencapture -x -o -l $cid $out/$mode-$theme-caption.png
screencapture -x -o -l $pid $out/$mode-$theme-popout.png
screencapture -x -R60,60,1400,780 $out/$mode-$theme-region.png
echo "== $mode $theme"
echo -n "root titlebar (300,10): "; $TOOLS/pixel $out/$mode-$theme-root.png 300 10
echo -n "root content  (300,200): "; $TOOLS/pixel $out/$mode-$theme-root.png 300 200
echo -n "popout titlebar (300,10): "; $TOOLS/pixel $out/$mode-$theme-popout.png 300 10
echo -n "popout content (300,100): "; $TOOLS/pixel $out/$mode-$theme-popout.png 300 100
echo -n "caption corner (5,5): "; $TOOLS/pixel $out/$mode-$theme-caption.png 5 5
echo -n "caption box   (210,70): "; $TOOLS/pixel $out/$mode-$theme-caption.png 210 70
kill $AP $BP
