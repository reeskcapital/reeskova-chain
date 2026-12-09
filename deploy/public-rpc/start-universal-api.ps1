# Arranca el registro, el gateway, los nodos y Caddy.
$ErrorActionPreference = "Stop"
$Root = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $Root

$Var = Join-Path $PSScriptRoot "var"
$Data = Join-Path $Var "data"
$Genesis = Join-Path $Var "genesis.json"
$Caddy = Join-Path $Var "caddy\caddy.exe"
$Logs = Join-Path $Var "logs"
New-Item -ItemType Directory -Force -Path $Data, $Logs | Out-Null

$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:PATH = "C:\Program Files\LLVM\bin;" + $env:PATH
$env:RSC_REGISTRY_URL = "http://127.0.0.1:8550"
$env:RSC_REGISTRY_DB = Join-Path $Var "registry.sqlite"
$env:RSC_REGISTRY_BIND = "127.0.0.1:8550"
$env:RSC_REGISTRY_RPC_HOSTS = "rpc.reeskova-chain.xyz"
$env:RSC_NETWORK_ID = "rsc-public"
$env:RSC_CHAIN_ID = "3"
$env:RSC_GATEWAY_BIND = "127.0.0.1:8544"
$env:RSC_GATEWAY_RPC_BACKEND = "http://127.0.0.1:8545"
$env:RSC_GATEWAY_MOBILE_BACKEND = "http://127.0.0.1:8546"
$env:RSC_GATEWAY_COMMUNITY_BACKEND = "http://127.0.0.1:8547"

$TokenFile = Join-Path $Var "registry.token"
if (-not (Test-Path $TokenFile)) {
    $bytes = New-Object byte[] 32
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    [IO.File]::WriteAllText($TokenFile, [Convert]::ToBase64String($bytes))
}
$env:RSC_REGISTRY_ADMIN_TOKEN = (Get-Content $TokenFile -Raw).Trim()

$PublicRpc = "http://rpc.reeskova-chain.xyz/rpc"
$NodeBin = Join-Path $Root "target\debug\rsc-node.exe"
$MobileBin = Join-Path $Root "target\debug\rsc-mobile-node.exe"
$CommunityBin = Join-Path $Root "target\debug\rsc-community-node.exe"
$RegistryBin = Join-Path $Root "target\debug\rsc-registry.exe"
$GatewayBin = Join-Path $Root "target\debug\rsc-gateway.exe"

if (-not (Test-Path $Genesis)) {
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "generate-genesis.ps1")
}
if (-not (Test-Path $NodeBin)) { cargo build -p rsc-node }
if (-not (Test-Path $MobileBin)) { cargo build -p rsc-mobile-node }
if (-not (Test-Path $CommunityBin)) { cargo build -p rsc-community-node }
if (-not (Test-Path $RegistryBin) -or -not (Test-Path $GatewayBin)) { cargo build -p rsc-registry }
if (-not (Test-Path $Caddy)) { throw "falta $Caddy — descargá Caddy en deploy\public-rpc\var\caddy\" }

Get-Process rsc-node, rsc-mobile-node, rsc-community-node, rsc-registry, rsc-gateway, caddy -ErrorAction SilentlyContinue |
    Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 1

@'
{
  "endpoints": [
    "http://rpc.reeskova-chain.xyz/rpc"
  ]
}
'@ | Set-Content -Path (Join-Path $Data "rpc-seeds.json") -Encoding utf8

function Start-Logged([string]$Name, [string]$File, [string[]]$ArgumentList) {
    $out = Join-Path $Logs "$Name.out.log"
    $err = Join-Path $Logs "$Name.err.log"
    if ($ArgumentList -and @($ArgumentList).Count -gt 0) {
        $p = Start-Process -FilePath $File -ArgumentList $ArgumentList -PassThru -WindowStyle Minimized `
            -RedirectStandardOutput $out -RedirectStandardError $err
    } else {
        $p = Start-Process -FilePath $File -PassThru -WindowStyle Minimized `
            -RedirectStandardOutput $out -RedirectStandardError $err
    }
    Write-Host ("started {0} pid={1}" -f $Name, $p.Id)
    return $p
}

Start-Logged "rsc-registry" $RegistryBin @() | Out-Null
Remove-Item Env:RSC_REGISTRY_ADMIN_TOKEN -ErrorAction SilentlyContinue
$ready = $false
for ($i = 0; $i -lt 25; $i++) {
    try {
        $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 2 "http://127.0.0.1:8550/health"
        if ($health.StatusCode -eq 200) { $ready = $true; break }
    } catch { }
    Start-Sleep -Milliseconds 200
}
if (-not $ready) { Write-Host "el registro todavía no respondió; el nodo reintentará el anuncio" }

Start-Logged "rsc-gateway" $GatewayBin @() | Out-Null

Remove-Item Env:RSC_PUBLIC_IP -ErrorAction SilentlyContinue

$env:RSC_BLOCK_PRODUCER = "1"
Start-Logged "rsc-node" $NodeBin @(
    "--data-dir", $Data,
    "--network-id", "rsc-public",
    "--chain-id", "3",
    "--genesis", $Genesis,
    "--rpc-bind", "127.0.0.1:8545",
    "--rpc-seed", $PublicRpc,
    "--registry-url", "http://127.0.0.1:8550",
    "--rpc-cors", "http://rpc.reeskova-chain.xyz"
) | Out-Null
Remove-Item Env:RSC_BLOCK_PRODUCER -ErrorAction SilentlyContinue

$env:RSC_SERVICE_URL = "http://rpc.reeskova-chain.xyz/mobile"
Start-Logged "rsc-mobile-node" $MobileBin @(
    "--api", $PublicRpc,
    "--bind", "127.0.0.1:8546",
    "--state", (Join-Path $Var "mobile-state.json")
) | Out-Null

$env:RSC_SERVICE_URL = "http://rpc.reeskova-chain.xyz/community"
Start-Logged "rsc-community-node" $CommunityBin @(
    "--api", $PublicRpc,
    "--bind", "127.0.0.1:8547",
    "--state", (Join-Path $Var "community-state.json")
) | Out-Null

Start-Logged "caddy" $Caddy @(
    "run", "--config", (Join-Path $PSScriptRoot "Caddyfile"), "--adapter", "caddyfile"
) | Out-Null

Write-Host ""
Write-Host "En esta máquina: http://127.0.0.1:8880/health"
Write-Host "Otra computadora abre el programa rsc-node. No clona el repositorio."
Write-Host "Logs: deploy\public-rpc\var\logs\"
