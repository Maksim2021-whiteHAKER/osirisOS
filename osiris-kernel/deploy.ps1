# ============================================================
# deploy.ps1 - stage 15b: build osiris-kernel.bin for the OSIRIS bootloader
#
# Where to put:  D:\OperationSystem\osiris\osirisOS\osiris-kernel\deploy.ps1
#                (next to Cargo.toml; if target/ is one level up, it will
#                 find it there too)
# How to run:    powershell -ExecutionPolicy Bypass -File .\deploy.ps1
#                (or .\deploy.ps1 in an allowed PowerShell session)
#
# What it does:
#   1) finds the fresh kernel ELF in target\<triple>\release\
#   2) rust-objcopy -O binary  ->  osiris-kernel.bin
#   3) checks the "OSIR" magic and patches the size field in the header
#      (offset 4, u32 little-endian) = full .bin file size
#   4) prints entry_point and sector count for a sanity check
#
# NOTE: every comment and message here is ASCII-only ON PURPOSE.
#       Windows PowerShell 5.1 reads BOM-less .ps1 files in the system
#       ANSI codepage (cp1251 on Russian Windows). UTF-8 Cyrillic turns
#       into mojibake and can even break string parsing. Pure ASCII is
#       immune to any codepage.
# ============================================================

$ErrorActionPreference = "Stop"
$crate = "osiris-kernel"

# --- 1) find the kernel ELF ---
$roots = @(".\target", "..\target")
$candidates = @()
foreach ($r in $roots) {
    if (Test-Path $r) {
        $candidates += Get-ChildItem -Path $r -Recurse -File -Filter "$crate*" -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -notmatch "\\deps\\|\\incremental\\|\.d$|\.exe$|\.pdb$|\.rlib$|\.rmeta$|\.bin$" }
    }
}
$elf = $candidates | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $elf) {
    Write-Host "ERROR: $crate (ELF) not found in target - run 'cargo build --release' first" -ForegroundColor Red
    exit 1
}
Write-Host "ELF: $($elf.FullName)"

# --- 2) ELF -> flat binary ---
$objcopy = $null
foreach ($name in @("rust-objcopy", "llvm-objcopy")) {
    $cmd = Get-Command $name -ErrorAction SilentlyContinue
    if ($cmd) { $objcopy = $cmd.Source; break }
}
if (-not $objcopy) {
    Write-Host "ERROR: rust-objcopy / llvm-objcopy not found in PATH." -ForegroundColor Red
    Write-Host "Install one of:" -ForegroundColor Red
    Write-Host "  cargo install cargo-binutils" -ForegroundColor Red
    Write-Host "  rustup component add llvm-tools-preview" -ForegroundColor Red
    exit 1
}
Write-Host "objcopy: $objcopy"

$bin = Join-Path (Get-Location) "osiris-kernel.bin"
& $objcopy -O binary $elf.FullName $bin
if ($LASTEXITCODE -ne 0) {
    Write-Host "ERROR: objcopy exited with code $LASTEXITCODE" -ForegroundColor Red
    exit 1
}

# --- 3) check magic + patch size (offset 4, u32 LE) = full file size ---
$bytes = [System.IO.File]::ReadAllBytes($bin)
if ($bytes.Length -lt 16) {
    Write-Host "ERROR: image is smaller than 16 bytes - no .header? Check linker.ld" -ForegroundColor Red
    exit 1
}
$magic = [System.Text.Encoding]::ASCII.GetString($bytes, 0, 4)
# OSIR magic is stored as u32 little-endian 0x5349524F, so the FILE BYTES
# are 4F 52 49 53 (which reads as ASCII "ORIS") - same compare stage2 does.
if ($magic -ne "ORIS") {
    Write-Host ("ERROR: header magic bytes = {0:X2} {1:X2} {2:X2} {3:X2} instead of 4F 52 49 53." -f $bytes[0], $bytes[1], $bytes[2], $bytes[3]) -ForegroundColor Red
    Write-Host "The kernel is linked without .header at 0x20000 - linker.ld + HEADER patch needed." -ForegroundColor Red
    exit 1
}
$sizeBytes = [System.BitConverter]::GetBytes([UInt32]$bytes.Length)
$bytes[4] = $sizeBytes[0]
$bytes[5] = $sizeBytes[1]
$bytes[6] = $sizeBytes[2]
$bytes[7] = $sizeBytes[3]
[System.IO.File]::WriteAllBytes($bin, $bytes)

# --- 4) final report ---
$entry   = [System.BitConverter]::ToUInt64($bytes, 8)
$sectors = [Math]::Ceiling($bytes.Length / 512.0)
Write-Host ("OK: osiris-kernel.bin = {0} bytes ({1} sectors), magic OSIR, entry = 0x{2:X}" -f $bytes.Length, $sectors, $entry) -ForegroundColor Green
if ($sectors -gt 256) {
    Write-Host "WARNING: more than 256 sectors - kread15 will reject this image (128 KB limit)" -ForegroundColor Yellow
}
Write-Host "Next: write osiris-kernel.bin to disk at LBA 16 (sector 17). Disk layout unchanged."
