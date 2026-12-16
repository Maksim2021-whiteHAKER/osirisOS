#!/usr/bin/env python3
# ============================================================
# makehdd.py - OSIRIS disk builder (Rust kernel, boot 15b)
#
# Finds everything by walking UP from this script's folder, so it
# works from any place inside the project tree:
#   - stage1.asm / stage2.asm: next to this script, or <bootloader>\boot\
#   - cp866_8x16.fnt: near stage2.asm, or <bootloader>\boot\
#   - mkofs.py, fsroot\:       in the bootloader folder (found on the way up)
#   - osiris-kernel\Cargo.toml + deploy.ps1: on the way up
# Output image: the folder named 'bootloader' above this script:
#   bootloader\build\x86_64\osiris.img
#   (fallback if there is no such folder: the folder with mkofs.py)
#
# Messages are pure ASCII on purpose (Windows console codepages).
# Keep buildHDD_rust.bat in the SAME folder as this file.
#
# 17b.1: step [5/6] now assembles ring3.bin into fsroot\ before
# mkofs (from ring3.asm next to this script / mkofs.py / bootloader
# root). The 17a/17b boot tests (16b t2, 17a t2) go RED without
# ring3.bin, and a cleaned fsroot used to lose it silently - the
# build now either refreshes it or dies with a clear message.
# ============================================================
import os, re, shutil, struct, subprocess, sys

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
GUARD = re.compile(rb"mov\s+bp\s*,\s*0x2020", re.I)   # 15b kread15 fix marker
IMG_SIZE_MB = 10
IMG_SECTORS = IMG_SIZE_MB * 2048
KERNEL_SECTOR = 16
KERNEL_MAX = 256 * 512       # deploy.ps1 limit: 128 KB
STAGE2_MAX = 15 * 512        # stage2 must fit sectors 1..15


def die(msg):
    print("[ERROR] " + msg)
    sys.exit(1)


def walk_up(start, rel_names, max_up=8):
    """First dir at or above 'start' containing ALL rel_names."""
    d = os.path.abspath(start)
    for _ in range(max_up + 1):
        if all(os.path.exists(os.path.join(d, n)) for n in rel_names):
            return d
        parent = os.path.dirname(d)
        if parent == d:
            return None
        d = parent
    return None


def which(tool):
    p = shutil.which(tool)
    if p is None:
        die(tool + " not found on PATH")
    return p


def run(cmd, cwd=None, label=None):
    r = subprocess.run(cmd, cwd=cwd)
    if r.returncode != 0:
        die((label or "command") + " failed (exit %d)" % r.returncode)


print("[0/6] Locating sources and tools...")
NASM = which("nasm")
CARGO = which("cargo")
PS = which("powershell")

# --- stage pair: prefer files next to this script, then <boot>\ pair going up
cand = []
if os.path.exists(os.path.join(SCRIPT_DIR, "stage1.asm")) and \
   os.path.exists(os.path.join(SCRIPT_DIR, "stage2.asm")):
    cand.append((SCRIPT_DIR,
                 os.path.join(SCRIPT_DIR, "stage1.asm"),
                 os.path.join(SCRIPT_DIR, "stage2.asm")))
broot = walk_up(SCRIPT_DIR, [os.path.join("boot", "stage1.asm"),
                             os.path.join("boot", "stage2.asm")])
if broot:
    cand.append((broot,
                 os.path.join(broot, "boot", "stage1.asm"),
                 os.path.join(broot, "boot", "stage2.asm")))
if not cand:
    die("stage1.asm / stage2.asm not found: put makehdd.py next to them, "
        "or into the bootloader folder that has boot\\stage1.asm")

bootroot = s1 = s2 = None
for root, a, b2 in cand:
    if GUARD.search(open(b2, "rb").read()):
        bootroot, s1, s2 = root, a, b2
        break
if bootroot is None:
    die("found stage2.asm but it is the OLD version - it must contain "
        "'mov bp, 0x2020' (the 15b kread15 fix). Searched: " +
        "; ".join(c[2] for c in cand))
print("  stage1: " + s1)
print("  stage2: " + s2)

# --- font
font = None
for d in (os.path.dirname(s2), os.path.join(bootroot, "boot"), bootroot):
    p = os.path.join(d, "cp866_8x16.fnt")
    if os.path.exists(p):
        font = p
        break
if font is None:
    die("cp866_8x16.fnt not found near stage2.asm or in boot\\")
print("  font:   " + font)

# --- mkofs.py + fsroot: their own walk up (independent of the stage dir)
mroot = walk_up(SCRIPT_DIR, ["mkofs.py", "fsroot"])
if mroot is None:
    die("mkofs.py + fsroot not found walking up from " + SCRIPT_DIR)
mkofs = os.path.join(mroot, "mkofs.py")
fsroot = os.path.join(mroot, "fsroot")
print("  mkofs:  " + mroot)

# --- kernel project
kroot = walk_up(SCRIPT_DIR, [os.path.join("osiris-kernel", "Cargo.toml")])
if kroot is None:
    die("osiris-kernel\\Cargo.toml not found walking up from " + SCRIPT_DIR)
KRNL_DIR = os.path.join(kroot, "osiris-kernel")
if not os.path.exists(os.path.join(KRNL_DIR, "deploy.ps1")):
    die("deploy.ps1 not found in " + KRNL_DIR)
print("  kernel: " + KRNL_DIR)

# --- output root: the folder named 'bootloader' above this script;
#     fallback: the folder where mkofs.py was found
blroot = None
d = os.path.abspath(SCRIPT_DIR)
for _ in range(9):
    if os.path.basename(d).lower() == "bootloader":
        blroot = d
        break
    parent = os.path.dirname(d)
    if parent == d:
        break
    d = parent
if blroot is None:
    blroot = mroot
BUILD_DIR = os.path.join(blroot, "build", "x86_64")
os.makedirs(BUILD_DIR, exist_ok=True)
print("  build:  " + BUILD_DIR)

# --- [1/6] stage1
print("[1/6] Compiling stage1...")
out1 = os.path.join(BUILD_DIR, "stage1.bin")
run([NASM, "-f", "bin", s1, "-o", out1], cwd=bootroot, label="stage1")
sz = os.path.getsize(out1)
if sz != 512:
    die("stage1.bin is %d bytes - must be exactly 512" % sz)
print("  stage1.bin = 512 bytes OK")

# --- [2/6] stage2
print("[2/6] Compiling stage2 - 64-bit, CP866 font...")
out2 = os.path.join(BUILD_DIR, "stage2.bin")

# nasm resolves incbin refs as: cwd and -I dirs + ref path. The source may
# reference files with a 'boot/' prefix while sitting flat next to this
# script (user layout) - stage unresolvable refs into BUILD_DIR and add
# it to the include list.
incdirs = [bootroot, os.path.dirname(s2)]
need_stage = []
for m in re.finditer(rb'(?i)incbin\s+"([^"]+)"', open(s2, "rb").read()):
    ref = m.group(1).decode("latin-1").replace("\\", "/")
    parts = tuple(p for p in ref.split("/") if p not in ("", "."))
    if any(os.path.exists(os.path.join(d, *parts)) for d in incdirs):
        continue
    base = parts[-1]
    src = None
    for d in (os.path.dirname(s2), os.path.join(bootroot, "boot"), bootroot):
        for name in (parts, (base,)):
            p = os.path.join(d, *name)
            if os.path.exists(p):
                src = p
                break
        if src:
            break
    if src is None:
        die("stage2 incbin target not found anywhere: " + ref)
    need_stage.append((src, ref))
for src, ref in need_stage:
    dst = os.path.join(BUILD_DIR, *ref.split("/"))
    if os.path.abspath(src) != os.path.abspath(dst):
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copy(src, dst)
incargs = ["-I" + d.replace(os.sep, "/") + "/" for d in incdirs]
if need_stage:
    incargs.append("-I" + BUILD_DIR.replace(os.sep, "/") + "/")
run([NASM, "-f", "bin", s2, "-o", out2] + incargs,
    cwd=bootroot, label="stage2")
sz = os.path.getsize(out2)
if sz > STAGE2_MAX:
    die("stage2.bin is %d bytes - must fit sectors 1..15 (max %d)" %
        (sz, STAGE2_MAX))
print("  stage2.bin = %d bytes OK (max %d)" % (sz, STAGE2_MAX))

# --- [3/6] kernel
print("[3/6] Building Rust kernel - cargo + deploy.ps1...")
run([CARGO, "build", "--release"], cwd=KRNL_DIR, label="cargo")
run([PS, "-ExecutionPolicy", "Bypass", "-File", "deploy.ps1"],
    cwd=KRNL_DIR, label="deploy.ps1")
kbin = os.path.join(KRNL_DIR, "osiris-kernel.bin")
if not os.path.exists(kbin):
    die("osiris-kernel.bin not produced by deploy.ps1 in " + KRNL_DIR)
ksz = os.path.getsize(kbin)
ksectors = (ksz + 511) // 512
if ksz > KERNEL_MAX:
    die("osiris-kernel.bin is %d bytes - max %d (256 sectors)" %
        (ksz, KERNEL_MAX))
print("  osiris-kernel.bin = %d bytes (%d sectors)" % (ksz, ksectors))

# --- [4/6] image
print("[4/6] Creating HDD image %d MB and writing boot chain..." % IMG_SIZE_MB)
IMG = os.path.join(BUILD_DIR, "osiris.img")
with open(IMG, "wb") as f:
    f.write(b"\x00" * (IMG_SECTORS * 512))
with open(IMG, "r+b") as img:
    img.write(open(out1, "rb").read())                              # sector 0
    img.seek(1 * 512)
    img.write(open(out2, "rb").read())                              # sectors 1-15
    img.seek(KERNEL_SECTOR * 512)
    img.write(open(kbin, "rb").read())                              # LBA 16
print("  stage1 -> sector 0, stage2 -> sectors 1-15, kernel -> LBA 16")

# --- [5/6] OFS + verify
print("[5/6] Writing OFS filesystem and verifying...")

# 17b.1: ring3.bin must be in fsroot - the 17a/17b boot tests
# (16b t2 "6 fajlov", 17a t2 "zapusk ring3.bin") go RED without it,
# and a cleaned/recreated fsroot loses it silently. Assemble it
# here, every build, so a stale fsroot can never ship a broken
# image again (17b incident: 5 fajlov, ring3=0, blocks 14-15 free).
ring3_src = None
for d in (SCRIPT_DIR, mroot, bootroot, os.path.dirname(bootroot)):
    p = os.path.join(d, "boot\\ring3.asm")
    if os.path.exists(p):
        ring3_src = p
        break
if ring3_src is None:
    up = walk_up(SCRIPT_DIR, ["ring3.asm"])
    if up:
        ring3_src = os.path.join(up, "ring3.asm")
if ring3_src is None:
    die("ring3.asm not found (looked next to makehdd.py, next to "
        "mkofs.py, in the bootloader folder and above). Stages 17a/"
        "17b need it: nasm -f bin ring3.asm -o fsroot\\ring3.bin")
run([NASM, "-f", "bin", ring3_src,
     "-o", os.path.join(fsroot, "ring3.bin")],
    cwd=os.path.dirname(ring3_src), label="ring3.asm")
print("  ring3.bin -> fsroot (from " + ring3_src + ")")

dvoe_src = None
for d in (SCRIPT_DIR, mroot, bootroot, os.path.dirname(bootroot)):
    p = os.path.join(d, "boot\\dvoe.asm")
    if os.path.exists(p):
        dvoe_src = p
        break
if dvoe_src is None:
    up = walk_up(SCRIPT_DIR, ["dvoe.asm"])
    if up:
        dvoe_src = os.path.join(up, "dvoe.asm")
if dvoe_src is None:
    die("dvoe.asm not found (looked next to makehdd.py, next to "
        "mkofs.py, in the bootloader folder and above). Stages 17a/"
        "17b need it: nasm -f bin dvoe.asm -o fsroot\\dvoe.bin")
run([NASM, "-f", "bin", dvoe_src,
     "-o", os.path.join(fsroot, "dvoe.bin")],
    cwd=os.path.dirname(dvoe_src), label="dvoe.asm")
print("  dvoe.bin -> fsroot (from " + dvoe_src + ")")

spin_src = None
for d in (SCRIPT_DIR, mroot, bootroot, os.path.dirname(bootroot)):
    p = os.path.join(d, "boot\\spin.asm")
    if os.path.exists(p):
        spin_src = p
        break
if spin_src is None:
    up = walk_up(SCRIPT_DIR, ["spin.asm"])
    if up:
        spin_src = os.path.join(up, "spin.asm")
if spin_src is None:
    die("spin.asm not found (looked next to makehdd.py, next to "
        "mkofs.py, in the bootloader folder and above). Stages 17a/"
        "17b need it: nasm -f bin spin.asm -o fsroot\\spin.bin")
run([NASM, "-f", "bin", spin_src,
     "-o", os.path.join(fsroot, "spin.bin")],
    cwd=os.path.dirname(spin_src), label="spin.asm")
print("  spin.bin -> fsroot (from " + spin_src + ")")

run([sys.executable, mkofs, IMG, fsroot, "--demo"], label="mkofs")
data = open(IMG, "rb").read(16 * 512 + 16)
sig = struct.unpack_from("<H", data, 510)[0]
if sig != 0xAA55:
    die("boot signature 55AA not found at byte 510")
print("  Boot signature OK")
hdr = data[16 * 512:16 * 512 + 16]
if hdr[0:4] != b"\x4f\x52\x49\x53":
    die("no OSIR header at LBA16 - kernel write went wrong "
        "(first bytes: %s)" % hdr[:8].hex(" "))
hsize = struct.unpack_from("<I", hdr, 4)[0]
hentry = struct.unpack_from("<Q", hdr, 8)[0]
if hsize != ksz:
    die("header size %d != osiris-kernel.bin size %d - deploy.ps1 patch failed?"
        % (hsize, ksz))
print("  OK: OSIR header at LBA16: size = %d (%d sectors), entry = 0x%X"
      % (hsize, ksectors, hentry))

# --- [6/6]
print("[6/6] Done.")
print()
print("========================================")
print("  BUILD SUCCESSFUL")
print("========================================")
print()
print("Output image: " + IMG)
print("To run:")
print("  qemu-system-x86_64 -drive file=%s,format=raw" % IMG)
