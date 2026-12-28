#!/bin/zsh
# Measures playback in a window in front, and writes down on what.
#
#   native/scripts/watch-macos.sh /folder/with/videos [seconds] [report]
#
# The default is 30 minutes. The videos are only read, and no names go into the
# report. The window has to stay in front: leave the Mac alone until it closes. The
# last lines of the report say whether that worked.
set -eu

watched=${1:?a folder of videos or one video}
seconds=${2:-1800}
report=${3:-$PWD/playback-$(date +%Y%m%d-%H%M%S).txt}
native=${0:A:h:h}

[[ -e $watched ]] || { print -u2 "There is nothing at $watched."; exit 1; }
cargo +1.100.1 build --release --locked --features workloads \
    --manifest-path $native/Cargo.toml

value() { sysctl -n $1 2>/dev/null || print unknown; }
# Changes of files that Git does not know yet are changes as well.
dirty=$(git -C $native status --porcelain -- . | wc -l)
{
    print "commit: $(git -C $native rev-parse HEAD)$((( dirty )) && print ' with changes')"
    print "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    print "model: $(value hw.model), $(value machdep.cpu.brand_string), $(( $(value hw.memsize) >> 30 )) GiB"
    print "system: macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion))"
    print "power: $(pmset -g batt | head -1 | sed "s/.*'\(.*\)'.*/\1/")"
    print "low power mode: $(pmset -g | awk '/lowpowermode/ { print $2 }')"
    print "displays:"
    system_profiler SPDisplaysDataType | grep -E 'Resolution|UI Looks like|Refresh' || true
    print "wanted: $seconds s"
} > $report

print "Measuring for $seconds s. Do not touch the Mac until the window closes."
# Keeps the display on. Otherwise the window would not be drawn.
VISUAL_MANAGER_CACHE=off VISUAL_MANAGER_WATCH=${watched:A} VISUAL_MANAGER_SECONDS=$seconds \
    caffeinate -diu $native/target/release/visual-manager-native >> $report

print "power at the end: $(pmset -g batt | head -1 | sed "s/.*'\(.*\)'.*/\1/")" >> $report
tail -5 $report
print "The report is in $report."
