"""Compare two trees by lstat kind, content, symlink target, permission bits, mtime (1 s)."""
import os, sys, hashlib, stat, unicodedata
JUNK = {'.DS_Store'}
def walk(root, skip_junk):
    out = {}
    for dp, dns, fns in os.walk(root):
        for n in dns + fns:
            p = os.path.join(dp, n)
            rel = unicodedata.normalize('NFC', os.path.relpath(p, root))
            if skip_junk and (n in JUNK or n.startswith('._')):
                continue
            st = os.lstat(p)
            if stat.S_ISLNK(st.st_mode):
                out[rel] = ('link', os.readlink(p), None, int(st.st_mtime))
            elif stat.S_ISDIR(st.st_mode):
                out[rel] = ('dir', None, None, int(st.st_mtime))
            else:
                h = hashlib.sha256(open(p, 'rb').read()).hexdigest()
                out[rel] = ('file', h, st.st_mode & 0o777, int(st.st_mtime))
    return out
def main():
    a, b = sys.argv[1], sys.argv[2]
    flags = set(sys.argv[3:])
    A, B = walk(a, True), walk(b, 'junkboth' in flags)
    errs = []
    for k in sorted(set(A) | set(B)):
        if k not in B:
            if 'nolinks' in flags and A[k][0] == 'link': continue
            errs.append(f"missing in output: {k}"); continue
        if k not in A: errs.append(f"extra in output: {k} {B[k][0]}"); continue
        ka, kb = A[k], B[k]
        if ka[0] != kb[0]: errs.append(f"kind {k}: {ka[0]} vs {kb[0]}"); continue
        if ka[1] != kb[1]: errs.append(f"content/target {k}")
        if ka[0] == 'file' and 'nomode' not in flags and ka[2] != kb[2]:
            errs.append(f"mode {k}: {oct(ka[2])} vs {oct(kb[2])}")
        if ka[0] != 'dir' and 'notime' not in flags and not (ka[0] == 'link' and 'nolinktime' in flags) and abs(ka[3] - kb[3]) > 1:
            errs.append(f"mtime {k}: {ka[3]} vs {kb[3]}")
        if ka[0] == 'dir' and 'dirtime' in flags and abs(ka[3] - kb[3]) > 1:
            errs.append(f"dir mtime {k}: {ka[3]} vs {kb[3]}")
    if errs:
        print(f"DIFF ({len(errs)}):"); [print("   ", e) for e in errs[:25]]; sys.exit(1)
    print(f"identical ({len(A)} items)")
main()
