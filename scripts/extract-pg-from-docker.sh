#!/usr/bin/env bash
set -euo pipefail

PG_MAJORS="${PG_MAJORS:-18 17}"
PLATFORM="${PLATFORM:-linux/amd64}"
OUTPUT_DIR="${OUTPUT_DIR:-./dist}"
ENGINE="${ENGINE:-postgresql}"
# PRUNE_IMAGES=1 removes each docker image after extraction (saves disk in CI)

ARCH_LABEL="${PLATFORM#*/}"
case "$ARCH_LABEL" in
  amd64)  RUST_ARCH="x86_64"  ; DEB_ARCH="x86_64-linux-gnu" ;;
  arm64)  RUST_ARCH="aarch64" ; DEB_ARCH="aarch64-linux-gnu" ;;
  *)      echo "ERROR: Unsupported platform $PLATFORM" >&2; exit 1 ;;
esac

TARGET="${RUST_ARCH}-unknown-linux-gnu"
mkdir -p "${OUTPUT_DIR}"

for PG_MAJOR in $PG_MAJORS; do
  echo ""
  echo "======================================================================"
  echo "=== Extracting ${ENGINE} ${PG_MAJOR} for ${PLATFORM} ==="
  echo "======================================================================"

  if [ "$ENGINE" = "postgresql-spock" ] || [ "$ENGINE" = "spock" ]; then
    IMAGE="ghcr.io/pgedge/pgedge-postgres:${PG_MAJOR}-spock5-standard"
    PG_PATH="usr/pgsql-${PG_MAJOR}"
    ARCHIVE_BASE="postgresql-spock-${PG_MAJOR}-${TARGET}"
  elif [ "$ENGINE" = "postgresql-pgvector" ]; then
    IMAGE="pgvector/pgvector:pg${PG_MAJOR}"
    PG_PATH="usr/lib/postgresql/${PG_MAJOR}"
    ARCHIVE_BASE="postgresql-pgvector-${PG_MAJOR}-${TARGET}"
  else
    IMAGE="postgres:${PG_MAJOR}"
    PG_PATH="usr/lib/postgresql/${PG_MAJOR}"
    if [[ "$ENGINE" == *"without-llvm"* ]]; then
      ARCHIVE_BASE="postgresql-without-llvm-${PG_MAJOR}-${TARGET}"
    else
      ARCHIVE_BASE="postgresql-${PG_MAJOR}-${TARGET}"
    fi
  fi

  echo "Image:   ${IMAGE}"
  echo "Target:  ${TARGET}"

  WORK_DIR="$(mktemp -d)"
  ROOTFS="${WORK_DIR}/rootfs"
  BUNDLE="${WORK_DIR}/bundle"
  mkdir -p "${ROOTFS}" "${BUNDLE}"

  echo "--- Step 1: Exporting image layers ---"
  echo "Using docker to extract image layers..."
  if ! docker pull --platform "${PLATFORM}" "${IMAGE}" >/dev/null; then
    echo "ERROR: Failed to pull image ${IMAGE}. Skipping ${PG_MAJOR}..." >&2
    chmod -R u+w "${WORK_DIR}" 2>/dev/null || true
    rm -rf "${WORK_DIR}"
    continue
  fi

  CID=$(docker create --platform "${PLATFORM}" "${IMAGE}" dummy)
  docker export "$CID" | tar -x -C "${ROOTFS}" 2>/dev/null || true
  docker rm -v "$CID" >/dev/null
  if [ "${PRUNE_IMAGES:-0}" = "1" ]; then
    # CI: keep at most one image on disk at a time
    docker rmi "${IMAGE}" >/dev/null 2>&1 || true
  fi

  if [ ! -f "${ROOTFS}/${PG_PATH}/bin/postgres" ]; then
    echo "ERROR: postgres binary not found in extracted image ${IMAGE}" >&2
    chmod -R u+w "${WORK_DIR}" 2>/dev/null || true
    rm -rf "${WORK_DIR}"
    continue
  fi

  echo "--- Step 2: Assembling portable bundle ---"
  if [ "$ENGINE" = "postgresql-spock" ] || [ "$ENGINE" = "spock" ]; then
    mkdir -p "${BUNDLE}/${PG_PATH}"
    cp -a "${ROOTFS}/${PG_PATH}/bin"   "${BUNDLE}/${PG_PATH}/bin"
    cp -a "${ROOTFS}/${PG_PATH}/lib"   "${BUNDLE}/${PG_PATH}/lib"
    cp -a "${ROOTFS}/${PG_PATH}/share" "${BUNDLE}/${PG_PATH}/share"
    
    ln -s "${PG_PATH}/bin" "${BUNDLE}/bin"
    ln -s "${PG_PATH}/lib" "${BUNDLE}/lib"
    ln -s "${PG_PATH}/share" "${BUNDLE}/share"
  else
    mkdir -p "${BUNDLE}/${PG_PATH}"
    mkdir -p "${BUNDLE}/usr/share/postgresql"
    
    cp -a "${ROOTFS}/${PG_PATH}/bin" "${BUNDLE}/${PG_PATH}/bin"
    cp -a "${ROOTFS}/${PG_PATH}/lib" "${BUNDLE}/${PG_PATH}/lib"
    cp -a "${ROOTFS}/usr/share/postgresql/${PG_MAJOR}" "${BUNDLE}/usr/share/postgresql/${PG_MAJOR}"
    
    ln -s "${PG_PATH}/bin" "${BUNDLE}/bin"
    ln -s "${PG_PATH}/lib" "${BUNDLE}/lib"
    ln -s "usr/share/postgresql/${PG_MAJOR}" "${BUNDLE}/share"
  fi

  for conf in postgresql.conf.sample pg_hba.conf.sample pg_ident.conf.sample; do
    if [ -L "${BUNDLE}/share/${conf}" ] && [ ! -e "${BUNDLE}/share/${conf}" ]; then
      echo "Fixing broken symlink ${conf}..."
      rm -f "${BUNDLE}/share/${conf}"
      FOUND_CONF=$(find "${ROOTFS}" -name "${conf}" -type f 2>/dev/null | head -n 1 || true)
      if [ -n "$FOUND_CONF" ]; then
        cp "$FOUND_CONF" "${BUNDLE}/share/${conf}"
      fi
    fi
  done

  if [[ "$ENGINE" == *"without-llvm"* ]]; then
    echo "--- Feature Stripping: Removing LLVM/JIT ---"
    # lib/ is a symlink into the image layout: the trailing slash makes find
    # look inside it (without it, nothing was ever removed)
    find "${BUNDLE}/lib/" \( -name "llvmjit*" -o -name "libLLVM*.so*" \) -delete
    rm -rf "${BUNDLE}/lib/bitcode" "${BUNDLE}/lib/postgresql/bitcode"
    if find "${BUNDLE}/lib/" \( -name "llvmjit*" -o -name "libLLVM*" -o -name bitcode \) | grep -q .; then
      echo "ERROR: LLVM/JIT files left in the without-llvm bundle" >&2
      exit 1
    fi
  fi

  echo "--- Step 3: Bundling shared libraries ---"
  # Commonly needed libraries, copied by name (kept as a safety net)
  for lib_dir in "${ROOTFS}/usr/lib/${DEB_ARCH}" "${ROOTFS}/lib/${DEB_ARCH}" "${ROOTFS}/usr/lib64" "${ROOTFS}/lib64"; do
    if [ -d "$lib_dir" ]; then
      for pattern in libeconf libcrypt libevent libssl libcrypto libicu libxml2 libzstd liblz4 libreadline libncurses libtinfo libgssapi libkrb5 libk5crypto libcom_err libldap liblber libunistring libidn2 libtasn1 libnettle libhogweed libgmp libffi libstdc++ libgcc_s libsasl2 libgnutls libp11-kit libkeyutils libcap libgcrypt libgpg-error liblzma libsystemd libaudit; do
        find "$lib_dir" -name "${pattern}*" -type f -o -name "${pattern}*" -type l 2>/dev/null | while read -r lib; do
          cp -aL "$lib" "${BUNDLE}/lib/" 2>/dev/null || true
        done
      done
    fi
  done

  # Every library the bundle needs, and the libraries those need, copied from
  # the image itself. readelf reads the NEEDED entries of any architecture;
  # ldd on the host only resolved libraries the host happened to have (arm64
  # runners lack liburing, so PG 18/19 bundles shipped without it) and cannot
  # inspect foreign-architecture binaries at all.
  SKIP_RE='^(libc|libm|libdl|libpthread|librt|libresolv|libutil|libanl)\.so|^ld-linux|^libnss_'
  elf_files() {
    find "${BUNDLE}/bin/" "${BUNDLE}/lib/" -type f | while read -r f; do
      readelf -h "$f" >/dev/null 2>&1 && echo "$f"
    done
  }
  needed_libs() { readelf -d "$1" 2>/dev/null | sed -n 's/.*(NEEDED).*\[\(.*\)\]$/\1/p'; }
  # Where the image itself finds libraries: the standard directories, those
  # listed in its /etc/ld.so.conf.d, and the RPATH/RUNPATH of the bundled files
  # (pgdg's PostGIS uses /usr/geos314/lib64, /usr/proj98/lib64, ...)
  rootfs_lib_dirs() {
    echo "${ROOTFS}/usr/lib/${DEB_ARCH} ${ROOTFS}/lib/${DEB_ARCH} ${ROOTFS}/usr/lib64 ${ROOTFS}/lib64 ${ROOTFS}/usr/lib ${ROOTFS}/lib ${ROOTFS}/${PG_PATH}/lib" | tr ' ' '\n'
    for conf in "${ROOTFS}"/etc/ld.so.conf.d/*.conf; do
      # absolute symlinks point inside the image, not at this machine
      if [ -L "$conf" ]; then
        target=$(readlink "$conf")
        case "$target" in /*) conf="${ROOTFS}${target}" ;; *) conf="$(dirname "$conf")/${target}" ;; esac
      fi
      [ -f "$conf" ] || continue
      grep -E '^[[:space:]]*/' "$conf" | while read -r d; do echo "${ROOTFS}${d%/}"; done
    done
    for f in $(elf_files); do
      readelf -d "$f" 2>/dev/null | sed -n 's/.*(R\(UN\)\{0,1\}PATH).*\[\(.*\)\]$/\2/p' | tr ':' '\n' \
        | grep '^/' | while read -r d; do echo "${ROOTFS}${d%/}"; done
    done
    return 0   # a grep without matches must not abort the script (pipefail)
  }

  while :; do
    added=0
    LIB_DIRS=$(rootfs_lib_dirs | sort -u | tr '\n' ' ')
    for lib in $(for f in $(elf_files); do needed_libs "$f"; done | sort -u); do
      if echo "$lib" | grep -qE "$SKIP_RE" || [ -e "${BUNDLE}/lib/$lib" ]; then continue; fi
      # shellcheck disable=SC2086
      found=$(find $LIB_DIRS -maxdepth 1 -name "$lib" \( -type f -o -type l \) 2>/dev/null | head -n 1 || true)
      [ -n "$found" ] || continue   # reported below
      cp -aL "$found" "${BUNDLE}/lib/$lib"
      echo "bundled $lib"
      added=1
    done
    [ "$added" = 1 ] || break
  done

  # Fail if postgres or a shared library still needs something not bundled.
  # Extension modules only warn: an optional module whose dependency is
  # missing from the image itself is unusable there too.
  missing=0
  for f in $(elf_files); do
    for lib in $(needed_libs "$f"); do
      if echo "$lib" | grep -qE "$SKIP_RE" || [ -e "${BUNDLE}/lib/$lib" ]; then continue; fi
      name=$(basename "$f")
      case "$f" in "${BUNDLE}/bin/"*) name="bin/$name" ;; esac
      case "$name" in
        bin/*|lib*.so*) echo "ERROR: $f needs $lib, which is not in the image" >&2; missing=1 ;;
        *) echo "::warning::extension module $name needs $lib, which is not in the image" ;;
      esac
    done
  done
  [ "$missing" = 0 ] || exit 1

  echo "--- Step 4: Patching RPATH ---"
  find "${BUNDLE}/bin/" "${BUNDLE}/lib/" -type f \( -executable -o -name "*.so*" \) -exec sh -c '
    for f do
      if patchelf --print-rpath "$f" >/dev/null 2>&1; then
        patchelf --force-rpath --set-rpath "\$ORIGIN/../lib" "$f"
      fi
    done
  ' sh {} +
  echo "RPATH patched successfully"

  echo "--- Step 5: Stripping debug symbols ---"
  find "${BUNDLE}/bin/" "${BUNDLE}/lib/" -type f -exec strip --strip-unneeded {} 2>/dev/null \;

  echo "--- Step 6: Writing metadata ---"
  # Run the binary when it can run here; a binary for another architecture (arm64 built on an
  # x86_64 runner) cannot, so read the version string compiled into it ("PostgreSQL 19.0 ...").
  VERSION_LINE=$("${BUNDLE}/bin/postgres" --version 2>/dev/null | sed -n 1p || true)
  if [ -z "${VERSION_LINE}" ]; then
    VERSION_LINE=$(strings "${BUNDLE}/bin/postgres" | grep -m1 -E '^PostgreSQL [0-9]' || true)
  fi
  PG_FULL_VERSION=$(printf '%s\n' "${VERSION_LINE}" | sed -nE '1s/^[^0-9]*([0-9]+\.[0-9]+).*/\1/p')
  if [ -z "${PG_FULL_VERSION}" ]; then
    echo "::warning::could not read the PostgreSQL version of ${ENGINE} ${PG_MAJOR} ${ARCH_LABEL}; writing ${PG_MAJOR}"
    PG_FULL_VERSION="${PG_MAJOR}"
  elif [ "${PG_FULL_VERSION%%.*}" != "${PG_MAJOR}" ]; then
    echo "ERROR: ${IMAGE} contains PostgreSQL ${PG_FULL_VERSION}, expected major ${PG_MAJOR}" >&2
    exit 1
  fi
  echo "PostgreSQL version: ${PG_FULL_VERSION}"
  echo "${PG_FULL_VERSION}" > "${BUNDLE}/.pg_version"
  touch "${BUNDLE}/.extracted"

  echo ""
  echo "=== Bundle contents ==="
  du -sh "${BUNDLE}/bin" "${BUNDLE}/lib" "${BUNDLE}/share" 2>/dev/null || true
  ICU_SIZE=$(du -sh "${BUNDLE}/lib/"libicu* 2>/dev/null | tail -1 | cut -f1 || echo "0")
  echo "ICU libraries: ~${ICU_SIZE}"
  echo ""

  echo "--- Step 7: Packaging ---"
  TEMP_ARCHIVE="${OUTPUT_DIR}/.tmp_${ARCHIVE_BASE}.tar.gz"
  tar -czf "${TEMP_ARCHIVE}" -C "${BUNDLE}" .

  FINAL_ARCHIVE="${OUTPUT_DIR}/${ARCHIVE_BASE}.tar.gz"
  mv "${TEMP_ARCHIVE}" "${FINAL_ARCHIVE}"

  echo "=== Done ${ENGINE} ${PG_MAJOR} ==="
  echo "Archive: ${FINAL_ARCHIVE}"
  echo "SHA256:  $(sha256sum "${FINAL_ARCHIVE}" | cut -d' ' -f1)"

  # Cleanup for next iteration
  chmod -R u+w "${WORK_DIR}" 2>/dev/null || true
  rm -rf "${WORK_DIR}"

done

echo ""
echo "All extractions completed successfully."
