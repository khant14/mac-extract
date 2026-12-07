"""Print every path under root (incl. symlinks) lacking com.apple.quarantine; exit 1 if any, or if expected value differs."""
import os, sys, ctypes
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
libc.getxattr.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_uint32, ctypes.c_int]
libc.getxattr.restype = ctypes.c_ssize_t
def getq(path):
    buf = ctypes.create_string_buffer(4096)
    n = libc.getxattr(os.fsencode(path), b"com.apple.quarantine", buf, 4096, 0, 1)  # XATTR_NOFOLLOW
    if n < 0: raise OSError(ctypes.get_errno(), "no xattr")
    return buf.raw[:n]
root, want = sys.argv[1], (sys.argv[2].encode() if len(sys.argv) > 2 else None)
bad = []
n = 0
for dp, dns, fns in os.walk(root):
    for p in [dp] + [os.path.join(dp, x) for x in dns + fns]:
        if p == dp and dp != root and False: pass
        n += 1
        try:
            v = getq(p)
            if want is not None and v != want: bad.append(f"{p}: {v!r}")
        except OSError:
            bad.append(p)
for b in bad[:20]: print("missing/wrong:", b)
print(f"checked {n} paths, {len(bad)} bad")
sys.exit(1 if bad else 0)
