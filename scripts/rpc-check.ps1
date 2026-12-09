$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "lib.ps1")

function Invoke-Check([string]$Name, [string]$Url, [string]$Method, [string]$Body) {
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if (-not $curl) {
        Write-Host "$Name : curl.exe no está disponible"
        return $false
    }
    $curlArgs = @("-sS", "-m", "8", "-o", "-", "-w", "`nHTTP:%{http_code}", "-X", $Method, $Url)
    if ($Body) { $curlArgs += @("-H", "Content-Type: application/json", "--data", $Body) }
    $text = & curl.exe @curlArgs 2>&1 | Out-String
    Write-Host "$Name"
    Write-Host $text.Trim()
    return $text -match "HTTP:200"
}

$ok = $true
if (-not (Invoke-Check "local /health" "http://127.0.0.1:8545/health" "GET" $null)) { $ok = $false }
if (-not (Invoke-Check "local /network" "http://127.0.0.1:8545/network" "GET" $null)) { $ok = $false }
$rpc = '{"jsonrpc":"2.0","id":1,"method":"rsc_chainId","params":[]}'
if (-not (Invoke-Check "local /rpc" "http://127.0.0.1:8545/rpc" "POST" $rpc)) { $ok = $false }
if (Test-TcpPort "127.0.0.1" 8544) {
    if (-not (Invoke-Check "gateway /health" "http://127.0.0.1:8544/health" "GET" $null)) { $ok = $false }
    if (-not (Invoke-Check "gateway /rpc" "http://127.0.0.1:8544/rpc" "POST" $rpc)) { $ok = $false }
} else {
    Write-Host "gateway 127.0.0.1:8544 no escucha"
    $ok = $false
}
if (-not $ok) { exit 2 }
exit 0
