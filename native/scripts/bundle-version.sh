# Cargo is the source of the full version. macOS also needs its numeric part.
macos_short_version() {
  local pattern='^((0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*))(-alpha\.[1-9][0-9]*)?$'
  [[ "$1" =~ $pattern ]] || return 1
  printf '%s\n' "${BASH_REMATCH[1]}"
}
