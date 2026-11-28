#!/usr/bin/env bash
# Builds trimmed FFmpeg, patched libbluray (with FreeType and its BD-J jars) and kbdec
# with MSVC into native/windows as static libraries, linked into the exe (build.rs), the C
# runtime linked statically. Run via build-deps.cmd.
# Usage: build-deps.sh [all|sources|libbluray|kbdec|bdj]
#   all (default)  every library, and native/windows made anew from them
#   sources        only the sources in deps/src, downloaded and unpacked as the builds expect
#   libbluray, bdj that one; native/windows gets only its own files anew
#   kbdec          likewise; it needs FFmpeg's headers, from a run of `all`
set -euo pipefail

FFMPEG=ffmpeg-9.0.2
LIBBLURAY=libbluray-1.5.1
UDFREAD=139a2194525f2745b98a98e4d8fa627d07440176 # the libudfread commit libbluray pins
ONLY=${1:-all}
case $ONLY in all|sources|libbluray|kbdec|bdj) ;; *) echo "Usage: build-deps.sh [all|sources|libbluray|kbdec|bdj]" >&2; exit 1;; esac

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC=$ROOT/deps/src
PREFIX=$ROOT/deps/install
NATIVE=$ROOT/native/windows

# MSYS2's /usr/bin/link would shadow MSVC's link.exe.
export PATH="$(cygpath -u "$VCToolsInstallDir")bin/Hostx64/x64:$PATH"
# meson and ninja from `pip install --user`.
export PATH="$(cygpath -u "$(py -c "import sysconfig; print(sysconfig.get_path('scripts', 'nt_user'))")"):$PATH"

# A running player has these DLLs and jars open: replacing them would half fail.
if tasklist 2>/dev/null | grep -qi "^kbluray.exe"; then
    echo "KBluRay is running: close it first." >&2
    exit 1
fi

# The jars need a JDK 8 to 19 (javac 20 dropped -target 1.7): JAVA_HOME's, else Program Files'.
jdk_version() { "$1/bin/javac" -version 2>&1 | sed -nE 's/^javac ([0-9]+).*/\1/p'; return 0; } # 1 for 1.8; empty: no javac
if [ "$ONLY" = all ] || [ "$ONLY" = bdj ]; then
    JDK=${JAVA_HOME:+$(cygpath -u "$JAVA_HOME")}
    JV=${JDK:+$(jdk_version "$JDK")}
    if [ -z "$JV" ] || [ "$JV" -gt 19 ]; then
        for dir in "/c/Program Files"/*/jdk*; do
            v=$(jdk_version "$dir")
            [ -n "$v" ] && [ "$v" -le 19 ] && JDK=$dir && JV=$v && break
        done
    fi
    [ -n "$JV" ] && [ "$JV" -le 19 ] ||
        { echo "No JDK 8 to 19 (JAVA_HOME: ${JAVA_HOME:-unset}): the BD-J jars need one (javac 20 dropped -target 1.7)" >&2; exit 1; }
    echo "BD-J jars: JDK $JV at $(cygpath -w "$JDK")"
fi

mkdir -p "$SRC"
cd "$SRC"
# Sources from their archives, downloaded once.
[ -d $FFMPEG ] || { [ -f $FFMPEG.tar.xz ] || curl -sSfLO https://ffmpeg.org/releases/$FFMPEG.tar.xz; tar -xf $FFMPEG.tar.xz; }
# libbluray 1.5.1 is a tag with no release archive: GitLab's archive of it, which leaves out
# the libudfread submodule, so that comes as its own archive.
[ -d $LIBBLURAY ] || {
    [ -f $LIBBLURAY.tar.gz ] || curl -sSfL -o $LIBBLURAY.tar.gz https://code.videolan.org/videolan/libbluray/-/archive/${LIBBLURAY#libbluray-}/$LIBBLURAY.tar.gz
    [ -f libudfread-$UDFREAD.tar.gz ] || curl -sSfLO https://code.videolan.org/videolan/libudfread/-/archive/$UDFREAD/libudfread-$UDFREAD.tar.gz
    tar -xzf $LIBBLURAY.tar.gz
    tar -xzf libudfread-$UDFREAD.tar.gz
    rmdir $LIBBLURAY/contrib/libudfread && mv libudfread-$UDFREAD $LIBBLURAY/contrib/libudfread
}
# Upstream fixes made after 1.5.1 (each named in the patch), before ours.
grep -q out_hit $LIBBLURAY/src/libbluray/bluray.c || patch -p1 -d $LIBBLURAY < "$ROOT/scripts/libbluray-upstream.patch"
grep -q out_hit $LIBBLURAY/src/libbluray/bluray.c
if [ "$ONLY" = sources ]; then
    echo "Sources ready in $(cygpath -w "$SRC")"
    exit 0
fi

if [ "$ONLY" = all ]; then
    echo "=== FFmpeg"
    rm -rf build-ffmpeg && mkdir build-ffmpeg && cd build-ffmpeg
    "../$FFMPEG/configure" \
        --toolchain=msvc --arch=x86_64 --target-os=win64 \
        --prefix="$PREFIX" --enable-static --disable-shared --disable-debug \
        --disable-everything --disable-autodetect --disable-programs --disable-doc \
        --disable-network --disable-avdevice --disable-swscale \
        --enable-demuxer=mpegts \
        --enable-filter=buffer,buffersink,bwdif,fieldmatch,decimate,idet \
        --enable-bsf=extract_extradata \
        --enable-parser=h264,hevc,vc1,mpegvideo,ac3,dca,mlp \
        --enable-decoder=h264,hevc,vc1,mpeg2video,ac3,eac3,truehd,mlp,dca,pcm_bluray \
        --enable-d3d11va \
        --enable-hwaccel=h264_d3d11va,hevc_d3d11va,vc1_d3d11va,mpeg2_d3d11va \
        --enable-hwaccel=h264_d3d11va2,hevc_d3d11va2,vc1_d3d11va2,mpeg2_d3d11va2
    # (the d3d11va2 hwaccels live in the d3d11va ones' source files, which only build with those on)
    make -j"$(nproc)"
    make install
    cd "$SRC"
fi

if [ "$ONLY" = all ] || [ "$ONLY" = libbluray ]; then
    echo "=== libbluray"
    # Read-only files unbuffered: cached replays let the drive spin down mid-film.
    WIN32=$LIBBLURAY/src/file/file_win32.c
    grep -q UNCACHED_BUF "$WIN32" || patch -p1 -d $LIBBLURAY < "$ROOT/scripts/libbluray-uncached.patch"
    grep -q UNCACHED_BUF "$WIN32"
    # Region-free: the disc's first region check gets the region it asks for.
    grep -q REGION_FREE $LIBBLURAY/src/libbluray/bluray.h || patch -p1 -d $LIBBLURAY < "$ROOT/scripts/libbluray-region.patch"
    grep -q REGION_FREE $LIBBLURAY/src/libbluray/bluray.h
    # A stream unit read back out of sync is read again (a passing read fault).
    grep -q _unit_synced $LIBBLURAY/src/libbluray/bluray.c || patch -p1 -d $LIBBLURAY < "$ROOT/scripts/libbluray-reread.patch"
    grep -q _unit_synced $LIBBLURAY/src/libbluray/bluray.c
    # BD-J hears of a playlist mark when the picture reaches it, not when the read does.
    grep -q bd_set_presented_time $LIBBLURAY/src/libbluray/bluray.h || patch -p1 -d $LIBBLURAY < "$ROOT/scripts/libbluray-marks.patch"
    grep -q bd_set_presented_time $LIBBLURAY/src/libbluray/bluray.h
    # A unit with its copy permission bits clear skips the AACS library, as libaacs skips it.
    grep -q 'copy permission bits clear' $LIBBLURAY/src/libbluray/disc/dec.c || patch -p1 -d $LIBBLURAY < "$ROOT/scripts/libbluray-clear-units.patch"
    grep -q 'copy permission bits clear' $LIBBLURAY/src/libbluray/disc/dec.c
    # With LIBAACS_PATH set (KBluRay always sets it), that AACS library or none: no
    # other found by name next to the exe or in System32.
    AACS_C=$LIBBLURAY/src/libbluray/disc/aacs.c
    grep -q 'that library or none' "$AACS_C" || sed -i 's|^\( *\)if (libaacs\[ii\]) {|\1if (ii > 0 \&\& libaacs[0]) break; /* KBluRay, 2026: LIBAACS_PATH set: that library or none */\n&|' "$AACS_C"
    grep -q 'that library or none' "$AACS_C"
    # A BD+ disc asks for libmmbd's slot (BD+ through libmmbd): LIBAACS_PATH is still tried.
    grep -q 'BD+ asks for libmmbd' "$AACS_C" || sed -i 's|^\( *\)for (ii = \*impl_id;|\1if (libaacs[0] \&\& *impl_id == IMPL_LIBMMBD) *impl_id = IMPL_USER; /* KBluRay, 2026: BD+ asks for libmmbd; LIBAACS_PATH is the one */\n&|' "$AACS_C"
    grep -q 'BD+ asks for libmmbd' "$AACS_C"
    # FreeType, for BD-J menus' fonts, linked into bluray-4.dll; its archive kept with the others.
    [ -f $LIBBLURAY/contrib/freetype2.wrap ] || cp freetype2.wrap $LIBBLURAY/contrib/ 2>/dev/null ||
        (cd $LIBBLURAY && meson wrap install freetype2)
    mkdir -p $LIBBLURAY/contrib/packagecache
    cp -n freetype-*.tar.xz $LIBBLURAY/contrib/packagecache/ 2>/dev/null || true
    rm -rf build-libbluray
    meson setup build-libbluray $LIBBLURAY \
        --buildtype=release --default-library=static --prefix="$(cygpath -m "$PREFIX")" \
        -Db_vscrt=mt \
        -Dbdj_jar=disabled -Dfreetype=enabled -Dfontconfig=disabled -Dlibxml2=disabled \
        -Denable_tools=false \
        -Dfreetype2:default_library=static -Dfreetype2:brotli=disabled -Dfreetype2:bzip2=disabled \
        -Dfreetype2:harfbuzz=disabled -Dfreetype2:png=disabled -Dfreetype2:zlib=disabled
    cp -n $LIBBLURAY/contrib/freetype2.wrap $LIBBLURAY/contrib/packagecache/freetype-*.tar.xz .
    meson compile -C build-libbluray
    meson install -C build-libbluray
fi

if [ "$ONLY" = all ] || [ "$ONLY" = kbdec ]; then
    echo "=== kbdec"
    [ -f "$PREFIX/include/libavcodec/avcodec.h" ] ||
        { echo "kbdec needs FFmpeg's headers in deps/install: run build-deps.cmd all once." >&2; exit 1; }
    mkdir -p build-kbdec
    # The paths are already Windows-style; stop MSYS2 rewriting `-FoD:/...` as a path list.
    MSYS2_ARG_CONV_EXCL='*' cl -nologo -c -O2 -MT -W3 -I"$(cygpath -m "$PREFIX/include")" "$(cygpath -m "$ROOT/kbdec/kbdec.c")"         -Fo"$(cygpath -m "$SRC/build-kbdec/kbdec.obj")"
    MSYS2_ARG_CONV_EXCL='*' lib -nologo -out:"$(cygpath -m "$PREFIX/lib/kbdec.lib")" "$(cygpath -m "$SRC/build-kbdec/kbdec.obj")"
fi

if [ "$ONLY" = all ] || [ "$ONLY" = bdj ]; then
    echo "=== BD-J jars"
    # What libbluray's bdj/build.xml does through ant, for Java 1.7 class files.
    BDJ=$SRC/$LIBBLURAY/src/libbluray/bdj
    OUT=$SRC/build-bdj
    VERSION=${LIBBLURAY#libbluray-}
    # StreamInfo.getVideoSize() misses a break after 2160p, so UHD menus that ask throw.
    SI=$BDJ/java/org/videolan/StreamInfo.java
    grep -A1 'height = 2160;' "$SI" | grep -q break || sed -i 's|^\( *\)height = 2160;|&\n\1break; /* KBluRay, 2026: the missing break */|' "$SI"
    grep -A1 'height = 2160;' "$SI" | grep -q break
    # No network for disc apps (BD-Live): the security manager then refuses every socket.
    LB=$BDJ/java/org/videolan/Libbluray.java
    sed -i 's|"bluray.network.connected", "YES");|"bluray.network.connected", "NO"); /* KBluRay, 2026: BD-Live off, discs never go online */|' "$LB"
    grep -q '"bluray.network.connected", "NO"' "$LB"
    # Calls between disc apps no longer deadlock when one is destroyed; drawing into a
    # hidden menu plane is logged as info.
    IXC=$BDJ/java/org/videolan/IxcRegistryImpl.java
    grep -q isDestroying "$IXC" || patch -p1 -d "$SRC/$LIBBLURAY" < "$ROOT/scripts/libbluray-bdj.patch"
    grep -q isDestroying "$IXC"
    # The disc's media clock stops while paused and goes on from there (not from the last seek).
    BDH=$BDJ/java/org/videolan/media/content/BDHandler.java
    grep -q "goes on from where it is" "$BDH" || patch -p1 -d "$SRC/$LIBBLURAY" < "$ROOT/scripts/libbluray-rate.patch"
    grep -q "goes on from where it is" "$BDH"
    rm -rf "$OUT" && mkdir -p "$OUT/classes" "$OUT/awt" "$PREFIX/share/java"
    find "$SRC/$LIBBLURAY/contrib/asm/src" -name '*.java' | cygpath -m -f - > "$OUT/asm.txt"
    find "$BDJ/java" "$BDJ/java-j2se" "$BDJ/java-build-support" -name '*.java' | cygpath -m -f - > "$OUT/bdj.txt"
    javac() {
        "$JDK/bin/javac" -nowarn -g -source 1.7 -target 1.7 -XDignore.symbol.file -Xlint:-options,-deprecation \
            -d "$(cygpath -m "$OUT/classes")" -cp "$(cygpath -m "$OUT/classes")" "$@"
    }
    javac @"$(cygpath -m "$OUT/asm.txt")"
    javac @"$(cygpath -m "$OUT/bdj.txt")"
    # Split as build.xml does: java.awt and sun go in the AWT jar.
    mkdir -p "$OUT/awt/java"
    mv "$OUT/classes/java/awt" "$OUT/awt/java/"
    if [ -d "$OUT/classes/sun" ]; then mv "$OUT/classes/sun" "$OUT/awt/"; fi
    rm -f "$OUT"/awt/sun/awt/CausedFocusEvent*.class "$OUT"/awt/java/awt/event/FocusEvent*.class
    rmdir "$OUT/classes/java" 2>/dev/null || true
    rm -f "$PREFIX"/share/java/libbluray-*.jar # another version's would ship too
    "$JDK/bin/jar" cf "$(cygpath -m "$PREFIX/share/java/libbluray-j2se-$VERSION.jar")" -C "$(cygpath -m "$OUT/classes")" .
    "$JDK/bin/jar" cf "$(cygpath -m "$PREFIX/share/java/libbluray-awt-j2se-$VERSION.jar")" -C "$(cygpath -m "$OUT/awt")" .
fi

echo "=== native/windows"
# The static libraries under the names the linker looks for (build.rs), and the jars: all
# of them anew, or only what this run built (the rest stay as committed).
if [ "$ONLY" = all ]; then
    rm -f "$NATIVE"/*
    for lib in avcodec avformat avfilter avutil swresample; do cp "$PREFIX/lib/$lib.lib" "$NATIVE/"; done
fi
if [ "$ONLY" = all ] || [ "$ONLY" = kbdec ]; then
    cp "$PREFIX/lib/kbdec.lib" "$NATIVE/"
fi
if [ "$ONLY" = all ] || [ "$ONLY" = libbluray ]; then
    cp "$PREFIX/lib/libbluray.a" "$NATIVE/bluray.lib"
    cp "$PREFIX/lib/libfreetype.a" "$NATIVE/freetype.lib"
fi
if [ "$ONLY" = all ] || [ "$ONLY" = bdj ]; then
    rm -f "$NATIVE"/libbluray-*.jar
    cp "$PREFIX"/share/java/*.jar "$NATIVE"/
fi
ls -la "$NATIVE"
