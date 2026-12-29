# shellcheck shell=bash
# Builds the Khronos Vulkan loader 1.4.350 and puts it first on LD_LIBRARY_PATH. Sourced with
# `. packaging/linux/vulkan-loader.sh` before the tests.
#
# Loaders before 1.4.350 read their list of devices while another thread creates or drops one,
# which can end a test program that draws on several threads with a segmentation fault
# (https://github.com/KhronosGroup/Vulkan-Loader/issues/2018). Ubuntu 24.04 ships 1.3.275 and
# Ubuntu 26.04 ships 1.4.341. The drivers are still the system's. Each source archive is a fixed
# commit and is checked against its SHA-256.
#
# Needs cmake 3.22.1 or later, make, a C and a C++ compiler, pkg-config, curl, flock, sha256sum,
# tar with gzip, and the X11, XCB, XRandR and Wayland development packages. The loader goes to
# $CARGO_TARGET_DIR/vulkan-loader (default: target/vulkan-loader).

# Downloads the archive of a KhronosGroup repository at a commit, checks it and unpacks it.
vulkan_loader_source() {
  local repo="$1" commit="$2" sha256="$3" dest="$4"
  local url="https://github.com/KhronosGroup/$repo/archive/$commit.tar.gz"
  mkdir -p "$dest" || return 1
  curl --proto '=https' --tlsv1.2 --retry 5 --location --silent --show-error --fail \
    -o "$dest.tar.gz" "$url" || return 1
  if ! echo "$sha256  $dest.tar.gz" | sha256sum --check --quiet; then
    echo "error: $url does not match SHA-256 $sha256" >&2
    return 1
  fi
  tar -xzf "$dest.tar.gz" -C "$dest" --strip-components=1 || return 1
}

# Builds the loader into $1. Each step returns on failure: a caller that sources this file in a
# condition runs it without errexit.
vulkan_loader_build() {
  local dir="$1" work="$1.build"
  # Both commits are the tag vulkan-sdk-1.4.350.1 of their repository.
  local loader_commit=a9e72c66d5cb79911eb9a9063bf4016dd0a3a123
  local loader_sha256=f34c32187cb865ec7b2d48e860b7837449854bec26f6f5fca2c6fa417da301ce
  local headers_commit=8864cdc896bbc2a9b6eb36b3218fc9ef57908d77
  local headers_sha256=35824117f649befc664a12622bc801eddbba036ac03d906db400ee1c1e7903e9

  echo "==> Building the Vulkan loader in $dir"
  rm -rf "$dir" "$work" || return 1
  vulkan_loader_source Vulkan-Headers "$headers_commit" "$headers_sha256" "$work/headers" || return 1
  vulkan_loader_source Vulkan-Loader "$loader_commit" "$loader_sha256" "$work/loader" || return 1
  if ! {
    cmake -S "$work/headers" -B "$work/headers-build" -DCMAKE_INSTALL_PREFIX="$work/headers-install" \
      -DVULKAN_HEADERS_ENABLE_TESTS=OFF &&
      cmake --install "$work/headers-build" &&
      cmake -S "$work/loader" -B "$work/loader-build" -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX="$work/install" -DCMAKE_INSTALL_LIBDIR=lib \
        -DCMAKE_PREFIX_PATH="$work/headers-install" &&
      cmake --build "$work/loader-build" --parallel "$(nproc)" &&
      cmake --install "$work/loader-build"
  } >"$work/log" 2>&1; then
    cat "$work/log" >&2
    echo "error: the Vulkan loader did not build" >&2
    return 1
  fi
  # Moved into place last, so its presence means the loader is complete.
  mv "$work/install" "$dir" || return 1
  rm -rf "$work" || return 1
}

vulkan_loader() {
  local root
  root="$(CDPATH='' cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)" || return 1
  local parent="${CARGO_TARGET_DIR:-$root/target}/vulkan-loader"
  # Test programs run in their own package directories, so the path must be absolute. A relative
  # CARGO_TARGET_DIR is relative to the current directory, as cargo reads it.
  if [[ "$parent" != /* ]]; then parent="$PWD/$parent"; fi
  local dir="$parent/1.4.350"

  mkdir -p "$parent" || return 1
  # Shells that share a target directory build one at a time, and the later ones find it built.
  {
    flock 9 || return 1
    if [[ ! -e "$dir/lib/libvulkan.so.1" ]]; then
      vulkan_loader_build "$dir" || return 1
    fi
  } 9>"$parent/lock" || return 1
  case ":${LD_LIBRARY_PATH:-}:" in
    ":$dir/lib:"*) ;;
    *) LD_LIBRARY_PATH="$dir/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
  esac
  export LD_LIBRARY_PATH
}
vulkan_loader
