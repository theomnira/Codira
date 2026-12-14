#!/usr/bin/env bash
# Installs the optional proof tools, each independently, and says which
# arrived. Nothing here is required: Codira runs and verifies with Z3 alone,
# and a tool that is missing is reported as missing -- it never makes a check
# pass (see `codira check --portfolio` and `codira certify --independent`).
#
#   scripts/install_solvers.sh              # cvc5, Bitwuzla, Carcara
#   scripts/install_solvers.sh cvc5 carcara # only these
#
# Binaries go to $CODIRA_TOOLS (default $HOME/.codira-tools/bin); put that on
# PATH, or point CODIRA_CVC5 / CODIRA_BITWUZLA / CODIRA_CARCARA at them. Versions
# are pinned by the variables below so a run is reproducible; each step is a
# separate function so one failing does not stop the rest, and the script's
# exit status is 0 whenever it ran (read the summary).
set -u

TOOLS="${CODIRA_TOOLS:-$HOME/.codira-tools}"
BIN="$TOOLS/bin"
SRC="$TOOLS/src"
CVC5_VERSION="${CVC5_VERSION:-1.2.1}"
BITWUZLA_REF="${BITWUZLA_REF:-0.8.2}"
CARCARA_REF="${CARCARA_REF:-main}"
mkdir -p "$BIN" "$SRC"

have() { command -v "$1" >/dev/null 2>&1 || [ -x "$BIN/$1" ]; }

install_cvc5() {
  have cvc5 && return 0
  # Distribution package first (Ubuntu 24.04 and Debian ship one) ...
  if command -v apt-get >/dev/null 2>&1; then
    (sudo -n apt-get install -y cvc5 || apt-get install -y cvc5) >/dev/null 2>&1 && have cvc5 && return 0
  fi
  # ... else the upstream static build.
  local zip="cvc5-Linux-x86_64-static.zip"
  curl -fsSL -o "$SRC/$zip" \
    "https://github.com/cvc5/cvc5/releases/download/cvc5-$CVC5_VERSION/$zip" || return 1
  (cd "$SRC" && unzip -qo "$zip" && cp "cvc5-Linux-x86_64-static/bin/cvc5" "$BIN/cvc5") || return 1
}

install_bitwuzla() {
  have bitwuzla && return 0
  command -v meson >/dev/null 2>&1 || pip install --user meson ninja >/dev/null 2>&1 || return 1
  [ -d "$SRC/bitwuzla" ] || git clone --depth 1 --branch "$BITWUZLA_REF" \
    https://github.com/bitwuzla/bitwuzla "$SRC/bitwuzla" || return 1
  (cd "$SRC/bitwuzla" && ./configure.py --prefix "$TOOLS" && cd build && ninja && ninja install) || return 1
}

install_carcara() {
  have carcara && return 0
  command -v cargo >/dev/null 2>&1 || return 1
  cargo install --locked --root "$TOOLS" --git https://github.com/ufmg-smite/carcara \
    --branch "$CARCARA_REF" carcara-cli >/dev/null 2>&1 || \
  cargo install --root "$TOOLS" --git https://github.com/ufmg-smite/carcara \
    --branch "$CARCARA_REF" carcara-cli >/dev/null 2>&1 || return 1
}

want=("$@")
[ ${#want[@]} -eq 0 ] && want=(cvc5 bitwuzla carcara)
for tool in "${want[@]}"; do
  case "$tool" in
    cvc5|bitwuzla|carcara) "install_$tool" ;;
    *) echo "unknown tool: $tool" >&2 ;;
  esac
done

export PATH="$BIN:$PATH"
echo "--- proof tools ---"
for tool in cvc5 bitwuzla carcara; do
  if have "$tool"; then
    echo "$tool: $("$tool" --version 2>&1 | head -1)"
  else
    echo "$tool: NOT INSTALLED (checks that need it will say so and not pass)"
  fi
done
exit 0
