# Arranque automático al iniciar sesión.
# Idempotente: /F reemplaza la tarea si ya existe.
$ErrorActionPreference = "Stop"
$Stack = Join-Path $PSScriptRoot "start-universal-api.ps1"
$User = "$env:USERDOMAIN\$env:USERNAME"

function Install-Task([string]$Name, [string]$Script) {
    $action = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$Script`""
    schtasks /Create /F /SC ONLOGON /RL LIMITED /TN $Name /TR $action /RU $User | Out-Null
    Write-Host "tarea $Name"
}

schtasks /Delete /TN RSC-Tunnel /F 2>$null | Out-Null
Install-Task "RSC-Stack" $Stack
Write-Host "La tarea corre al iniciar sesión."
Write-Host "Para quitarla: schtasks /Delete /TN RSC-Stack /F"
