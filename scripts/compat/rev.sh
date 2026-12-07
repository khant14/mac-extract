#!/bin/bash
# Archives created by third-party tools, extracted by mx.
HERE=$(cd "$(dirname "$0")" && pwd)
S=${MX_TEST_DIR:-${TMPDIR:-/tmp}/mx-compat}
mkdir -p "$S"
[ -d "$S/corpus/src" ] || python3 -I "$HERE/mkcorpus.py" "$S/corpus/src" >/dev/null
MX=${MX:-$HERE/../../target/release/mx}
CMP="python3 -I $HERE/cmptree.py"
C=$S/corpus
OUT=$S/rev
rm -rf "$OUT"; mkdir -p "$OUT"
pass=0; fail=0
ok()  { echo "  PASS $*"; pass=$((pass+1)); }
bad() { echo "  FAIL $*"; fail=$((fail+1)); }
check() { local name="$1"; shift; if "$@" >"$OUT/last.log" 2>&1; then ok "$name"; else bad "$name"; sed 's/^/       /' "$OUT/last.log" | head -30; fi; }
mk() { local name="$1"; shift; (cd "$C" && "$@") >"$OUT/mk.log" 2>&1 || { echo "  (could not create $name: $(head -3 "$OUT/mk.log"))"; return 1; }; }
rt() { # name archive [cmp flags...]
  local name="$1" a="$2"; shift 2
  check "$name" bash -c "$MX t -q '$a' && $MX x -q -y '$a' -o '$OUT/x-$name' && $CMP '$C/src' '$OUT/x-$name/src' junkboth $*"
}
mk zip-infozip   zip -qry "$OUT/infozip.zip" src && rt infozip "$OUT/infozip.zip"
mk zip-ditto     ditto -c -k --sequesterRsrc --keepParent src "$OUT/ditto.zip" && rt ditto "$OUT/ditto.zip"
mk zip-zipcrypto zip -qry -P pass123 "$OUT/zipcrypto.zip" src && check zipcrypto bash -c "$MX x -q -y '$OUT/zipcrypto.zip' -ppass123 -o '$OUT/x-zipcrypto' && $CMP '$C/src' '$OUT/x-zipcrypto/src' junkboth"
mk zip-bsdtar    bsdtar --format zip -cf "$OUT/bsdtar.zip" src && rt bsdtarzip "$OUT/bsdtar.zip"
mk 7z-bsdtar     bsdtar --format 7zip -cf "$OUT/bsdtar.7z" src && rt bsdtar7z "$OUT/bsdtar.7z"
mk 7z-bsdtar-ppmd bsdtar --format 7zip --options 7zip:compression=ppmd -cf "$OUT/ppmd.7z" src && rt ppmd7z "$OUT/ppmd.7z"
mk 7z-bsdtar-bz2 bsdtar --format 7zip --options 7zip:compression=bzip2 -cf "$OUT/bz2.7z" src && rt bz27z "$OUT/bz2.7z"
mk 7z-bsdtar-deflate bsdtar --format 7zip --options 7zip:compression=deflate -cf "$OUT/deflate.7z" src && rt deflate7z "$OUT/deflate.7z"
mk tgz           bsdtar -czf "$OUT/bsd.tar.gz" src && rt tgz "$OUT/bsd.tar.gz"
mk tbz           bsdtar -cjf "$OUT/bsd.tar.bz2" src && rt tbz "$OUT/bsd.tar.bz2"
mk txz           bsdtar -cJf "$OUT/bsd.tar.xz" src && rt txz "$OUT/bsd.tar.xz"
mk tzst          bsdtar --zstd -cf "$OUT/bsd.tar.zst" src && rt tzst "$OUT/bsd.tar.zst"
mk tlzma         bsdtar --lzma -cf "$OUT/bsd.tar.lzma" src && rt tlzma "$OUT/bsd.tar.lzma"
mk tlz4          bsdtar --lz4 -cf "$OUT/bsd.tar.lz4" src && rt tlz4 "$OUT/bsd.tar.lz4"
mk tZ            bsdtar -cZf "$OUT/bsd.tar.Z" src && rt tZ "$OUT/bsd.tar.Z"
mk gnutar        bsdtar --format gnutar -cf "$OUT/gnu.tar" src && rt gnutar "$OUT/gnu.tar"
mk ustar         bsdtar --format ustar -cf "$OUT/ustar.tar" src && rt ustar "$OUT/ustar.tar"
mk cpio          bsdtar --format newc -cf "$OUT/test.cpio" src && rt cpio "$OUT/test.cpio"
mk xar           bsdtar --format xar -cf "$OUT/test.xar" src && rt xar "$OUT/test.xar"
mk iso           bsdtar --format iso9660 --options rockridge -cf "$OUT/test.iso" src && rt iso "$OUT/test.iso" nomode
mk hdiutil-iso   hdiutil makehybrid -quiet -iso -joliet -o "$OUT/hdi.iso" "$C" && check hdiutil-iso bash -c "$MX t -q '$OUT/hdi.iso' && $MX l '$OUT/hdi.iso' | tail -3"
echo "== system single-file compressors"
LOG="$C/src/logs/server.log"
cp "$LOG" "$OUT/s.log"
gzip -kf "$OUT/s.log"; bzip2 -kf "$OUT/s.log"; xz -kf -T0 "$OUT/s.log"; zstd -qf "$OUT/s.log" -o "$OUT/s.log.zst"; xz -kf --format=lzma "$OUT/s.log"
for ext in gz bz2 xz zst lzma; do
  check "single $ext" bash -c "$MX x -q -y '$OUT/s.log.$ext' -o '$OUT/single-$ext' && cmp '$OUT/single-$ext/s.log' '$LOG'"
done
# multi-member gzip (cat of two .gz files) must decode fully
gzip -c "$LOG" > "$OUT/multi.log.gz"; gzip -c "$LOG" >> "$OUT/multi.log.gz"
check "multi-member gz" bash -c "$MX x -q -y '$OUT/multi.log.gz' -o '$OUT/multi' && cat '$LOG' '$LOG' | cmp - '$OUT/multi/multi.log'"
echo
echo "passed $pass, failed $fail"
