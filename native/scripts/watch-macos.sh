#!/bin/zsh
# Measures playback in a window in front, and writes down on what.
#
#   native/scripts/watch-macos.sh /folder/with/videos [seconds] [report]
#
# The default is 30 minutes. The videos are only read, and no names go into the
# report, which is written to native/target unless it is named. The window has to stay
# in front: leave the Mac alone until it closes. The last lines of the report say
# whether that worked.
set -eu -o pipefail

watched=${1:?a folder of videos or one video}
seconds=${2:-1800}
native=${0:A:h:h}
report=${3:-$native/target/playback-$(date +%Y%m%d-%H%M%S).txt}

[[ -e $watched ]] || { print -u2 "There is nothing at $watched."; exit 1; }
[[ $seconds == [1-9]<-> || $seconds == [1-9] ]] || {
    print -u2 "“$seconds” is not a number of whole seconds."
    exit 1
}
[[ ! -e $report ]] || { print -u2 "$report exists already."; exit 1; }
# Cargo may have been told to build for another place or system. The app that is
# started has to be this one.
host=$(rustc +1.100.1 -vV | sed -n 's/^host: //p')
cargo +1.100.1 build --release --locked --features workloads \
    --manifest-path $native/Cargo.toml --target-dir $native/target --target $host

power() { pmset -g batt | sed -n "1s/.*'\(.*\)'.*/\1/p"; }
value() { sysctl -n $1 2>/dev/null || print unknown; }
# Changes of files that Git does not know yet are changes as well.
commit=$(git -C $native rev-parse HEAD)
dirty=$(git -C $native status --porcelain -- .)
{
    print "commit: $commit${dirty:+ with changes}"
    print "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    print "model: $(value hw.model), $(value machdep.cpu.brand_string), $(( $(value hw.memsize) >> 30 )) GiB"
    print "system: macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion))"
    print "power: $(power)"
    print "low power mode: $(pmset -g | awk '/lowpowermode/ { print $2 }')"
    print "displays:"
    system_profiler SPDisplaysDataType | grep -E 'Resolution|UI Looks like|Refresh' || true
    print "wanted: $seconds s"
} > $report

print "Measuring for $seconds s. Do not touch the Mac until the window closes."
# Keeps the display on. Otherwise the window would not be drawn.
VISUAL_MANAGER_CACHE=off VISUAL_MANAGER_WATCH=${watched:A} VISUAL_MANAGER_SECONDS=$seconds \
    caffeinate -diu $native/target/$host/release/visual-manager-native >> $report || true

verdict=$(grep -c "foreground session" $report || true)
{
    print "power at the end: $(power)"
    print "end: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    (( verdict )) || print "NOT a completed foreground session: the app ended early"
} >> $report
tail -9 $report
print "The report is in $report."
