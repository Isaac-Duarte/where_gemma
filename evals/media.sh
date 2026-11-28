#!/usr/bin/env bash
# Media retrieval eval. Builds a scratch corpus from KDE wallpapers (system files, not copied
# into the repo), ffmpeg-generated tones/noise/test video, espeak-ng speech and two chart PDFs,
# plus search-by-example files that are edited copies of corpus items, then runs
# `where-gemma eval` on it with evals/media/queries.tsv.
# Usage: evals/media.sh [path/to/where-gemma]   (needs ffmpeg, magick, espeak-ng)
set -euo pipefail
bin=$(realpath "${1:-target/release/where-gemma}")
here=$(dirname "$(realpath "$0")")
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
mkdir -p "$dir/corpus" "$dir/examples" "$dir/cache"
cp "$here/media/queries.tsv" "$dir/"
c=$dir/corpus ex=$dir/examples w=/usr/share/wallpapers
ff() { ffmpeg -v error -y "$@"; }

i=1
for name in ColorfulCups Autumn Kite BytheWater FlyingKonqui Path; do
  src=$(ls "$w/$name/contents/screenshot."*)
  cp "$src" "$c/photo$i.${src##*.}"
  i=$((i + 1))
done
# Search-by-example inputs: cropped, mirrored or recolored, so they aren't the same file.
ff -i "$c/photo3.jpg" -vf "crop=iw*0.6:ih*0.6:iw*0.4:0,hflip" "$ex/kite.jpg"
ff -i "$c/photo6.jpg" -vf "crop=iw*0.5:ih:0:0,eq=brightness=0.06" "$ex/forest.jpg"
ff -i "$c/photo1.jpg" -vf "crop=iw*0.5:ih*0.5:iw*0.25:ih*0.25" "$ex/cups.jpg"

# Text-free charts, so only the rendered page can find them.
magick -size 800x600 xc:white -stroke black -strokewidth 3 -draw "line 80,540 760,540" \
  -draw "line 80,540 80,60" -stroke none -fill steelblue \
  -draw "rectangle 120,380 220,540" -draw "rectangle 260,200 360,540" \
  -draw "rectangle 400,300 500,540" -draw "rectangle 540,120 640,540" "$c/chart1.pdf"
magick -size 800x600 xc:white -fill tomato -draw "path 'M 400,300 L 400,80 A 220,220 0 0,1 590,410 Z'" \
  -fill gold -draw "path 'M 400,300 L 590,410 A 220,220 0 0,1 210,410 Z'" \
  -fill seagreen -draw "path 'M 400,300 L 210,410 A 220,220 0 0,1 400,80 Z'" "$c/chart2.pdf"

ff -f lavfi -i "sine=frequency=1000:duration=8" "$c/clip1.wav"
ff -f lavfi -i "anoisesrc=color=white:duration=8:amplitude=0.5" "$c/clip2.wav"
espeak-ng -w "$c/clip3.wav" "Good morning. Here is the weather forecast for today. Expect heavy rain in the afternoon, with temperatures around twelve degrees and strong winds from the north."
ff -f lavfi -i "sine=frequency=1000:duration=3" -af volume=0.5 "$ex/beep.wav"

ff -f lavfi -i "smptehdbars=size=1280x720:rate=25:duration=20" -g 25 -pix_fmt yuv420p "$c/movie1.mp4"
# Shorter than the keyframe interval used by the indexer: it must still get a frame.
ff -f lavfi -i "mandelbrot=size=1280x720:rate=25" -t 3 -g 25 -pix_fmt yuv420p "$c/movie2.mp4"

XDG_CACHE_HOME=$dir/cache "$bin" eval "$dir"
