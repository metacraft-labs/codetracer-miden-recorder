#!/usr/bin/env bash
# Regression test for `verify-cli-convention-no-silent-skip.sh`: the CLI
# verifier must run the recorder that Cargo actually built, wherever Cargo's
# target directory is, and must still fail when the build fails.
#
# Some CI hosts export `CARGO_TARGET_DIR` outside the checkout. A verifier that
# looks for `<checkout>/target/debug/codetracer-miden-recorder` then reports the
# binary missing there, and on a developer machine it can run a stale binary
# left in `target/debug/` instead of the one just built.
#
# The verifier is exercised on a copy of the working tree (sources only, no
# `target/`), with `CARGO_TARGET_DIR` pointing outside that copy:
#
#   1. it passes, and creates no `target/` directory in the copy;
#   2. it passes with a failing decoy at `target/debug/codetracer-miden-recorder`
#      in the copy, so it cannot be running a stale binary from there;
#   3. it fails when the recorder does not compile.
#
# The target directory is the caller's `CARGO_TARGET_DIR` when set, and
# otherwise this checkout's `target/`, so dependencies already built are reused.
#
#   bash tests/verify-cli-convention-honours-cargo-target-dir.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
VERIFIER="tests/verify-cli-convention-no-silent-skip.sh"
BIN_NAME="codetracer-miden-recorder"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
mkdir -p "${CARGO_TARGET_DIR}"

# The copy sits beside this checkout because Cargo.toml reaches its sibling
# repositories through `../` path dependencies.
COPY="$(mktemp -d "$(dirname "${REPO_ROOT}")/.$(basename "${REPO_ROOT}")-target-dir-test.XXXXXX")"
LOG="$(mktemp)"
trap 'rm -rf "${COPY}" "${LOG}"' EXIT

tar -C "${REPO_ROOT}" \
  --exclude=./target --exclude=./.git --exclude=./.repro --exclude=./.direnv \
  --exclude=./result --exclude=./ct-traces \
  -cf - . | tar -C "${COPY}" -xf -

fail() {
  echo "FAIL: $1" >&2
  echo "----- verifier output -----" >&2
  cat "${LOG}" >&2
  echo "---------------------------" >&2
  exit 1
}

# 1. Target directory outside the checkout.
if ! bash "${COPY}/${VERIFIER}" > "${LOG}" 2>&1; then
  fail "verifier failed with CARGO_TARGET_DIR=${CARGO_TARGET_DIR} (outside the checkout)"
fi
if [[ -e "${COPY}/target" ]]; then
  fail "verifier created target/ in the checkout although CARGO_TARGET_DIR=${CARGO_TARGET_DIR}"
fi
echo "ok: verifier passes with CARGO_TARGET_DIR outside the checkout and creates no target/"

# 2. A stale binary at the default location must not be what gets verified.
mkdir -p "${COPY}/target/debug"
cat > "${COPY}/target/debug/${BIN_NAME}" <<'EOF'
#!/usr/bin/env bash
echo "stale decoy binary: the verifier must run the binary Cargo just built" >&2
exit 1
EOF
chmod +x "${COPY}/target/debug/${BIN_NAME}"
if ! bash "${COPY}/${VERIFIER}" > "${LOG}" 2>&1; then
  fail "verifier ran the stale binary at target/debug/${BIN_NAME} instead of the one Cargo built"
fi
rm -rf "${COPY}/target"
echo "ok: verifier ignores a stale binary in target/debug/"

# 3. A recorder that does not build must fail the verifier, not skip it.
printf '\ncompile_error!("deliberate build failure (verify-cli-convention-honours-cargo-target-dir)");\n' \
  >> "${COPY}/src/main.rs"
if bash "${COPY}/${VERIFIER}" > "${LOG}" 2>&1; then
  fail "verifier passed although the recorder does not compile"
fi
echo "ok: verifier fails when the recorder does not build"

echo "verify-cli-convention-honours-cargo-target-dir: all checks passed"
