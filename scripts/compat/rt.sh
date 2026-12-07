#!/bin/bash
# Round-trip every writable format through mx and the system tools.
HERE=$(cd "$(dirname "$0")" && pwd)
S=${MX_TEST_DIR:-${TMPDIR:-/tmp}/mx-compat}
mkdir -p "$S"
[ -d "$S/corpus/src" ] || python3 -I "$HERE/mkcorpus.py" "$S/corpus/src" >/dev/null
MX=${MX:-$HERE/../../target/release/mx}
CMP="python3 -I $HERE/cmptree.py"
C=$S/corpus
OUT=$S/rt
rm -rf "$OUT"; mkdir -p "$OUT"
pass=0; fail=0
ok()  { echo "  PASS $*"; pass=$((pass+1)); }
bad() { echo "  FAIL $*"; fail=$((fail+1)); }
check() { local name="$1"; shift; if "$@" >"$OUT/last.log" 2>&1; then ok "$name"; else bad "$name"; sed 's/^/       /' "$OUT/last.log" | head -30; fi; }

for ext in 7z zip tar tar.gz tar.xz tar.zst tar.bz2; do
  echo "== $ext"
  A="$OUT/test.$ext"
  (cd "$C" && check "create" $MX a -q "$A" src)
  ls -l "$A" | awk '{print "       size", $5}'
  check "mx test" $MX t -q "$A"
  check "mx extract+compare" bash -c "$MX x -q -y '$A' -o '$OUT/x-$ext' && $CMP '$C/src' '$OUT/x-$ext/src'"
  case $ext in
    zip)
      check "unzip -t" unzip -tq "$A"
      check "unzip extract+compare" bash -c "unzip -q '$A' -d '$OUT/u-$ext' && $CMP '$C/src' '$OUT/u-$ext/src' nomode nolinktime"
      check "ditto extract+compare" bash -c "ditto -x -k '$A' '$OUT/d-$ext' && $CMP '$C/src' '$OUT/d-$ext/src' nolinktime"
      check "bsdtar extract+compare" bash -c "mkdir -p '$OUT/b-$ext' && bsdtar -xf '$A' -C '$OUT/b-$ext' && $CMP '$C/src' '$OUT/b-$ext/src'";;
    7z)
      check "bsdtar extract+compare" bash -c "mkdir -p '$OUT/b-$ext' && bsdtar -xf '$A' -C '$OUT/b-$ext' && $CMP '$C/src' '$OUT/b-$ext/src'";;
    *)
      case $ext in tar.gz) check "gzip -t" gzip -t "$A";; tar.xz) check "xz -t" xz -t "$A";; tar.zst) check "zstd -t" zstd -qt "$A";; tar.bz2) check "bzip2 -t" bzip2 -t "$A";; esac
      check "bsdtar extract+compare" bash -c "mkdir -p '$OUT/b-$ext' && bsdtar -xf '$A' -C '$OUT/b-$ext' && $CMP '$C/src' '$OUT/b-$ext/src'";;
  esac
done

echo "== single-file streams"
LOG="$C/src/logs/server.log"
for ext in gz xz zst bz2; do
  A="$OUT/server.log.$ext"
  check "create $ext" $MX a -q "$A" "$LOG"
  case $ext in gz) T="gzip -dc";; xz) T="xz -dc";; zst) T="zstd -qdc";; bz2) T="bzip2 -dc";; esac
  check "system decode $ext" bash -c "$T '$A' | cmp - '$LOG'"
  check "mx extract $ext" bash -c "$MX x -q -y '$A' -o '$OUT/s-$ext' && cmp '$OUT/s-$ext/server.log' '$LOG'"
done

echo "== encryption"
(cd "$C" && check "7z create AES+headers" $MX a -q "$OUT/enc.7z" src -psecret)
check "7z list hidden without pw" bash -c "! $MX l '$OUT/enc.7z' </dev/null >/dev/null 2>&1"
check "7z wrong pw fails" bash -c "! $MX t -q '$OUT/enc.7z' -pwrong </dev/null"
check "7z extract+compare" bash -c "$MX x -q -y '$OUT/enc.7z' -psecret -o '$OUT/x-enc7z' && $CMP '$C/src' '$OUT/x-enc7z/src'"
(cd "$C" && check "zip create AES" $MX a -q "$OUT/enc.zip" src -psecret)
check "zip wrong pw fails" bash -c "! $MX t -q '$OUT/enc.zip' -pwrong </dev/null"
check "zip extract+compare" bash -c "$MX x -q -y '$OUT/enc.zip' -psecret -o '$OUT/x-enczip' && $CMP '$C/src' '$OUT/x-enczip/src'"
check "bsdtar AES zip" bash -c "mkdir -p '$OUT/b-enczip' && bsdtar --passphrase secret -xf '$OUT/enc.zip' -C '$OUT/b-enczip' && $CMP '$C/src' '$OUT/b-enczip/src'"
echo
echo "passed $pass, failed $fail"
