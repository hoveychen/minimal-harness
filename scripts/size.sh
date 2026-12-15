#!/usr/bin/env bash
# Build every harness binary in release and check the 1 MiB budget (acceptance 3).
# minimal-harness-codex has no budget: code mode embeds a JavaScript engine (QuickJS); its size is
# reported, never failed.
#   linux x86_64 (the reference target): cargo zigbuild --target x86_64-unknown-linux-gnu
#   macOS arm64: cargo build --target aarch64-apple-darwin (only on a Mac)
#   Windows x64: cargo xwin build --target x86_64-pc-windows-msvc (when cargo-xwin is installed;
#                it fetches the MSVC CRT and Windows SDK import libraries on first use)
# Prints bytes per binary and target; exits 1 when any binary is over 1,048,576 bytes.
#
# MH_TOOLCHAIN picks the build (default nightly — the budgeted one):
#   nightly  std rebuilt with the binary (-Zbuild-std, so LTO and opt-level z reach it) and
#            panic=immediate-abort (no unwinding or panic-message machinery: a panic aborts at once,
#            without a message). RUSTFLAGS replaces .cargo/config.toml's target rustflags, so
#            Linux binaries are PIE again here (+9 KB instead of +52 KB with the stock std).
#            Needs: rustup toolchain install nightly -c rust-src
#   stable   plain `cargo build --release` (.cargo/config.toml: non-PIE on Linux); over budget
#            since the stdio/mcp modes, kept buildable for CI.
# FEATURES=chatgpt scripts/size.sh  builds with extra cargo features (each binary that declares them).
set -euo pipefail
cd "$(dirname "$0")/.."
LIMIT=1048576
BINS=(minimal-harness-dsh minimal-harness-gemini minimal-harness-agy minimal-harness-codex)
TC=${MH_TOOLCHAIN:-nightly}
targets=(x86_64-unknown-linux-gnu)
[ "$(uname -s)" = Darwin ] && targets+=(aarch64-apple-darwin)
command -v cargo-xwin >/dev/null && targets+=(x86_64-pc-windows-msvc)
case "$TC" in
  nightly)
    export RUSTFLAGS="-Zunstable-options -Cpanic=immediate-abort"
    export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/nightly}
    tc=(+nightly); extra=(-Zbuild-std=std,panic_abort) ;;
  stable) tc=(); extra=() ;;
  *) echo "MH_TOOLCHAIN must be nightly or stable" >&2; exit 2 ;;
esac
out=${CARGO_TARGET_DIR:-target}
fail=0
for t in "${targets[@]}"; do
  for b in "${BINS[@]}"; do
    # One build per binary, so features of one package never unify into another's dependencies;
    # FEATURES entries go only to the packages that declare them.
    args=(-p "$b")
    for f in ${FEATURES:+${FEATURES//,/ }}; do
      grep -q "^$f *=" "crates/$b/Cargo.toml" && args+=(--features "$f")
    done
    exe=
    if [ "$t" = x86_64-pc-windows-msvc ]; then
      exe=.exe
      cargo ${tc[@]+"${tc[@]}"} xwin build -q --release --target "$t" "${args[@]}" ${extra[@]+"${extra[@]}"}
    elif [ "$t" = x86_64-unknown-linux-gnu ] && [ "$(uname -s)-$(uname -m)" != Linux-x86_64 ]; then
      cargo ${tc[@]+"${tc[@]}"} zigbuild -q --release --target "$t" "${args[@]}" ${extra[@]+"${extra[@]}"}
    else
      cargo ${tc[@]+"${tc[@]}"} build -q --release --target "$t" "${args[@]}" ${extra[@]+"${extra[@]}"}
    fi
    f=$out/$t/release/$b$exe
    n=$(wc -c <"$f" | tr -d ' ')
    status=ok
    if [ "$b" = minimal-harness-codex ]; then status="no budget (QuickJS)"
    elif [ "$n" -gt "$LIMIT" ]; then status=OVER; fail=1; fi
    printf '%-26s %-28s %-8s %-10s %9d bytes  %6.1f KiB  %s\n' "$b" "$t" "$TC" "${FEATURES:--}" "$n" "$(echo "$n/1024" | bc -l)" "$status"
  done
done
exit $fail
