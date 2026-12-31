#!/usr/bin/env bash
#
# chasm installer
# Usage: curl -fsSL https://raw.githubusercontent.com/raine/chasm/main/install.sh | bash
#
# Installs the latest chasm release: Chasm.app into ~/Applications on Apple
# silicon Macs, or the Linux release into ~/.local/lib/chasm on x86-64 Linux,
# with the CLI linked as ~/.local/bin/chasm. An installed chasm updates itself;
# run on an existing installation, this updates it.
#
# Environment variables: see usage below.
#
# Run it, don't source it: bash install.sh, or curl ... | bash.

set -euo pipefail

# The releases to install from; scripts/test-install-sh points it at a local
# feed.
RELEASES="${CHASM_RELEASES_URL:-https://github.com/raine/chasm/releases}"

if [[ -t 1 ]]; then
  RED='\033[0;31m' GREEN='\033[0;32m' YELLOW='\033[1;33m' BLUE='\033[0;34m' NC='\033[0m'
else
  RED='' GREEN='' YELLOW='' BLUE='' NC=''
fi

log_info() { printf '%b==>%b %s\n' "$BLUE" "$NC" "$1"; }
log_success() { printf '%b==>%b %s\n' "$GREEN" "$NC" "$1"; }
log_warning() { printf '%b==>%b %s\n' "$YELLOW" "$NC" "$1"; }
die() {
  printf '%bError:%b %s\n' "$RED" "$NC" "$1" >&2
  exit 1
}

usage() {
  cat <<'USAGE'
Usage: curl -fsSL https://raw.githubusercontent.com/raine/chasm/main/install.sh | bash

Installs the latest chasm release: Chasm.app into ~/Applications on Apple
silicon Macs, or the Linux release into ~/.local/lib/chasm on x86-64 Linux,
with the CLI linked as ~/.local/bin/chasm. On an existing installation it
updates chasm instead.

Environment variables:
  CHASM_VERSION       Install this version (0.1.0) rather than the latest
  CHASM_HEADLESS      Set to 1 on Linux to install only the headless server
                      binaries and systemd user service (no desktop app);
                      required on arm64, which has no desktop app
  CHASM_CHANNEL       Channel name on Linux (default stable)
  CHASM_INSTALL_DIR   The directory holding Chasm.app on macOS (default
                     ~/Applications), the parent of chasm/ on Linux (default
                     ~/.local/lib)
  CHASM_BIN_DIR       Where the chasm CLI is linked (default ~/.local/bin)
USAGE
}

# Prints the release platform name, or explains why there is none.
detect_platform() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin)
      # A shell under Rosetta reports x86_64 on Apple silicon.
      if [[ "$arch" == arm64 ]] || [[ "$(sysctl -n hw.optional.arm64 2>/dev/null)" == 1 ]]; then
        echo macos-aarch64
        return
      fi
      die "chasm runs on Apple silicon Macs only; this Mac is $arch."
      ;;
    Linux)
      case "$arch" in
        x86_64 | amd64)
          echo linux-x86_64
          return
          ;;
        aarch64 | arm64)
          [[ "${CHASM_HEADLESS:-0}" == 1 ]] ||
            die "chasm's desktop app for Linux is for x86-64 only. Set CHASM_HEADLESS=1 to install only the server on this $arch machine."
          echo linux-aarch64
          return
          ;;
      esac
      die "chasm's Linux release is for x86-64 and arm64 only; this machine is $arch."
      ;;
  esac
  die "chasm supports macOS (Apple silicon) and Linux (x86-64), not $os."
}

download() {
  curl -fsSL --retry 3 --retry-connrefused --connect-timeout 10 -o "$2" "$1" ||
    die "cannot download $1"
}

# Downloads the platform's archive into the current directory and checks it
# against its .sha256.
fetch() {
  local archive=$1 url
  if [[ -n "$version" ]]; then
    url="$RELEASES/download/v$version"
  else
    url="$RELEASES/latest/download"
  fi
  log_info "Downloading $archive ${version:+(v$version)}"
  download "$url/$archive" "$archive"
  download "$url/$archive.sha256" "$archive.sha256"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "$archive.sha256" >/dev/null
  else
    shasum -a 256 -c "$archive.sha256" >/dev/null
  fi || die "the checksum of $archive doesn't match; try again"
  log_success "Checksum verified"
}

# Links the CLI as $bin_dir/chasm, replacing an earlier link but not a file.
link_cli() {
  local target=$1 link="$bin_dir/chasm"
  mkdir -p "$bin_dir"
  if [[ -e "$link" || -L "$link" ]] && [[ ! -L "$link" ]]; then
    log_warning "$link exists and isn't a link; leaving it"
    return
  fi
  ln -sfn "$target" "$link"
}

path_hint() {
  local found
  found="$(command -v chasm 2>/dev/null || true)"
  if [[ ":$PATH:" != *":$bin_dir:"* ]]; then
    log_warning "$bin_dir isn't on your PATH. Add it to your shell profile:"
    echo "  export PATH=\"$bin_dir:\$PATH\""
  elif [[ -n "$found" && "$found" != "$bin_dir/chasm" ]]; then
    log_warning "chasm on your PATH is $found, not $bin_dir/chasm"
  fi
}

install_macos() {
  local dir="${CHASM_INSTALL_DIR:-$HOME/Applications}"
  local app="$dir/Chasm.app" cli
  cli="$app/Contents/MacOS/chasm"
  if [[ -e "$app" ]]; then
    # chasm update swaps the bundle in place and restarts chasmd into it.
    [[ -x "$cli" ]] || die "$app exists but has no chasm CLI; move it away and rerun"
    local current
    current="$("$cli" --version | awk '{ print $2 }')"
    if [[ -n "$version" ]]; then
      [[ "$current" == "$version" ]] ||
        die "chasm $current is installed at $app; remove it to install $version, or run chasm update"
      log_success "chasm $version is already installed at $app"
    else
      log_info "chasm $current is installed at $app; updating it"
      "$cli" update --yes </dev/null
    fi
  else
    local archive=chasm-macos-aarch64.tar.gz
    fetch "$archive"
    mkdir -p "$dir"
    local stage
    stage="$(mktemp -d "$dir/.chasm-install.XXXXXX")"
    stage_dirs+=("$stage")
    # chasm-file-picker's signature lives in extended attributes, which
    # bsdtar restores only when asked.
    /usr/bin/tar --xattrs -xzf "$archive" -C "$stage"
    codesign --verify --deep --strict "$stage/Chasm.app" 2>/dev/null ||
      die "the downloaded Chasm.app's code signature doesn't verify"
    mv "$stage/Chasm.app" "$app"
    log_success "Installed $app"
  fi
  link_cli "$cli"
  echo
  log_success "chasm $("$cli" --version | awk '{ print $2 }') is installed. Open it with:"
  echo "  open \"$app\""
  echo "Tutorial: https://chasm.build/tutorial/"
  path_hint
}

install_linux() {
  local dest="${CHASM_INSTALL_DIR:-$HOME/.local/lib}" archive=$1
  local headless="${CHASM_HEADLESS:-0}"
  local channel="${CHASM_CHANNEL:-stable}"
  if [[ "$channel" != "stable" && ! "$channel" =~ ^[a-z0-9][a-z0-9_-]*$ ]]; then
    die "CHASM_CHANNEL isn't a valid channel name: $channel"
  fi
  fetch "$archive"
  tar -xzf "$archive"
  (cd chasm-linux && sha256sum -c --quiet SHA256SUMS) ||
    die "the archive's files don't match its SHA256SUMS"
  local dir_name="chasm"
  [[ "$channel" != "stable" ]] && dir_name="chasm-$channel"
  local cli="$dest/$dir_name/chasm"
  local upgrade=false
  [[ -x "$cli" ]] && upgrade=true
  local install_args=(--dest "$dest" --bin-dir "$bin_dir")
  [[ "$headless" == "1" ]] && install_args=(--headless "${install_args[@]}")
  [[ "$channel" != "stable" ]] && install_args+=(--channel "$channel")
  # The archive's installer replaces an existing installation in one step.
  chasm-linux/install "${install_args[@]}" </dev/null >/dev/null
  # As chasm update does: a running chasmd moves to the new build, and its
  # agents and terminals keep running.
  if $upgrade; then
    "$cli" ctl upgrade </dev/null >/dev/null || log_warning "chasmd still runs the previous build; run chasm ctl restart"
  fi
  echo
  if [[ "$headless" == "1" ]]; then
    log_success "chasm $("$cli" --version | awk '{ print $2 }') (headless) is installed in $dest/$dir_name."
  else
    log_success "chasm $("$cli" --version | awk '{ print $2 }') is installed in $dest/$dir_name. Open chasm from your applications menu, or run:"
    echo "  $dest/$dir_name/chasm-app"
    echo "Tutorial: https://chasm.build/tutorial/"
  fi
  path_hint
}

main() {
  case "${1:-}" in
    -h | --help)
      usage
      exit 0
      ;;
    "") ;;
    *) die "unknown argument $1 (see --help)" ;;
  esac
  command -v curl >/dev/null 2>&1 || die "curl is required"
  version="${CHASM_VERSION:-}"
  version="${version#v}"
  if [[ -n "$version" && ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    die "CHASM_VERSION isn't a version like 0.1.0: $version"
  fi
  bin_dir="${CHASM_BIN_DIR:-$HOME/.local/bin}"
  local platform
  platform="$(detect_platform)"
  log_info "Installing chasm for $platform"

  work="$(mktemp -d)"
  stage_dirs=()
  trap 'rm -rf "$work" ${stage_dirs[@]+"${stage_dirs[@]}"}' EXIT
  cd "$work"
  case "$platform" in
    macos-aarch64) install_macos ;;
    linux-x86_64) install_linux chasm-linux-x86_64.tar.gz ;;
    linux-aarch64) install_linux chasm-linux-aarch64-headless.tar.gz ;;
  esac
}

version=""
bin_dir=""
work=""
stage_dirs=()
main "$@"
