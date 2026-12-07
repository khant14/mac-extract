#!/bin/bash
# Mac metadata (AppleDouble) restoration and quarantine propagation.
HERE=$(cd "$(dirname "$0")" && pwd)
S=${MX_TEST_DIR:-${TMPDIR:-/tmp}/mx-compat}
mkdir -p "$S"
[ -d "$S/corpus/src" ] || python3 -I "$HERE/mkcorpus.py" "$S/corpus/src" >/dev/null
MX=${MX:-$HERE/../../target/release/mx}
W=$S/meta; rm -rf "$W"; mkdir -p "$W/m/docs"
pass=0; fail=0
ok()  { echo "  PASS $*"; pass=$((pass+1)); }
bad() { echo "  FAIL $*"; fail=$((fail+1)); }
t() { local name="$1"; shift; if "$@" >"$W/last.log" 2>&1; then ok "$name"; else bad "$name"; sed 's/^/       /' "$W/last.log" | head -20; fi; }
cd "$W/m"
echo "tagged" > docs/tagged.txt; echo "plain" > docs/plain.txt; echo "ro" > docs/ro.txt
xattr -w user.mx.test "hello-xattr" docs/tagged.txt
xattr -wx com.apple.metadata:_kMDItemUserTags 62706c6973743030a1015352656408090000000000000101000000000000000200000000000000000000000000000000000d docs/tagged.txt
xattr -w user.mx.ro "ro-attr" docs/ro.txt; chmod 444 docs/ro.txt
xattr -w user.mx.dir "dir-attr" docs
ditto -c -k --sequesterRsrc --keepParent docs "$W/ditto.zip"
bsdtar -czf "$W/mac.tgz" docs
t "ditto zip has __MACOSX" bash -c "unzip -l '$W/ditto.zip' | grep -q __MACOSX"
t "bsdtar tgz has ._ entries" bash -c "$MX l '$W/mac.tgz' | grep -q 'docs/\._tagged.txt'"
for a in ditto.zip mac.tgz; do
  o="$W/out-$a"; $MX x -q -y "$W/$a" -o "$o" >/dev/null 2>"$W/err.log" || { bad "$a extract"; cat "$W/err.log"; continue; }
  t "$a: xattr restored" bash -c "[ \"\$(xattr -p user.mx.test '$o/docs/tagged.txt')\" = hello-xattr ]"
  t "$a: Finder tag restored" xattr -p com.apple.metadata:_kMDItemUserTags "$o/docs/tagged.txt"
  t "$a: read-only file xattr" bash -c "[ \"\$(xattr -p user.mx.ro '$o/docs/ro.txt')\" = ro-attr ] && [ \$(stat -f %Lp '$o/docs/ro.txt') = 444 ]"
  [ $a = mac.tgz ] && t "$a: folder xattr" bash -c "[ \"\$(xattr -p user.mx.dir '$o/docs')\" = dir-attr ]"
  t "$a: no sidecar files left" bash -c "! find '$o' -name '._*' -o -name __MACOSX | grep -q ."
  t "$a: content intact" bash -c "[ \"\$(cat '$o/docs/tagged.txt')\" = tagged ]"
done
t "--keep-macosx extracts sidecars" bash -c "$MX x -q -y --keep-macosx '$W/mac.tgz' -o '$W/keep' && ls -a '$W/keep/docs' | grep -q '^\._tagged.txt$'"
echo "== quarantine"
Q='0083;65f00000;Safari;F2A3C2E4-1111-2222-3333-444455556666'
for a in ditto.zip mac.tgz; do
  cp "$W/$a" "$W/q-$a"; xattr -w com.apple.quarantine "$Q" "$W/q-$a"
  o="$W/qout-$a"; $MX x -q -y "$W/q-$a" -o "$o" >/dev/null 2>&1
  t "$a: quarantine on every item" python3 -I $HERE/qcheck.py "$o/docs" "$Q"
  t "$a: quarantine value from archive" bash -c "[ \"\$(xattr -p com.apple.quarantine '$o/docs/ro.txt')\" = '$Q' ]"
done
cd "$S/corpus"; $MX a -q -y "$W/q.7z" src; xattr -w com.apple.quarantine "$Q" "$W/q.7z"
$MX x -q -y "$W/q.7z" -o "$W/qout-7z"
t "7z: quarantine on files, dirs, symlinks" python3 -I $HERE/qcheck.py "$W/qout-7z/src" "$Q"
$MX x -q -y --no-quarantine "$W/q.7z" -o "$W/noq"
t "--no-quarantine" bash -c "! xattr -p com.apple.quarantine '$W/noq/src/hello.txt' 2>/dev/null"
echo; echo "passed $pass, failed $fail"
