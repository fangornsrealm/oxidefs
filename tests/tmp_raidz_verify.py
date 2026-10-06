#!/usr/bin/env python3
"""Byte-exact simulation of OpenZFS scalar raidz math (vdev_raidz_math_impl.h +
vdev_raidz_math_scalar.c) to verify the C algorithm is self-consistent and to
cross-check coefficient formulas before porting to Rust.

Conventions (verified from C source):
  - row columns 0..L: parity P(=0)[,Q(=1)][,R(=2)], data from firstdc=nparity
  - Q = sum 2^(L-c) d_c,  R = sum 4^(L-c) d_c  (fold: q=2q+d, r=4r+d)
  - tgtidx = row column indexes of failed DATA columns (>= firstdc)
"""
import random, re, sys

# --- extract exact tables from the C source ---
src = open('../module/zfs/vdev_raidz_math_scalar.c').read()
def grab(name):
    m = re.search(name + r'\[256\][^=]*=\s*\{(.*?)\};', src, re.S)
    return [int(h, 16) for h in re.findall(r'0x[0-9a-fA-F]{2}', m.group(1))]

pow2 = grab('vdev_raidz_pow2')
log2 = grab('vdev_raidz_log2')
assert len(pow2) == 256 and len(log2) == 256
assert pow2[0] == 1 and pow2[1] == 2 and pow2[2] == 4 and pow2[8] == 0x1d
assert pow2[255] == pow2[0]  # order 255
for i in range(1, 255):
    assert pow2[log2[pow2[i]]] == pow2[i]

def gf_mul(a, b):
    if a == 0 or b == 0: return 0
    return pow2[(log2[a] + log2[b]) % 255]

def gf_div(a, b):
    if a == 0: return 0
    assert b != 0
    return pow2[(255 + log2[a] - log2[b]) % 255]

def gf_inv(a):
    assert a != 0
    return pow2[255 - log2[a]]

def gf_exp2(e): return pow2[e % 255]
def gf_exp4(e): return pow2[(2 * e) % 255]

def MUL2(v): return gf_mul(v, 2)
def MUL4(v): return gf_mul(v, 4)

# --- row model ---
class Row:
    def __init__(self, nparity, dcols, colsize=8):
        self.firstdc = nparity
        self.ncols = nparity + dcols
        self.L = self.ncols - 1
        self.data = {}          # row col -> [bytes]
        self.par = {}           # code idx (0=P,1=Q,2=R) -> [bytes]

def gen_p(rr):
    size = 8
    p = [0]*size
    for c in range(rr.firstdc, rr.ncols):
        d = rr.data[c]
        p = [p[i]^d[i] for i in range(size)]
    rr.par[0] = p

def gen_pq(rr):
    size = 8
    p = [0]*size; q = [0]*size
    # first data col copied into both
    d0 = rr.data[rr.firstdc]
    p = d0[:]; q = d0[:]
    for c in range(rr.firstdc+1, rr.ncols):
        d = rr.data[c]
        for i in range(size):
            p[i] ^= d[i]
            q[i] = MUL2(q[i]) ^ d[i]
    rr.par[0] = p; rr.par[1] = q

def gen_pqr(rr):
    size = 8
    p = [0]*size; q = [0]*size; r = [0]*size
    d0 = rr.data[rr.firstdc]
    p = d0[:]; q = d0[:]; r = d0[:]
    for c in range(rr.firstdc+1, rr.ncols):
        d = rr.data[c]
        for i in range(size):
            p[i] ^= d[i]
            q[i] = MUL2(q[i]) ^ d[i]
            r[i] = MUL4(r[i]) ^ d[i]
    rr.par[0] = p; rr.par[1] = q; rr.par[2] = r

GEN = {1: gen_p, 2: gen_pq, 3: gen_pqr}

# --- reconstruction, transcribed byte-by-byte from vdev_raidz_math_impl.h ---
def rec_q_coeff(rr, x):
    ncols = rr.ncols
    return gf_exp2(255 - (ncols - x - 1))

def rec_r_coeff(rr, x):
    ncols = rr.ncols
    return gf_exp4(255 - (ncols - x - 1))

def rec_pq_coeff(rr, x, y):
    ncols = rr.ncols
    a = gf_exp2(x + 255 - y)
    b = gf_exp2(255 - (ncols - x - 1))
    e = a ^ 1
    return gf_div(a, e), gf_div(b, e)

def rec_pr_coeff(rr, x, y):
    ncols = rr.ncols
    a = gf_exp4(x + 255 - y)
    b = gf_exp4(255 - (ncols - x - 1))
    e = a ^ 1
    return gf_div(a, e), gf_div(b, e)

def rec_qr_coeff(rr, x, y):
    ncols = rr.ncols
    nx = gf_exp2(ncols - x - 1)
    ny = gf_exp2(ncols - y - 1)
    nxxy = gf_mul(gf_mul(nx, nx), ny)
    nxyy = gf_mul(gf_mul(nx, ny), ny)
    d = nxxy ^ nxyy
    return ny, gf_div(ny, d), nx, gf_div(nx, d)

def rec_pqr_coeff(rr, x, y, z):
    ncols = rr.ncols
    nx = gf_exp2(ncols - x - 1)
    ny = gf_exp2(ncols - y - 1)
    nz = gf_exp2(ncols - z - 1)
    nxx = gf_exp4(ncols - x - 1)
    nyy = gf_exp4(ncols - y - 1)
    nzz = gf_exp4(ncols - z - 1)
    nyyz = gf_mul(gf_mul(ny, nz), ny)
    nyzz = gf_mul(nzz, ny)
    xd = gf_mul(nxx, ny) ^ gf_mul(nx, nyy) ^ nyyz ^ \
         gf_mul(nxx, nz) ^ gf_mul(nzz, nx) ^ nyzz
    yd = gf_inv(ny ^ nz)
    return (gf_div(nyyz ^ nyzz, xd), gf_div(nyy ^ nzz, xd), gf_div(ny ^ nz, xd),
            nx, gf_mul(nz, yd), yd)

def rec_p(rr, x):
    size = 8
    xbuf = [0]*size
    for c in range(rr.firstdc, rr.ncols):
        if c == x: continue
        d = rr.data[c]
        xbuf = [xbuf[i]^d[i] for i in range(size)]
    P = rr.par[0]
    return [xbuf[i]^P[i] for i in range(size)]

def rec_q(rr, x):
    size = 8
    fd = rr.firstdc
    if fd != x:
        xbuf = rr.data[fd][:]
    else:
        xbuf = [0]*size
    for c in range(fd+1, rr.ncols):
        if c == x:
            xbuf = [MUL2(v) for v in xbuf]
        else:
            d = rr.data[c]
            xbuf = [MUL2(xbuf[i]) ^ d[i] for i in range(size)]
    Q = rr.par[1]
    xbuf = [xbuf[i]^Q[i] for i in range(size)]
    coef = rec_q_coeff(rr, x)
    return [gf_mul(v, coef) for v in xbuf]

def rec_r(rr, x):
    size = 8
    fd = rr.firstdc
    if fd != x:
        xbuf = rr.data[fd][:]
    else:
        xbuf = [0]*size
    for c in range(fd+1, rr.ncols):
        if c == x:
            xbuf = [MUL4(v) for v in xbuf]
        else:
            d = rr.data[c]
            xbuf = [MUL4(xbuf[i]) ^ d[i] for i in range(size)]
    R = rr.par[2]
    xbuf = [xbuf[i]^R[i] for i in range(size)]
    coef = rec_r_coeff(rr, x)
    return [gf_mul(v, coef) for v in xbuf]

def rec_pq(rr, x, y):
    size = 8
    fd = rr.firstdc
    if fd not in (x, y):
        xbuf = rr.data[fd][:]; ybuf = rr.data[fd][:]
    else:
        xbuf = [0]*size; ybuf = [0]*size
    for c in range(fd+1, rr.ncols):
        if c in (x, y):
            ybuf = [MUL2(v) for v in ybuf]
        else:
            d = rr.data[c]
            xbuf = [xbuf[i]^d[i] for i in range(size)]
            ybuf = [MUL2(ybuf[i]) ^ d[i] for i in range(size)]
    P, Q = rr.par[0], rr.par[1]
    # rec_pq_abd (XOR_ACC(src,acc): acc ^= src):
    # P' = P ^ Pxy ; Q' = Q ^ Qxy
    # X = Xc*P' + Yc*Q' ; Y = P' + X
    Xc, Yc = rec_pq_coeff(rr, x, y)
    Pp = [P[i]^xbuf[i] for i in range(size)]
    Qp = [Q[i]^ybuf[i] for i in range(size)]
    X = [gf_mul(Xc, Pp[i]) ^ gf_mul(Yc, Qp[i]) for i in range(size)]
    Y = [Pp[i] ^ X[i] for i in range(size)]
    return X, Y

def rec_pr(rr, x, y):
    size = 8
    fd = rr.firstdc
    if fd not in (x, y):
        xbuf = rr.data[fd][:]; ybuf = rr.data[fd][:]
    else:
        xbuf = [0]*size; ybuf = [0]*size
    for c in range(fd+1, rr.ncols):
        if c in (x, y):
            ybuf = [MUL4(v) for v in ybuf]
        else:
            d = rr.data[c]
            xbuf = [xbuf[i]^d[i] for i in range(size)]
            ybuf = [MUL4(ybuf[i]) ^ d[i] for i in range(size)]
    Xc, Yc = rec_pr_coeff(rr, x, y)
    Pp = [rr.par[0][i]^xbuf[i] for i in range(size)]
    Rp = [rr.par[2][i]^ybuf[i] for i in range(size)]
    X = [gf_mul(Xc, Pp[i]) ^ gf_mul(Yc, Rp[i]) for i in range(size)]
    Y = [Pp[i] ^ X[i] for i in range(size)]
    return X, Y

def rec_qr(rr, x, y):
    size = 8
    fd = rr.firstdc
    if fd not in (x, y):
        xbuf = rr.data[fd][:]; ybuf = rr.data[fd][:]
    else:
        xbuf = [0]*size; ybuf = [0]*size
    for c in range(fd+1, rr.ncols):
        if c in (x, y):
            xbuf = [MUL2(v) for v in xbuf]
            ybuf = [MUL4(v) for v in ybuf]
        else:
            d = rr.data[c]
            xbuf = [MUL2(xbuf[i]) ^ d[i] for i in range(size)]
            ybuf = [MUL4(ybuf[i]) ^ d[i] for i in range(size)]
    Q, R = rr.par[1], rr.par[2]
    Qp = [Q[i]^xbuf[i] for i in range(size)]
    Rp = [R[i]^ybuf[i] for i in range(size)]
    XQ, Xc, YQ, Yc = rec_qr_coeff(rr, x, y)
    # C: X = Xc*(XQ*Q' + R') ; Y = Yc*(YQ*Q' + R')
    X = [gf_mul(XQ, Qp[i]) ^ Rp[i] for i in range(size)]
    X = [gf_mul(Xc, v) for v in X]
    Y = [gf_mul(YQ, Qp[i]) ^ Rp[i] for i in range(size)]
    Y = [gf_mul(Yc, v) for v in Y]
    return X, Y

def rec_pqr(rr, x, y, z):
    size = 8
    fd = rr.firstdc
    if fd not in (x, y, z):
        xbuf = rr.data[fd][:]; ybuf = rr.data[fd][:]; zbuf = rr.data[fd][:]
    else:
        xbuf = [0]*size; ybuf = [0]*size; zbuf = [0]*size
    for c in range(fd+1, rr.ncols):
        if c in (x, y, z):
            xbuf = xbuf  # P identity
            ybuf = [MUL2(v) for v in ybuf]
            zbuf = [MUL4(v) for v in zbuf]
        else:
            d = rr.data[c]
            xbuf = [xbuf[i]^d[i] for i in range(size)]
            ybuf = [MUL2(ybuf[i]) ^ d[i] for i in range(size)]
            zbuf = [MUL4(zbuf[i]) ^ d[i] for i in range(size)]
    P, Q, R = rr.par[0], rr.par[1], rr.par[2]
    Pp = [P[i]^xbuf[i] for i in range(size)]
    Qp = [Q[i]^ybuf[i] for i in range(size)]
    Rp = [R[i]^zbuf[i] for i in range(size)]
    XP, XQ, XR, YU, YP, YQ = rec_pqr_coeff(rr, x, y, z)
    # C raidz_rec_pqr_abd, following macro semantics exactly:
    #   LOAD/XOR_ACC -> X=P', Y=Q', Z=R'  (syndromes)
    #   X  = XP*P' + XQ*Q' + XR*R'                       (d_x)
    #   Pyz= P' + X ; Qyz = Q' + YU*X
    #   Y  = YP*Pyz + YQ*Qyz                             (d_y)
    #   Z  = Pyz + Y                                     (d_z)
    X = [gf_mul(XP, Pp[i]) ^ gf_mul(XQ, Qp[i]) ^ gf_mul(XR, Rp[i])
         for i in range(size)]                       # = d_x
    Pyz = [Pp[i] ^ X[i] for i in range(size)]         # = d_y + d_z
    Qyz = [Qp[i] ^ gf_mul(YU, X[i]) for i in range(size)]
    Y = [gf_mul(YP, Pyz[i]) ^ gf_mul(YQ, Qyz[i])
         for i in range(size)]                       # = d_y
    Z = [Pyz[i] ^ Y[i] for i in range(size)]          # = d_z
    return X, Y, Z

REC1 = {0: lambda rr,x: [rec_p(rr,x), None, None],
        1: lambda rr,x: [rec_q(rr,x), None, None],
        2: lambda rr,x: [rec_r(rr,x), None, None]}

def check(name, nparity, dcols, failed, recfn, seed):
    random.seed(seed)
    rr = Row(nparity, dcols)
    for c in range(rr.firstdc, rr.ncols):
        rr.data[c] = [random.randrange(256) for _ in range(8)]
    GEN[nparity](rr)
    true = [rr.data[c] for c in failed]
    res = recfn(rr, *failed)
    if isinstance(res, tuple):
        ok = list(res) == true
    else:
        ok = res == true[0]
    return ok, f"{name} nparity={nparity} dcols={dcols} failed={failed}"

tests = 0
bad = []

def run(name, nparity, dcols, failed, recfn, seeds=20):
    global tests
    for seed in range(seeds):
        tests += 1
        ok, label = check(name, nparity, dcols, failed, recfn, seed*131+7)
        if not ok:
            bad.append(label)

# parity 1: single failure via P
for dcols in range(2, 6):
    for x in range(1, 1+dcols):
        run('rec_p', 1, dcols, [x], lambda rr, x: rec_p(rr, x))
# parity 2: single via P and via Q; double via PQ
for dcols in range(2, 6):
    dc = list(range(2, 2+dcols))
    for x in dc:
        run('rec_p', 2, dcols, [x], lambda rr, x: rec_p(rr, x))
        run('rec_q', 2, dcols, [x], lambda rr, x: rec_q(rr, x))
    for i in range(len(dc)):
        for j in range(i+1, len(dc)):
            run('rec_pq', 2, dcols, [dc[i], dc[j]],
                lambda rr, x, y: rec_pq(rr, x, y))
# parity 3: single via P/Q/R; double via PQ/PR/QR; triple via PQR
for dcols in range(3, 6):
    dc = list(range(3, 3+dcols))
    for x in dc:
        run('rec_p', 3, dcols, [x], lambda rr, x: rec_p(rr, x))
        run('rec_q', 3, dcols, [x], lambda rr, x: rec_q(rr, x))
        run('rec_r', 3, dcols, [x], lambda rr, x: rec_r(rr, x))
    for i in range(len(dc)):
        for j in range(i+1, len(dc)):
            run('rec_pq', 3, dcols, [dc[i], dc[j]],
                lambda rr, x, y: rec_pq(rr, x, y))
            run('rec_pr', 3, dcols, [dc[i], dc[j]],
                lambda rr, x, y: rec_pr(rr, x, y))
            run('rec_qr', 3, dcols, [dc[i], dc[j]],
                lambda rr, x, y: rec_qr(rr, x, y))
    for i in range(len(dc)):
        for j in range(i+1, len(dc)):
            for k in range(j+1, len(dc)):
                run('rec_pqr', 3, dcols, [dc[i], dc[j], dc[k]],
                    lambda rr, x, y, z: rec_pqr(rr, x, y, z))

print(f"tests={tests} failures={len(bad)}")
for b in bad[:20]:
    print("  FAIL", b)
