$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "lib.ps1")

function Show-Port([string]$Name, [int]$Port) {
    if (Test-TcpPort "127.0.0.1" $Port) { Write-Host "$Name 127.0.0.1:$Port escucha" }
    else { Write-Host "$Name 127.0.0.1:$Port no escucha" }
}

Show-Port "registry" 8550
Show-Port "gateway" 8544
Show-Port "rpc" 8545
Show-Port "mobile" 8546
Show-Port "community" 8547
Show-Port "caddy" 8880

$curl = Get-Command curl.exe -ErrorAction SilentlyContinue
if ($curl -and (Test-TcpPort "127.0.0.1" 8550)) {
    Write-Host "registro:"
    & curl.exe -sS -m 5 "http://127.0.0.1:8550/v1/nodes?network_id=rsc-public&chain_id=3"
    Write-Host ""
} else {
    Write-Host "registro: sin consulta HTTP"
}

exit 0
