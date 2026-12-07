import os, sys, random
root = sys.argv[1]
os.makedirs(root, exist_ok=True)
def w(rel, data, mode=None):
    p = os.path.join(root, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, 'wb') as f: f.write(data)
    if mode is not None: os.chmod(p, mode)
w('hello.txt', b'hello world\n')
w('empty.bin', b'')
os.makedirs(os.path.join(root, 'emptydir'), exist_ok=True)
w('nested/deep/a/b/c.txt', b'deep file\n' * 100)
w('unicode/Ünïcødé 文件 \U0001F389.txt', 'café — 日本語\n'.encode())
w('with spaces/a file (1).txt', b'spaces\n')
rnd = random.Random(42)
w('random.bin', rnd.randbytes(3 * 1024 * 1024 + 123))
lines = []
words = ['alpha','beta','gamma','delta','epsilon','zeta','eta','theta','iota','kappa','lambda','mu']
for i in range(600000):
    lines.append(f"{i:08d} {rnd.choice(words)} {rnd.choice(words)} value={rnd.randint(0, 99999)} status={'OK' if rnd.random() < 0.9 else 'FAIL'}\n")
w('logs/server.log', ''.join(lines).encode())
w('exec.sh', b'#!/bin/sh\necho hi\n', 0o755)
w('readonly.txt', b'ro\n', 0o444)
w('.DS_Store', b'\0\0\0\1Bud1junk')
w('nested/._c.txt', b'appledouble junk')
for i in range(300):
    w(f'many/file{i:04d}.txt', (f'file number {i}\n' * (i % 50 + 1)).encode())
os.symlink('hello.txt', os.path.join(root, 'link-to-hello'))
os.symlink('nested', os.path.join(root, 'link-to-dir'))
os.symlink('../hello.txt', os.path.join(root, 'nested/uplink'))
# fixed mtimes on everything (files, links, dirs bottom-up)
t = 1_700_000_000
for dp, dns, fns in os.walk(root, topdown=False):
    for n in fns + dns:
        p = os.path.join(dp, n)
        os.utime(p, (t, t), follow_symlinks=False)
os.utime(root, (t, t))
print("corpus ready:", root)
