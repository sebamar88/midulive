# Compila en release y empaqueta la versión de Cargo.toml para Windows:
#
#   dist\Midulive-X.Y.Z-windows-x64.zip         Midulive.exe + licencias
#   dist\Midulive-X.Y.Z-windows-x64.zip.sha256  su suma
#
# Lo usa la GitHub Action de releases (.github/workflows/release.yml).
# Sin firma de código: Windows SmartScreen avisa la primera vez.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$name = "Midulive-$version-windows-x64"
$stage = "dist\$name"
$zip = "dist\$name.zip"

# Sin Client ID de Twitch la app publicada no podría iniciar sesión en Twitch.
if (-not $env:MIDULIVE_TWITCH_CLIENT_ID -and -not ((Test-Path .env.local) -and (Select-String -Path .env.local -Pattern '^MIDULIVE_TWITCH_CLIENT_ID=.+' -Quiet))) {
    throw 'Falta MIDULIVE_TWITCH_CLIENT_ID (en el entorno o en .env.local)'
}

cargo build --release
if ($LASTEXITCODE -ne 0) { throw 'cargo build falló' }

Remove-Item -Recurse -Force $stage, $zip, "$zip.sha256" -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item target\release\midulive.exe "$stage\Midulive.exe"
# Licencias de terceros y términos adicionales viajan con la app (GPL-3.0, secciones 4 y 7).
Copy-Item LICENSE, NOTICE.md, TRADEMARKS.md, THIRD_PARTY_LICENSES.md $stage

Compress-Archive -Path $stage -DestinationPath $zip
$hash = [IO.File]::OpenRead((Resolve-Path $zip)) | ForEach-Object { try { -join ([Security.Cryptography.SHA256]::Create().ComputeHash($_) | ForEach-Object { $_.ToString('x2') }) } finally { $_.Dispose() } }
"$hash  $name.zip" | Set-Content -Encoding ascii "$zip.sha256"
Write-Host "Paquete: $zip"
