#!/usr/bin/env bash
# Build every harness binary in release and check the 1 MiB budget (acceptance 3).
#   linux x86_64 (the reference target): cargo zigbuild --target x86_64-unknown-linux-gnu
#   macOS arm64: cargo build --target aarch64-apple-darwin (only on a Mac)
# Prints bytes per binary and target; exits 1 when any binary is over 1,048,576 bytes.
# FEATURES=chatgpt scripts/size.sh  builds with extra cargo features (each binary that declares them).
set -euo pipefail
cd "$(dirname "$0")/.."
LIMIT=1048576
BINS=(minimal-harness-dsh minimal-harness-gemini)
targets=(x86_64-unknown-linux-gnu)
[ "$(uname -s)" = Darwin ] && targets+=(aarch64-apple-darwin)
fail=0
for t in "${targets[@]}"; do
  for b in "${BINS[@]}"; do
    # One build per binary, so features of one package never unify into another's dependencies;
    # FEATURES entries go only to the packages that declare them.
    args=(-p "$b")
    for f in ${FEATURES:+${FEATURES//,/ }}; do
      grep -q "^$f *=" "crates/$b/Cargo.toml" && args+=(--features "$f")
    done
    if [ "$t" = x86_64-unknown-linux-gnu ] && [ "$(uname -s)-$(uname -m)" != Linux-x86_64 ]; then
      cargo zigbuild -q --release --target "$t" "${args[@]}"
    else
      cargo build -q --release --target "$t" "${args[@]}"
    fi
    f=target/$t/release/$b
    n=$(wc -c <"$f" | tr -d ' ')
    status=ok; [ "$n" -gt "$LIMIT" ] && { status=OVER; fail=1; }
    printf '%-26s %-28s %9d bytes  %6.1f KiB  %s\n' "$b" "$t" "$n" "$(echo "$n/1024" | bc -l)" "$status"
  done
done
exit $fail
