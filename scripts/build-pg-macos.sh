#!/usr/bin/env bash
# Build a portable PostgreSQL bundle for macOS from source.
#
#   PG_MAJOR=18 TARGET=aarch64-apple-darwin ./scripts/build-pg-macos.sh
#
# Needs Homebrew: brew install openssl@3 readline icu4c lz4 zstd
# Produces ${OUTPUT_DIR}/postgresql-${PG_MAJOR}-${TARGET}.tar.gz with the same
# layout as the Linux archives (bin/, lib/, share/, .pg_version, .extracted).
set -euo pipefail

PG_MAJOR="${PG_MAJOR:?set PG_MAJOR, e.g. 18}"
TARGET="${TARGET:?set TARGET, e.g. aarch64-apple-darwin}"
OUTPUT_DIR="$(mkdir -p "${OUTPUT_DIR:-./dist}" && cd "${OUTPUT_DIR:-./dist}" && pwd)"
# The path must contain "postgres": otherwise PostgreSQL installs into
# share/postgresql and lib/postgresql instead of share/ and lib/, which is
# not the layout postg expects. Checked below.
WORK_DIR="${WORK_DIR:-${RUNNER_TEMP:-/tmp}/postgres-build-${PG_MAJOR}-${TARGET}}"

# Latest minor release of this major, unless PG_FULL is given
if [ -z "${PG_FULL:-}" ]; then
  PG_FULL=$(curl -fsSL "https://www.postgresql.org/versions.json" | python3 -c "
import json, sys
vs = [v for v in json.load(sys.stdin) if v['major'] == '${PG_MAJOR}']
print(vs[0]['major'] + '.' + vs[0]['latestMinor'])")
fi
echo "=== Building PostgreSQL ${PG_FULL} for ${TARGET} in ${WORK_DIR} ==="

rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}"
cd "${WORK_DIR}"
INSTALL="${WORK_DIR}/pg-install"
BUNDLE="${WORK_DIR}/pg-bundle"

# --- Compile -----------------------------------------------------------------
curl -fsSL "https://ftp.postgresql.org/pub/source/v${PG_FULL}/postgresql-${PG_FULL}.tar.bz2" | tar xj
cd "postgresql-${PG_FULL}"

OPENSSL_PREFIX=$(brew --prefix openssl@3)
ICU_PREFIX=$(brew --prefix icu4c)
READLINE_PREFIX=$(brew --prefix readline)
LZ4_PREFIX=$(brew --prefix lz4)
ZSTD_PREFIX=$(brew --prefix zstd)

# Tell pkg-config where to find Homebrew's keg-only libraries
export PKG_CONFIG_PATH="${ICU_PREFIX}/lib/pkgconfig:${OPENSSL_PREFIX}/lib/pkgconfig:${LZ4_PREFIX}/lib/pkgconfig:${ZSTD_PREFIX}/lib/pkgconfig"

./configure \
  --prefix="${INSTALL}" \
  --with-openssl \
  --with-icu \
  --with-readline \
  --with-lz4 \
  --with-zstd \
  CPPFLAGS="-I${OPENSSL_PREFIX}/include -I${ICU_PREFIX}/include -I${READLINE_PREFIX}/include -I${LZ4_PREFIX}/include -I${ZSTD_PREFIX}/include" \
  LDFLAGS="-L${OPENSSL_PREFIX}/lib -L${ICU_PREFIX}/lib -L${READLINE_PREFIX}/lib -L${LZ4_PREFIX}/lib -L${ZSTD_PREFIX}/lib"

make -j"$(sysctl -n hw.ncpu)"
make install
cd "${WORK_DIR}"

if [ ! -f "${INSTALL}/share/postgresql.conf.sample" ]; then
  echo "ERROR: unexpected install layout (no share/postgresql.conf.sample); is 'postgres' in WORK_DIR?" >&2
  exit 1
fi

# --- Bundle ------------------------------------------------------------------
mkdir -p "${BUNDLE}"/{bin,lib,share}
cp -a "${INSTALL}/bin/"* "${BUNDLE}/bin/"
cp -a "${INSTALL}/lib/"* "${BUNDLE}/lib/"
cp -a "${INSTALL}/share/"* "${BUNDLE}/share/"

# Every Mach-O file in the bundle (executables, libpq, extension modules)
macho_files() {
  find "${BUNDLE}/bin" "${BUNDLE}/lib" -type f | while read -r f; do
    file -b "$f" | grep -q 'Mach-O' && echo "$f"
  done
}
# Dependencies that live outside the bundle: Homebrew, or PG's own build prefix
is_external() { case "$1" in /opt/homebrew/*|/usr/local/*|*/pg-install/*) return 0;; esac; return 1; }

# 1. Copy needed dylibs into lib/, including the dylibs *they* need,
#    until nothing new turns up. Homebrew links siblings as
#    @loader_path/X or @rpath/X (e.g. libicuuc -> libicudata), so those
#    are resolved against the directory the parent dylib came from.
ORIGINS="${WORK_DIR}/dylib-origins"   # lines: "<name> <source dir>"
: > "${ORIGINS}"
while :; do
  added=0
  for f in $(macho_files); do
    origin=$(awk -v n="$(basename "$f")" '$1==n {print $2}' "${ORIGINS}")
    for dep in $(otool -L "$f" | tail -n +2 | awk '{print $1}'); do
      case "$dep" in
        @loader_path/*|@rpath/*) [ -n "$origin" ] || continue; src="${origin}/${dep#*/}" ;;
        *) is_external "$dep" || continue; src="$dep" ;;
      esac
      name=$(basename "$dep")
      [ -e "${BUNDLE}/lib/${name}" ] && continue
      [ -f "$src" ] || { echo "missing dependency $src (needed by $f)" >&2; exit 1; }
      cp -L "$src" "${BUNDLE}/lib/${name}"
      chmod u+w "${BUNDLE}/lib/${name}"
      echo "${name} $(dirname "$src")" >> "${ORIGINS}"
      echo "bundled ${src}"
      added=1
    done
  done
  [ "$added" = 1 ] || break
done

# 2. Point every reference at the bundled copy
for f in $(macho_files); do
  case "$f" in "${BUNDLE}/bin/"*) prefix="@executable_path/../lib" ;; *) prefix="@loader_path" ;; esac
  case "$f" in *.dylib) install_name_tool -id "@rpath/$(basename "$f")" "$f" ;; esac
  for dep in $(otool -L "$f" | tail -n +2 | awk '{print $1}'); do
    case "$dep" in
      @rpath/*) install_name_tool -change "$dep" "${prefix}/${dep#@rpath/}" "$f" ;;
      *) if is_external "$dep"; then install_name_tool -change "$dep" "${prefix}/$(basename "$dep")" "$f"; fi ;;
    esac
  done
done

# 3. Strip, then re-sign: both invalidate the code signature, and
#    Apple Silicon refuses to run unsigned code
for f in $(macho_files); do
  strip -x "$f" 2>/dev/null || true
  codesign --force --sign - "$f"
done

# 4. Verify nothing still points outside the bundle
bad=0
for f in $(macho_files); do
  for dep in $(otool -L "$f" | tail -n +2 | awk '{print $1}'); do
    if is_external "$dep"; then echo "::error::$f still links $dep"; bad=1; fi
  done
done
[ "$bad" = 0 ]

# 5. Smoke test: fail rather than ship a broken bundle
"${BUNDLE}/bin/postgres" --version
"${BUNDLE}/bin/initdb" -D "${WORK_DIR}/smoke-data" -U postgres --auth=trust -E UTF8 \
  --locale=C --locale-provider=icu --icu-locale=en > /dev/null

touch "${BUNDLE}/.extracted"
"${BUNDLE}/bin/postgres" --version | grep -oE '[0-9]+\.[0-9]+' | head -n1 > "${BUNDLE}/.pg_version"

# --- Package -----------------------------------------------------------------
ARCHIVE="${OUTPUT_DIR}/postgresql-${PG_MAJOR}-${TARGET}.tar.gz"
tar -czf "${ARCHIVE}" -C "${BUNDLE}" .
echo "Archive: ${ARCHIVE} ($(du -sh "${ARCHIVE}" | cut -f1))"
shasum -a 256 "${ARCHIVE}"
