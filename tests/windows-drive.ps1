# Checks a mounted share on Windows. Run it in Windows PowerShell:
#   tests\windows-drive.ps1 -Farfold <farfold.exe> -Address <share> [-Drive F]
# Without -Farfold, it checks the drive that the service has open.
# The share needs: small\file1.dat to file1000.dat (8192 bytes each), and big.bin. -BigHash is its SHA-256.
param([string]$Farfold, [string]$Address, [string]$Drive = 'F', [string]$BigHash)
$ProgressPreference = 'SilentlyContinue'
$script:bad = 0
function Check($what, $ok) { if (-not $ok) { $script:bad++ }; "$(if ($ok) {'ok  '} else {'FAIL'}) $what" }
$root = "${Drive}:\"
if ($Farfold -and [IO.Directory]::Exists($root)) { throw "$root is in use" }
$out = [IO.Path]::GetTempFileName(); $err = [IO.Path]::GetTempFileName()
if ($Farfold) { $p = Start-Process $Farfold -ArgumentList 'mount', $Address, "${Drive}:" -PassThru -WindowStyle Hidden -RedirectStandardOutput $out -RedirectStandardError $err }
try {
    for ($i = 0; $i -lt 50 -and -not [IO.Directory]::Exists($root); $i++) { Start-Sleep -Milliseconds 100 }
    Check 'the drive opens' ([IO.Directory]::Exists($root))
    # A second listing within one second gets its start from the cache of Windows.
    foreach ($n in 1..3) {
        Check "Get-ChildItem gives 1000 files, time $n" (@(Get-ChildItem "${root}small").Count -eq 1000)
        Check "GetFiles gives 1000 files, time $n" ([IO.Directory]::GetFiles("${root}small").Count -eq 1000)
        Check "dir gives 1000 files, time $n" (@(cmd /c "dir /b ${root}small").Count -eq 1000)
    }
    Start-Sleep 2
    Check 'dir after a wait' (@(cmd /c "dir /b ${root}small").Count -eq 1000)
    $t = Measure-Command { $s = 0; foreach ($f in [IO.Directory]::GetFiles("${root}small")) { $s += [IO.File]::ReadAllBytes($f).Length } }
    Check "1000 small files read in $([int]$t.TotalMilliseconds) ms" ($s -eq 8192000)
    Check 'names ignore case' ([IO.File]::Exists("${root}SMALL\FILE7.DAT"))
    Check 'a missing file is missing' (-not [IO.File]::Exists("${root}small\none.dat"))
    if ($BigHash) {
        $t = Measure-Command { $h = (Get-FileHash "${root}big.bin").Hash }
        Check "big.bin has the right bytes, $([int]$t.TotalMilliseconds) ms" ($h -eq $BigHash)
    }
    foreach ($w in @(
            @('create', { [IO.File]::WriteAllText("${root}new.txt", 'x') }),
            @('overwrite', { [IO.File]::WriteAllText("${root}small\file1.dat", 'x') }),
            @('rename', { [IO.File]::Move("${root}small\file1.dat", "${root}small\other.dat") }),
            @('delete', { [IO.File]::Delete("${root}small\file1.dat") }),
            @('new folder', { [void][IO.Directory]::CreateDirectory("${root}newdir") }))) {
        $refused = $false; try { & $w[1] } catch { $refused = $true }
        Check "$($w[0]) is refused" $refused
    }
    Check 'nothing changed' ([IO.FileInfo]::new("${root}small\file1.dat").Length -eq 8192)
}
finally {
    if ($Farfold) {
    if (-not $p.HasExited) { Stop-Process -Id $p.Id }
    Start-Sleep 1
    Check 'the drive closes' (-not [IO.Directory]::Exists($root))
    }
    Get-Content $out, $err | Select-Object -Last 5
    Remove-Item $out, $err
}
"$script:bad failed"
exit $script:bad
