$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "lib.ps1")
if (-not (Test-TcpPort "127.0.0.1" 8550)) {
    Write-Host "El registro no escucha en 127.0.0.1:8550"
    exit 2
}
$curl = Get-Command curl.exe -ErrorAction SilentlyContinue
if (-not $curl) {
    Write-Host "curl.exe no está disponible"
    exit 2
}
$health = & curl.exe -sS -m 5 -w "`nHTTP:%{http_code}" "http://127.0.0.1:8550/health"
Write-Host $health
$nodes = & curl.exe -sS -m 5 "http://127.0.0.1:8550/v1/nodes"
Write-Host $nodes
if ($health -notmatch "HTTP:200") { exit 2 }
exit 0
