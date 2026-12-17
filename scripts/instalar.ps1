# Construye el instalador de Rede para Windows (app + comando `rede`). Se ejecuta en el propio PC.
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

function Run { & $args[0] $args[1..($args.Length - 1)]; if ($LASTEXITCODE -ne 0) { throw "falló: $args" } }

cargo tauri --version 2>$null | Out-Null
if ($LASTEXITCODE -ne 0) { Run cargo install tauri-cli --version '^2' --locked }

$triple = (rustc -vV | Select-String '^host: ').Line.Substring(6)
Run cargo build --release --locked -p rede
New-Item -ItemType Directory -Force crates\rede-app\binaries | Out-Null
Copy-Item target\release\rede.exe "crates\rede-app\binaries\rede-$triple.exe"
Set-Location crates\rede-app
Run cargo tauri build --bundles nsis --config tauri.bundle.conf.json
Write-Host "Instalador en target\release\bundle\nsis\ : ejecútalo."
