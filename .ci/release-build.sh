#!/usr/bin/env bash
# Build the files of a ctrm release (run by `cidr release build`; tests ran on the commit):
#   ctrm-v<version>-linux-x86_64.tar.gz    ctrm (dynamic glibc), ctrmd (static musl), ctrm-plugin-host (static musl) + docs/licenses
#   ctrmd-v<version>-linux-x86_64.tar.gz   ctrmd (static musl) + docs/licenses
# ctrm is built inside .ci/gtk-shell.nix (GTK4, libadwaita, Pango, Cairo, GLib, protobuf) and patched after the smoke test
# to use /lib64/ld-linux-x86-64.so.2 with no RPATH/RUNPATH. ctrmd and ctrm-plugin-host are built static for musl using rust-lld.
# The version and output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
case "$CIDR_RELEASE_DIR" in
  /*) ;;
  *) CIDR_RELEASE_DIR="$PWD/$CIDR_RELEASE_DIR" ;;
esac
export CIDR_RELEASE_DIR
gnu_target=x86_64-unknown-linux-gnu
musl_target=x86_64-unknown-linux-musl

if [ -z "${CTRM_RELEASE_WORK:-}" ]; then
  # First pass: take a clean copy of the commit and run this script again inside .ci/gtk-shell.nix.
  root=$(git rev-parse --show-toplevel)
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  git -C "$root" archive HEAD | tar -x -C "$work"
  export CTRM_RELEASE_ROOT="$root" CTRM_RELEASE_WORK="$work"
  cd "$work"
  nix-shell "$root/.ci/gtk-shell.nix" --run "bash \"$root/.ci/release-build.sh\""
  exit 0
fi

# Second pass, inside .ci/gtk-shell.nix, in the archived copy of HEAD.
root=$CTRM_RELEASE_ROOT
work=$CTRM_RELEASE_WORK
cd "$work"
export CARGO_TARGET_DIR="$work/target"
# No compiler cache, wrapper, or incremental state may affect the release bytes.
export RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_BUILD_RUSTC_WRAPPER='' CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=''
export CARGO_INCREMENTAL=0
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS

grep -q "^version = \"$CIDR_RELEASE_VERSION\"$" "$work/Cargo.toml" || {
  echo "Cargo.toml does not say version $CIDR_RELEASE_VERSION" >&2
  exit 1
}

# Fetch locked sources before building the remap list so registry/git directories exist.
cargo fetch --locked --target "$gnu_target"
cargo fetch --locked --target "$musl_target"

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
# Map every local path prefix (raw and canonicalized) to a neutral one (least specific first so more specific flags win).
remap=()
cflags=()
add_remap() {
  local raw="${1%/}" dest="$2" canon=""
  [ -z "$raw" ] || [ "$raw" = "/" ] && return 0
  remap+=(--remap-path-prefix="$raw=$dest")
  if canon=$(readlink -f -- "$raw" 2>/dev/null); then
    canon="${canon%/}"
    if [ -n "$canon" ] && [ "$canon" != "/" ] && [ "$canon" != "$raw" ]; then
      remap+=(--remap-path-prefix="$canon=$dest")
    fi
  fi
}
add_cflag() {
  local raw="${1%/}" dest="$2" canon=""
  [ -z "$raw" ] || [ "$raw" = "/" ] && return 0
  cflags+=("-ffile-prefix-map=$raw=$dest")
  if canon=$(readlink -f -- "$raw" 2>/dev/null); then
    canon="${canon%/}"
    if [ -n "$canon" ] && [ "$canon" != "/" ] && [ "$canon" != "$raw" ]; then
      cflags+=("-ffile-prefix-map=$canon=$dest")
    fi
  fi
}
[ -n "${HOME:-}" ] && add_remap "$HOME" /home
[ -n "$rustup_home" ] && add_remap "$rustup_home" /rustup
add_remap "$cargo_home" /cargo
add_remap "$sysroot" /rustc
add_remap "$root" /src
add_remap "$work" /src
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && add_remap "$src" /cargo
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C strip=symbols ${remap[*]}"
[ -n "${HOME:-}" ] && add_cflag "$HOME" /home
add_cflag "$cargo_home" /cargo
add_cflag "$root" /src
add_cflag "$work" /src
export CFLAGS_x86_64_unknown_linux_gnu="${cflags[*]}"

export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"

rustc -vV >&2
cargo build --locked --release --target "$gnu_target" \
  --package ctrm
cargo build --locked --release --target "$musl_target" \
  --package ctrm-headless \
  --package ctrm-plugin-host
gnu_built="$CARGO_TARGET_DIR/$gnu_target/release"
musl_built="$CARGO_TARGET_DIR/$musl_target/release"

# Smoke-test every binary in a clean environment before patching ctrm or packing.
[ "$(env -i LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}" "$gnu_built/ctrm" --version)" = "ctrm $CIDR_RELEASE_VERSION" ] || {
  echo "ctrm --version does not name $CIDR_RELEASE_VERSION" >&2
  exit 1
}
[ "$(env -i "$musl_built/ctrmd" --version)" = "ctrmd $CIDR_RELEASE_VERSION" ] || {
  echo "ctrmd --version does not name $CIDR_RELEASE_VERSION" >&2
  exit 1
}
env -i "$musl_built/ctrmd" --help >/dev/null || {
  echo "ctrmd --help failed" >&2
  exit 1
}
env -i "$musl_built/ctrm-plugin-host" --help >/dev/null || {
  echo "ctrm-plugin-host does not start" >&2
  exit 1
}

# Repoint ctrm from the Nix store dynamic linker to the standard Linux loader and drop RPATH/RUNPATH.
patchelf --set-interpreter /lib64/ld-linux-x86-64.so.2 --remove-rpath "$gnu_built/ctrm"

check_prefixes=()
add_check_prefix() {
  local raw="${1%/}" canon=""
  [ -z "$raw" ] || [ "$raw" = "/" ] && return 0
  check_prefixes+=("$raw")
  if canon=$(readlink -f -- "$raw" 2>/dev/null); then
    canon="${canon%/}"
    if [ -n "$canon" ] && [ "$canon" != "/" ] && [ "$canon" != "$raw" ]; then
      check_prefixes+=("$canon")
    fi
  fi
}
for prefix in "$work" "$root" "$cargo_home" "$sysroot" "$rustup_home" "${HOME:-}"; do
  add_check_prefix "$prefix"
done

check_no_build_paths() {
  local bin_path="$1" label="$2" prefix
  for prefix in "${check_prefixes[@]}"; do
    if grep -a -q -F "$prefix" "$bin_path"; then
      echo "a build path ($prefix) is left in $label" >&2
      exit 1
    fi
  done
}

check_no_build_paths "$gnu_built/ctrm" ctrm
gnu_ph=$(readelf -lW "$gnu_built/ctrm")
gnu_dyn=$(readelf -dW "$gnu_built/ctrm")
printf '%s\n' "$gnu_ph" | grep -q 'Requesting program interpreter: /lib64/ld-linux-x86-64.so.2\]' || {
  echo "ctrm does not use /lib64/ld-linux-x86-64.so.2" >&2
  exit 1
}
printf '%s\n' "$gnu_dyn" | grep -q '(NEEDED).*libc\.so\.6' || {
  echo "ctrm is not a glibc build" >&2
  exit 1
}
if printf '%s\n' "$gnu_dyn" | grep -qE '\((RPATH|RUNPATH)\)'; then
  echo "ctrm still has RPATH or RUNPATH" >&2
  exit 1
fi

for bin in ctrmd ctrm-plugin-host; do
  check_no_build_paths "$musl_built/$bin" "$bin"
  musl_ph=$(readelf -lW "$musl_built/$bin")
  musl_dyn=$(readelf -dW "$musl_built/$bin")
  if printf '%s\n' "$musl_ph" | grep -q '^[[:space:]]*INTERP[[:space:]]'; then
    echo "$bin has an ELF interpreter; expected static" >&2
    exit 1
  fi
  if printf '%s\n' "$musl_dyn" | grep -q '(NEEDED)'; then
    echo "$bin has NEEDED entries; expected static" >&2
    exit 1
  fi
  if printf '%s\n' "$musl_dyn" | grep -qE '\((RPATH|RUNPATH)\)'; then
    echo "$bin has RPATH or RUNPATH; expected static" >&2
    exit 1
  fi
done

copy_docs_and_licenses() {
  local dest="$1"
  install -m 0644 "$work/README.md" "$work/LICENSE" "$work/THIRD_PARTY_LICENSES.md" "$dest/"
  install -d -m 0755 "$dest/LICENSES"
  install -m 0644 "$work/LICENSES/"* "$dest/LICENSES/"
}

stage="$work/stage"
client_bundle="ctrm-v${CIDR_RELEASE_VERSION}-linux-x86_64"
daemon_bundle="ctrmd-v${CIDR_RELEASE_VERSION}-linux-x86_64"
install -d -m 0755 "$stage/$client_bundle" "$stage/$daemon_bundle"

install -m 0755 "$gnu_built/ctrm" "$stage/$client_bundle/ctrm"
install -m 0755 "$musl_built/ctrmd" "$stage/$client_bundle/ctrmd"
install -m 0755 "$musl_built/ctrm-plugin-host" "$stage/$client_bundle/ctrm-plugin-host"
copy_docs_and_licenses "$stage/$client_bundle"

install -m 0755 "$musl_built/ctrmd" "$stage/$daemon_bundle/ctrmd"
copy_docs_and_licenses "$stage/$daemon_bundle"

mkdir -p "$CIDR_RELEASE_DIR"
for bundle in "$client_bundle" "$daemon_bundle"; do
  tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - -C "$stage" "$bundle" \
    | gzip -n > "$CIDR_RELEASE_DIR/$bundle.tar.gz"
done

bash "$work/scripts/verify_release_package.sh" client-tar "$CIDR_RELEASE_DIR/$client_bundle.tar.gz" "$client_bundle"
bash "$work/scripts/verify_release_package.sh" daemon-tar "$CIDR_RELEASE_DIR/$daemon_bundle.tar.gz" "$daemon_bundle"

# Fail if any ELF file in either archive mentions /nix/store in its interpreter or RUNPATH/RPATH/dynamic section.
check_archive_no_nix_store() {
  local archive="$1" bundle="$2"
  local unpack="$work/check-$bundle"
  rm -rf "$unpack"
  mkdir -p "$unpack"
  tar -xzf "$archive" -C "$unpack"
  while IFS= read -r -d '' file; do
    if readelf -h "$file" >/dev/null 2>&1; then
      local ph dyn
      ph=$(readelf -lW "$file")
      dyn=$(readelf -dW "$file")
      if printf '%s\n' "$ph" | grep -q '/nix/store'; then
        echo "$bundle: $(basename "$file") has /nix/store in program headers/interpreter" >&2
        exit 1
      fi
      if printf '%s\n' "$dyn" | grep -q '/nix/store'; then
        echo "$bundle: $(basename "$file") has /nix/store in dynamic section/RUNPATH" >&2
        exit 1
      fi
    fi
  done < <(find "$unpack" -type f -print0)
}

check_archive_no_nix_store "$CIDR_RELEASE_DIR/$client_bundle.tar.gz" "$client_bundle"
check_archive_no_nix_store "$CIDR_RELEASE_DIR/$daemon_bundle.tar.gz" "$daemon_bundle"
