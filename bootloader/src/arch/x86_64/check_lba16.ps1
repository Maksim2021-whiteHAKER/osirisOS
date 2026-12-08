# ============================================================
# check_lba16.ps1 - what is actually at LBA 16 (sector 17) of the disk image?
#
# Usage:  powershell -ExecutionPolicy Bypass -File .\check_lba16.ps1 <path-to-image>
#
# Expected at LBA16: magic bytes 4F 52 49 53 ("OSIR" as u32 LE),
#                     size (u32 LE) = full osiris-kernel.bin length,
#                     entry (u64 LE) = kernel _start (0x20670 in the current build).
# NOTE: ASCII-only on purpose (Windows PowerShell 5.1 + cp1251 issue).
# ============================================================

param([string]$Image = ".\osiris.img")
$ErrorActionPreference = "Stop"
if (-not (Test-Path $Image)) {
    Write-Host "ERROR: image not found: $Image" -ForegroundColor Red
    exit 1
}
$b = [System.IO.File]::ReadAllBytes($Image)
$o = 16 * 512
if ($b.Length -lt ($o + 16)) {
    Write-Host "ERROR: image too small: $($b.Length) bytes" -ForegroundColor Red
    exit 1
}
$hex = ($b[$o..($o + 15)] | ForEach-Object { $_.ToString("X2") }) -join " "
Write-Host "LBA16 first 16 bytes: $hex"
$magic = [System.Text.Encoding]::ASCII.GetString($b, $o, 4)
if ($magic -ne "ORIS") {
    Write-Host "BAD: no OSIR header at LBA16 (must start with 4F 52 49 53)." -ForegroundColor Red
    Write-Host "Causes: kernel not written yet / old header-less kernel.bin / off-by-one sector." -ForegroundColor Red
    exit 1
}
$size    = [System.BitConverter]::ToUInt32($b, $o + 4)
$entry   = [System.BitConverter]::ToUInt64($b, $o + 8)
$sectors = [Math]::Ceiling($size / 512.0)
Write-Host ("OK: OSIR header at LBA16: size = {0} bytes ({1} sectors), entry = 0x{2:X}" -f $size, $sectors, $entry) -ForegroundColor Green
Write-Host "Current build reference: size 8844 (18 sectors), entry 0x20670."
