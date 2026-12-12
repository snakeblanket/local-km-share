# Packages the Windows release (run on Windows from the repo root, after `cargo build --release`):
#   dist\LocalKVM-<version>-windows-x64.exe        the app (portable)
#   dist\LocalKVM-<version>-windows-x64-setup.exe  the installer (Inno Setup)
#
# Code signing is optional. With both environment variables set, the app and the installer are
# signed with signtool and timestamped:
#   WINDOWS_CERT_PFX_BASE64  the code-signing certificate with its private key (.pfx), base64
#   WINDOWS_CERT_PASSWORD    the .pfx password
# Without them the files are unsigned (SmartScreen warns on first run).
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
if (-not $version) { throw 'cannot read version from Cargo.toml' }
$exe = 'target\release\local-kvm.exe'
if (-not (Test-Path $exe)) { throw "$exe not found: run cargo build --release first" }

# The exe must not depend on the Visual C++ runtime DLLs (see .cargo/config.toml): a PC without
# the redistributable could not start it.
$text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($exe))
foreach ($dll in 'VCRUNTIME140', 'MSVCP140') {
    if ($text -match $dll) { throw "$exe imports $dll.dll: the C runtime is not linked statically" }
}

New-Item -ItemType Directory -Force dist\windows | Out-Null
Copy-Item $exe dist\windows\local-kvm.exe -Force

$pfx = $null
if ($env:WINDOWS_CERT_PFX_BASE64 -and $env:WINDOWS_CERT_PASSWORD) {
    $pfx = Join-Path $env:RUNNER_TEMP 'codesign.pfx'
    if (-not $env:RUNNER_TEMP) { $pfx = Join-Path ([IO.Path]::GetTempPath()) 'codesign.pfx' }
    [IO.File]::WriteAllBytes($pfx, [Convert]::FromBase64String($env:WINDOWS_CERT_PFX_BASE64))
    $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin" -Recurse -Filter signtool.exe |
        Where-Object FullName -like '*\x64\*' | Sort-Object FullName | Select-Object -Last 1
    if (-not $signtool) { throw 'signtool.exe not found (install the Windows SDK)' }
}

function Sign($path) {
    if (-not $pfx) { return }
    & $signtool.FullName sign /f $pfx /p $env:WINDOWS_CERT_PASSWORD /fd SHA256 `
        /tr http://timestamp.digicert.com /td SHA256 /d 'Local KVM' $path
    if ($LASTEXITCODE -ne 0) { throw "signing $path failed" }
}

try {
    Sign dist\windows\local-kvm.exe
    Copy-Item dist\windows\local-kvm.exe "dist\LocalKVM-$version-windows-x64.exe" -Force

    $iscc = (Get-Command iscc.exe -ErrorAction SilentlyContinue).Source
    if (-not $iscc) {
        $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
        if (-not (Test-Path $iscc)) {
            choco install innosetup -y --no-progress | Out-Host
            if ($LASTEXITCODE -ne 0) { throw 'installing Inno Setup failed' }
        }
    }
    & $iscc /Q "/DAppVersion=$version" installer\windows\LocalKVM.iss
    if ($LASTEXITCODE -ne 0) { throw 'building the installer failed' }
    Sign "dist\LocalKVM-$version-windows-x64-setup.exe"
}
finally {
    if ($pfx) { Remove-Item $pfx -Force -ErrorAction SilentlyContinue }
}

Get-ChildItem "dist\LocalKVM-$version-windows-x64*.exe" | ForEach-Object {
    "{0}  {1}" -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower(), $_.Name
}
if (-not $pfx) { Write-Warning 'unsigned: set WINDOWS_CERT_PFX_BASE64 and WINDOWS_CERT_PASSWORD to sign' }
