# Checks writing on a drive or folder that farfold has open on Windows. It works in a new folder, and removes it.
#   tests\windows-write.ps1 -At F:\
param([string]$At = 'F:\')
$ProgressPreference = 'SilentlyContinue'; $ErrorActionPreference = 'Stop'
$script:bad = 0
function Check($what, $test) {
    try { $ok = & $test } catch { $ok = $false; $what += "  [$($_.Exception.Message)]" }
    if ($ok -ne $true) { $script:bad++ }
    "$(if ($ok -eq $true) {'ok  '} else {'FAIL'}) $what"
}
$d = Join-Path $At ("write-test-" + [guid]::NewGuid().ToString('N').Substring(0, 8)); $l = Join-Path $env:TEMP (Split-Path $d -Leaf)
[void][IO.Directory]::CreateDirectory($d); [void][IO.Directory]::CreateDirectory($l)
$rnd = New-Object byte[] 40000000; (New-Object Random 7).NextBytes($rnd); [IO.File]::WriteAllBytes("$l\big", $rnd)
function Same($a, $b) { (Get-FileHash $a).Hash -eq (Get-FileHash $b).Hash }
try {
    Check 'write and read text' { [IO.File]::WriteAllText("$d\a.txt", 'one'); [IO.File]::ReadAllText("$d\a.txt") -eq 'one' }
    Check 'append' { [IO.File]::AppendAllText("$d\a.txt", 'two'); [IO.File]::ReadAllText("$d\a.txt") -eq 'onetwo' }
    Check 'shorter content' { [IO.File]::WriteAllText("$d\a.txt", 'x'); (Get-Item "$d\a.txt").Length -eq 1 }
    Check 'Copy-Item, 40 MB' { Copy-Item "$l\big" "$d\big"; Same "$l\big" "$d\big" }
    Check 'the copy keeps the time' { [Math]::Abs(((Get-Item "$l\big").LastWriteTimeUtc - (Get-Item "$d\big").LastWriteTimeUtc).TotalMilliseconds) -lt 1 }
    Check 'copy on the drive' { Copy-Item "$d\big" "$d\big2"; Same "$l\big" "$d\big2" }
    Check 'robocopy of a tree' {
        [void][IO.Directory]::CreateDirectory("$l\tree\sub"); 1..200 | % { [IO.File]::WriteAllText("$l\tree\sub\f$_", "file $_") }
        robocopy "$l\tree" "$d\tree" /E /NFL /NDL /NJH /NJS /R:0 | Out-Null
        ($LASTEXITCODE -lt 8) -and @(Get-ChildItem "$d\tree\sub").Count -eq 200 -and [IO.File]::ReadAllText("$d\tree\sub\f77") -eq 'file 77'
    }
    Check 'robocopy finds no difference after it' { robocopy "$l\tree" "$d\tree" /E /NFL /NDL /NJH /NJS /R:0 | Out-Null; $LASTEXITCODE -eq 0 }
    Check 'rename a file' { [IO.File]::Move("$d\a.txt", "$d\b.txt"); [IO.File]::Exists("$d\b.txt") -and -not [IO.File]::Exists("$d\a.txt") }
    Check 'rename changes only the case' { Rename-Item "$d\b.txt" 'B.TXT'; [IO.Directory]::GetFiles($d, 'b.txt')[0] -clike '*B.TXT' }
    Check 'rename a folder with files' { [IO.Directory]::Move("$d\tree", "$d\wood"); [IO.File]::ReadAllText("$d\wood\sub\f5") -eq 'file 5' }
    Check 'a rename does not replace' { [IO.File]::WriteAllText("$d\c", 'c'); try { [IO.File]::Move("$d\c", "$d\B.TXT"); $false } catch { [IO.File]::Exists("$d\c") } }
    Check 'save as Office does it: File.Replace' {
        [IO.File]::WriteAllText("$d\doc", 'old'); [IO.File]::WriteAllText("$d\doc.tmp", 'new'); [IO.File]::Replace("$d\doc.tmp", "$d\doc", "$d\doc.bak")
        [IO.File]::ReadAllText("$d\doc") -eq 'new' -and [IO.File]::ReadAllText("$d\doc.bak") -eq 'old'
    }
    Check 'change bytes in the middle' {
        $f = [IO.File]::Open("$d\big2", 'Open', 'ReadWrite'); [void]$f.Seek(20000000, 'Begin'); $f.Write([byte[]](1, 2, 3), 0, 3); $f.Flush($true)
        [void]$f.Seek(19999999, 'Begin'); $b = New-Object byte[] 5; [void]$f.Read($b, 0, 5); $f.Close()
        ($b[1] -eq 1 -and $b[3] -eq 3 -and $b[0] -eq $rnd[19999999] -and $b[4] -eq $rnd[20000003]) -and (Get-Item "$d\big2").Length -eq 40000000
    }
    Check 'set the length' { $f = [IO.File]::Open("$d\len", 'Create'); $f.SetLength(100000); $f.Close(); $f = [IO.File]::Open("$d\len", 'Open'); $f.SetLength(10); $f.Close(); (Get-Item "$d\len").Length -eq 10 }
    Check 'a file in memory (mapped)' {
        $m = [IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile("$d\map", 'Create', [NullString]::Value, 100000); $v = $m.CreateViewAccessor(); $v.Write(50000, [int]123456); $v.Flush(); $v.Dispose(); $m.Dispose()
        $b = [IO.File]::ReadAllBytes("$d\map"); $b.Length -eq 100000 -and [BitConverter]::ToInt32($b, 50000) -eq 123456
    }
    Check 'two handles see the same' {
        $w = [IO.File]::Open("$d\two", 'Create', 'Write', 'ReadWrite'); $w.Write([byte[]](65, 66), 0, 2); $w.Flush()
        $r = [IO.File]::Open("$d\two", 'Open', 'Read', 'ReadWrite'); $x = $r.ReadByte(); $r.Close(); $w.Close(); $x -eq 65
    }
    Check 'a file that is open stays locked' { $w = [IO.File]::Open("$d\lock", 'Create', 'ReadWrite', 'None'); try { [void][IO.File]::ReadAllBytes("$d\lock"); $false } catch { $true } finally { $w.Close() } }
    Check 'special names' { [IO.File]::WriteAllText("$d\ü ñ 日本 & (1).txt", 'n'); [IO.File]::ReadAllText("$d\ü ñ 日本 & (1).txt") -eq 'n' }
    Check 'a full folder is not deleted' { try { [IO.Directory]::Delete("$d\wood"); $false } catch { [IO.Directory]::Exists("$d\wood\sub") } }
    Check 'zip and unzip on the drive' { Compress-Archive "$d\wood\*" "$d\z.zip"; Expand-Archive "$d\z.zip" "$d\unz"; @(Get-ChildItem "$d\unz\sub").Count -eq 200 }
    Check 'delete a file' { [IO.File]::Delete("$d\big"); -not [IO.File]::Exists("$d\big") }
    $t = Measure-Command { 1..200 | % { [IO.File]::WriteAllText("$d\s$_", "small $_") } }; "     200 small files: $([int]$t.TotalMilliseconds) ms"
    $t = Measure-Command { foreach ($i in 1..5) { [IO.File]::WriteAllBytes("$d\speed$i", $rnd) } }; "     200 MB: $([int](200000 / $t.TotalMilliseconds)) MB/s"
}
finally {
    Check 'delete the whole folder' { Remove-Item $d -Recurse -Force; -not [IO.Directory]::Exists($d) }
    Remove-Item $l -Recurse -Force
}
"$script:bad failed"
