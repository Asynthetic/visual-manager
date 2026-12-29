#!/bin/bash
# Writes the fixtures next to this script, with ffmpeg 9.1, most of them from those of
# the macOS crate. They are committed, so the tests do not need ffmpeg. All other
# fixtures are read from native/video/tests/fixtures.
set -euo pipefail
cd "$(dirname "$0")"
from=../../../video/tests/fixtures
ff() { ffmpeg -v error -y -fflags +bitexact "$@"; }

# Left and right trade places when it is shown.
ff -display_hflip:v:0 -i $from/h264.mp4 -c copy mirrored.mov
# One part of the index for every keyframe, and nothing in front.
ff -i $from/h264.mp4 -c copy -movflags frag_keyframe+empty_moov fragmented.mp4
# The same with one list of the parts in front, as for streaming.
ff -i $from/h264.mp4 -c copy -movflags frag_keyframe+empty_moov+default_base_moof+global_sidx+skip_trailer listed.mp4
# With sound in every part, which FFmpeg is not told about.
ff -i $from/h264.mp4 -i $from/sound-only.mp4 -c copy -movflags frag_keyframe+empty_moov+default_base_moof+global_sidx listed-sound.mp4
# Needs a key that nobody has. The only one that differs each time, by a random number.
ff -i $from/h264.mp4 -c copy -encryption_scheme cenc-aes-ctr \
  -encryption_key 00112233445566778899aabbccddeeff -encryption_kid 0123456789abcdef0123456789abcdef protected.mp4
# Four quarters in RGB, large enough for the matrix of high definition.
ff -f lavfi -i "color=0xC02020:s=640x360:r=5:d=0.2[a];color=0x20A040:s=640x360:r=5:d=0.2[b];color=0x2040C0:s=640x360:r=5:d=0.2[c];color=0x808080:s=640x360:r=5:d=0.2[d];[a][b]hstack[t];[c][d]hstack[u];[t][u]vstack,format=gbrp" \
  -c:v libx264rgb -qp 0 -threads 1 -flags +bitexact rgb-wide.mp4
# Begins between two keyframes, as a recorder does that joins a running stream.
ff -i $from/h264.mp4 -c:v libvpx-vp9 -b:v 0 -crf 40 -g 12 -keyint_min 12 -flags +bitexact whole.webm
ff -i whole.webm -ss 0.25 -copyinkf -c copy between-keys.webm
rm whole.webm
# Black, so that all frames are looked at, and each may refer to sixteen others.
ff -f lavfi -i "color=black:s=3840x2160:r=30:d=1" -c:v libx264 -preset veryfast -x264-params ref=16:level=60:threads=1:mixed-refs=0:scenecut=0 -pix_fmt yuv420p -flags +bitexact references.mp4
# Black for longer than a tenth of the film, with parts of a second and a keyframe every ten,
# and a list of parts for the picture and one for the sound.
ff -f lavfi -i "color=black:s=64x64:r=10:d=12[a];color=0x20a040:s=64x32:r=10:d=85[t];color=0xc02020:s=64x32:r=10:d=85[u];[t][u]vstack[b];[a][b]concat" \
  -f lavfi -i anullsrc=r=8000:cl=mono -t 97 -c:v libx264 -preset veryslow -bf 0 -g 100 -keyint_min 100 -sc_threshold 0 \
  -pix_fmt yuv420p -c:a aac -b:a 8k -frag_duration 1000000 -movflags empty_moov+default_base_moof+global_sidx \
  -flags +bitexact two-lists-black.mp4
# One keyframe, and then a stripe of each frame that needs no other, so that the picture is
# whole again after a second. The last of these rounds is not finished.
ff -f lavfi -i "testsrc2=s=160x96:r=24:d=2.5" -c:v libx264 -preset veryslow -x264-params intra-refresh=1:keyint=24 -crf 45 \
  -pix_fmt yuv420p -flags +bitexact refreshed.mp4
ff -i refreshed.mp4 -c copy refreshed.mkv
# Only the first frame of the film is whole.
ff -f lavfi -i "testsrc2=s=128x64:r=30:d=4" -c:v libsvtav1 -preset 12 -crf 60 -g 1000 -svtav1-params "lp=1:scd=0" \
  -pix_fmt yuv420p -flags +bitexact one-key-av1.mp4
# What x265 says about itself has to stay behind the headers: FFmpeg reads on into it if one of
# them is damaged.
ff -f lavfi -i "testsrc2=s=128x64:r=25:d=1" -c:v libx265 -x265-params "keyint=30:wpp=1:log-level=none" -crf 45 \
  -pix_fmt yuv420p -tag:v hvc1 -flags +bitexact header-hevc.mp4
ls -l
