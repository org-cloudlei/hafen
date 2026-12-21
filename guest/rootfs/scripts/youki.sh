# youki from source (#36). Sourced by build.sh, which provides fetch(), JOBS, BUILD, CACHE,
# ROOTFS, TARGET and the pins from rootfs.env.
#
# Builds the official v0.8.0 source as upstream builds its static musl release (`just
# youki-release`: `cargo build --release --bin youki` in the workspace, so the features are
# the workspace's: seccomp, systemd, cgroup v1 and v2, the eBPF device filter), with three
# patches in youki/. The C libraries the release links statically come from their release
# tarballs, built for musl with musl-gcc into $BUILD/musl. Everything is pinned by SHA-256,
# Rust crates by youki's Cargo.lock (--locked); nothing is installed outside $BUILD.

# build_youki: prints the path of the youki binary.
build_youki() {
    prefix="$BUILD/musl"
    src="$BUILD/youki-src"
    mkdir -p "$prefix/include" "$prefix/lib" "$src"

    # musl-gcc does not search /usr/include (glibc's); give it the kernel's UAPI headers only.
    for dir in linux asm-generic; do
        ln -s "/usr/include/$dir" "$prefix/include/$dir"
    done
    ln -s /usr/include/aarch64-linux-gnu/asm "$prefix/include/asm"
    # -mno-outline-atomics: the outline atomics helpers live in libgcc, which the Rust musl
    # target does not link (upstream's musl build sets the same flag).
    cflags="-O2 -fPIC -mno-outline-atomics -isystem $prefix/include"

    echo "==> building zlib $ZLIB_VERSION, libelf (elfutils $ELFUTILS_VERSION) and libseccomp $LIBSECCOMP_VERSION for musl" >&2
    (
        export CC=musl-gcc CFLAGS="$cflags"
        cd "$src"
        tar -xzf "$(fetch "https://zlib.net/fossils/zlib-$ZLIB_VERSION.tar.gz" "$ZLIB_SHA256")"
        cd "zlib-$ZLIB_VERSION"
        ./configure --static --prefix="$prefix" >/dev/null
        make --quiet -j"$JOBS" libz.a >/dev/null
        make --quiet install >/dev/null

        # Only libelf: the rest of elfutils (tools, libdw) needs argp, fts and obstack, which
        # musl does not have. libelf uses none of them, so configure is told they need no
        # library, and of elfutils' helper library only the objects without argp are built
        # (color.o and printversion.o are for the tools).
        cd "$src"
        tar -xjf "$(fetch "https://sourceware.org/elfutils/ftp/$ELFUTILS_VERSION/elfutils-$ELFUTILS_VERSION.tar.bz2" "$ELFUTILS_SHA256")"
        cd "elfutils-$ELFUTILS_VERSION"
        ac_cv_search_argp_parse="none required" ac_cv_search_fts_close="none required" \
            ac_cv_search__obstack_free="none required" \
            ./configure --host=aarch64-linux-musl --prefix="$prefix" --disable-debuginfod \
            --disable-libdebuginfod --disable-demangler --without-zstd --without-bzlib \
            --without-lzma CPPFLAGS="-I$prefix/include" LDFLAGS="-L$prefix/lib" >/dev/null
        libeu="xasprintf.o xstrdup.o xstrndup.o xmalloc.o next_prime.o crc32.o crc32_file.o eu-search.o error.o"
        # shellcheck disable=SC2086 # one make target per object
        make --quiet -C lib -j"$JOBS" $libeu >/dev/null
        echo "$libeu" >lib/libeu.manifest
        make --quiet -C libelf -j"$JOBS" libelf.a >/dev/null
        install -m 0644 libelf/libelf.a "$prefix/lib/"
        install -m 0644 libelf/libelf.h libelf/gelf.h libelf/nlist.h "$prefix/include/"

        cd "$src"
        tar -xzf "$(fetch "https://github.com/seccomp/libseccomp/releases/download/v$LIBSECCOMP_VERSION/libseccomp-$LIBSECCOMP_VERSION.tar.gz" "$LIBSECCOMP_SHA256")"
        cd "libseccomp-$LIBSECCOMP_VERSION"
        ./configure --enable-static --disable-shared --prefix="$prefix" >/dev/null
        make --quiet -j"$JOBS" >/dev/null 2>&1
        make --quiet install >/dev/null 2>&1
    )

    echo "==> building youki $YOUKI_VERSION from source with $JOBS jobs" >&2
    archive="$(fetch "https://github.com/youki-dev/youki/archive/refs/tags/v$YOUKI_VERSION.tar.gz" "$YOUKI_SOURCE_SHA256")"
    # GitHub writes the archived commit into the pax header (as `git archive` does).
    commit=$(gzip -dc "$archive" | head -c 1536 | tr '\0' '\n' | sed -n 's/^[0-9]* comment=//p')
    if [ "$commit" != "$YOUKI_COMMIT" ]; then
        echo "error: the youki archive is commit '$commit', not $YOUKI_COMMIT" >&2
        exit 1
    fi
    tar -xzf "$archive" -C "$src"
    (
        cd "$src/youki-$YOUKI_VERSION"
        patch --quiet -p1 <"$ROOTFS/youki/sigpipe.patch"
        patch --quiet -p1 <"$ROOTFS/youki/exec-seccomp.patch"
        patch --quiet -p1 <"$ROOTFS/youki/paused-signal.patch"
        patch --quiet -p1 <"$ROOTFS/youki/proc-mount-check.patch"
        # libseccomp-sys and libbpf-sys link the static libraries from $prefix; vergen reports
        # the pinned commit instead of looking for a .git directory.
        CARGO_HOME="$CACHE/cargo" CARGO_TARGET_DIR="$BUILD/youki-target" \
            CC_aarch64_unknown_linux_musl=musl-gcc CFLAGS_aarch64_unknown_linux_musl="$cflags" \
            LIBSECCOMP_LINK_TYPE=static LIBSECCOMP_LIB_PATH="$prefix/lib" \
            LIBBPF_SYS_LIBRARY_PATH="$prefix/lib" LIBBPF_SYS_EXTRA_CFLAGS="-I$prefix/include" \
            VERGEN_GIT_SHA="$YOUKI_COMMIT" \
            cargo build --locked --quiet --jobs "$JOBS" --release --bin youki --target "$TARGET"
    )
    youki="$BUILD/youki-target/$TARGET/release/youki"
    [ -x "$youki" ] || {
        echo "error: youki was not built" >&2
        exit 1
    }
    echo "$youki"
}
