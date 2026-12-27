# Installs farfold on Windows, and asks for the invite. In a PowerShell window:
#   irm <address>/install.ps1 | iex
# An invite, and the answers, can be in FARFOLD_INVITE, FARFOLD_FOLDER and FARFOLD_SPACE.
& {
$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'
$from = if ($env:FARFOLD_FROM) { $env:FARFOLD_FROM } else { '@FROM@' }
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
# WinFsp makes real drives: any program reads only the parts of a file that it needs. Without it, drives are
# folders like those of OneDrive: $env:FARFOLD_NO_DRIVER = '1'
$driver = -not $env:FARFOLD_NO_DRIVER
$fsp = @{ Url = 'https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi'; Signer = 'Navimatics'; Version = [version]'2.2.26323' }

if (-not [Environment]::Is64BitOperatingSystem) { throw 'farfold needs 64-bit Windows' }
$me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  Write-Host 'farfold needs administrator rights for the installation. Another window opens.'
  $vars = 'FARFOLD_INVITE', 'FARFOLD_FOLDER', 'FARFOLD_SPACE', 'FARFOLD_NO_DRIVER' | ForEach-Object { $v = [Environment]::GetEnvironmentVariable($_); if ($v) { "`$env:$_='" + $v.Replace("'", "''") + "';" } }
  $go = "$vars `$env:FARFOLD_FROM='$from'; irm '$from/install.ps1' | iex"
  Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile', '-NoExit', '-ExecutionPolicy', 'Bypass', '-EncodedCommand', ([Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($go)))
  return
}

$t = Join-Path $env:TEMP ('farfold-' + [guid]::NewGuid().ToString('N')); New-Item -ItemType Directory $t | Out-Null
try {
  $have = if ($driver) { Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
    Where-Object { $_.DisplayName -like 'WinFsp*' } | ForEach-Object { [version]$_.DisplayVersion } | Sort-Object | Select-Object -Last 1 }
  # Older versions have known security problems.
  if ($driver -and (-not $have -or $have -lt $fsp.Version)) {
    Write-Host 'Installing WinFsp, the driver for the drives (WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp)'
    $msi = Join-Path $t 'winfsp.msi'
    Invoke-WebRequest $fsp.Url -OutFile $msi -UseBasicParsing
    $s = Get-AuthenticodeSignature $msi
    if ($s.Status -ne 'Valid' -or $s.SignerCertificate.Subject -notmatch $fsp.Signer) { throw "the WinFsp download has no good signature: $($s.Status)" }
    # A new driver cannot come while drives are open.
    if (Get-Service farfold -ErrorAction SilentlyContinue) { Stop-Service farfold; Start-Sleep 2 }
    $r = Start-Process msiexec -ArgumentList '/i', "`"$msi`"", '/qn', '/norestart' -Wait -PassThru
    if ($r.ExitCode -eq 3010) { Write-Host 'Restart this computer when you have time: the new WinFsp then works completely' }
    if ($r.ExitCode -notin 0, 3010) { Start-Service farfold -ErrorAction SilentlyContinue; throw "WinFsp was not installed: error $($r.ExitCode)" }
  }

  Write-Host 'Downloading farfold'
  $exe = Join-Path $t 'farfold.exe'
  Invoke-WebRequest "$from/farfold-windows-x86_64.exe" -OutFile $exe -UseBasicParsing
  $sums = Join-Path $t 'sums'; Invoke-WebRequest "$from/SHA256SUMS" -OutFile $sums -UseBasicParsing
  $want = Get-Content $sums | Where-Object { $_ -match '^([0-9a-f]{64}) [ *]farfold-windows-x86_64\.exe$' } | ForEach-Object { $Matches[1] }
  if (-not $want -or (Get-FileHash $exe -Algorithm SHA256).Hash -ne $want) { throw 'the download is damaged. Try again' }

  & $exe service install; if ($LASTEXITCODE) { throw 'farfold was not installed' }
  $dir = Join-Path $env:ProgramFiles 'farfold'
  if (($env:Path -split ';') -notcontains $dir) { $env:Path += ';' + $dir }

  $invite = $env:FARFOLD_INVITE
  if (-not $invite -and [Environment]::UserInteractive) { $invite = Read-Host 'The invite (Enter: later)' }
  if ($invite) {
    $more = @(); if ($env:FARFOLD_FOLDER) { $more += '--folder', $env:FARFOLD_FOLDER }; if ($env:FARFOLD_SPACE) { $more += '--space', $env:FARFOLD_SPACE }
    & "$dir\farfold.exe" join $invite @more; if ($LASTEXITCODE) { throw 'the computer did not join. You can try again: farfold join <invite>' }
  } else { Write-Host 'When you have an invite: farfold join <invite>' }
} finally { Remove-Item $t -Recurse -Force -ErrorAction SilentlyContinue }
}
