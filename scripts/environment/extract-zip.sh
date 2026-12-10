#!/usr/bin/env bash

# Extract a ZIP archive into an existing directory.
extract_zip() {
  local archive=$1
  local destination=$2

  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*)
      # Use Windows' bsdtar explicitly. Git Bash can put GNU tar first on PATH.
      local windows_dir
      windows_dir="$(cygpath -u "${SystemRoot:-${SYSTEMROOT:-C:/Windows}}")" || return
      archive="$(cygpath -am "$archive")" || return
      destination="$(cygpath -am "$destination")" || return
      "${windows_dir}/System32/tar.exe" -xf "$archive" -C "$destination"
      ;;
    *) unzip -qq "$archive" -d "$destination" ;;
  esac
}
