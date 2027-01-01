#!/bin/sh
# Installs or updates hterm from its GitHub releases:
#   curl -fsSL https://raw.githubusercontent.com/Rishang/hterm/main/install.sh | sh
#
# HTERM_VERSION      release tag to install, such as 4.3 (default: the latest)
# HTERM_INSTALL_DIR  where to put it (default: ~/.local/bin, or /usr/local/bin as root)
set -eu

fail() {
  echo "hterm install: $*" >&2
  exit 1
}

# In a function, so that a script cut off while downloading runs nothing.
main() {
  source_url=https://github.com/Rishang/hterm#from-source
  case "$(uname -s) $(uname -m)" in
    "Linux x86_64" | "Linux amd64") target=x86_64-unknown-linux-gnu ;;
    "Linux aarch64" | "Linux arm64") target=aarch64-unknown-linux-gnu ;;
    Darwin*)
      # Asks the hardware: uname says x86_64 in a terminal running under Rosetta.
      [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] ||
        fail "on macOS, only Apple Silicon is supported. Build from source: $source_url"
      target=aarch64-apple-darwin
      ;;
    MINGW* | MSYS* | CYGWIN*)
      fail "on Windows, run this in PowerShell: irm https://raw.githubusercontent.com/Rishang/hterm/main/install.ps1 | iex"
      ;;
    *) fail "no binary for $(uname -s) $(uname -m). Build from source: $source_url" ;;
  esac

  version=${HTERM_VERSION:-latest}
  if [ "$version" = latest ]; then path=latest/download; else path=download/$version; fi
  url=https://github.com/Rishang/hterm/releases/$path/hterm-$target

  if [ "$(id -u)" = 0 ]; then default_dir=/usr/local/bin; else default_dir=${HOME:?}/.local/bin; fi
  dir=${HTERM_INSTALL_DIR:-$default_dir}
  mkdir -p "$dir" && [ -w "$dir" ] || fail "can't write to $dir. Set HTERM_INSTALL_DIR to another folder."

  # Next to its destination, so that the final move replaces a running hterm safely.
  tmp=$(mktemp "$dir/.hterm.XXXXXX")
  trap 'rm -f "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM

  echo "Downloading $url"
  if command -v curl >/dev/null; then
    curl -fsSL --retry 2 -o "$tmp" "$url" || fail "download failed"
  elif command -v wget >/dev/null; then
    wget -qO "$tmp" "$url" || fail "download failed"
  else
    fail "curl or wget is needed"
  fi

  chmod 755 "$tmp"
  installed=$("$tmp" --version) || fail "the downloaded binary doesn't run here (on Linux it needs glibc, so not Alpine). Nothing was changed."
  mv -f "$tmp" "$dir/hterm"
  echo "Installed $installed to $dir/hterm"

  case ":$PATH:" in
    *":$dir:"*) ;;
    *) echo "$dir is not in your PATH. Add it with: export PATH=\"$dir:\$PATH\"" ;;
  esac
}

main
