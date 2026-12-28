#!/usr/bin/env bash
# Fuzzes the Matroska reader, guided by coverage: run.sh [seconds] [processes]
#
# Needs clang with its libFuzzer runtime, but neither a nightly compiler nor
# cargo-fuzz. Inputs that fail are kept in target/crashes. To repeat one:
# target/fuzz target/crashes/<file>
set -euo pipefail
cd "$(dirname "$0")"
seconds=${1:-60} processes=${2:-4}

runtime=$(clang --print-file-name=libclang_rt.fuzzer.a)
[ -f "$runtime" ] || runtime=$(clang --target=x86_64-pc-linux-gnu --print-runtime-dir)/libclang_rt.fuzzer.a
[ -f "$runtime" ] || { echo "clang has no libFuzzer runtime" >&2; exit 1; }

coverage="-Cpasses=sancov-module -Ccodegen-units=1"
for option in level=4 inline-8bit-counters pc-table trace-compares; do
    coverage+=" -Cllvm-args=-sanitizer-coverage-$option"
done
# With a target, the flags do not reach build scripts.
RUSTFLAGS=$coverage cargo build --release --locked --target x86_64-unknown-linux-gnu
clang -o target/fuzz -Wl,--whole-archive \
    target/x86_64-unknown-linux-gnu/release/libvisual_manager_matroska_fuzz.a \
    -Wl,--no-whole-archive "$runtime" -lstdc++ -lm -lpthread -ldl

mkdir -p target/corpus target/crashes
for file in ../../video/tests/fixtures/*.mkv; do
    { cat "$file"; head -c 8 /dev/zero; } >"target/corpus/$(basename "$file")"
done
running=()
for seed in $(seq "$processes"); do
    target/fuzz -seed="$seed" -max_total_time="$seconds" -reload=5 -timeout=5 \
        -max_len=65536 -artifact_prefix=target/crashes/ target/corpus \
        >"target/$seed.log" 2>&1 &
    running+=($!)
done
failed=0
for process in "${running[@]}"; do wait "$process" || failed=1; done
tail -qn 1 target/[0-9]*.log
exit "$failed"
