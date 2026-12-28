# Compila un contrato CosmWasm a WASM listo para RSC Chain.
#
# Uso:  ./scripts/build-contract.ps1 rsc-token
#
# Requisitos: rustup target add wasm32-unknown-unknown
#             wasm-opt (binaryen) en el PATH o en $env:WASM_OPT
#
# El WASM de Rust moderno usa instrucciones de memoria en bloque que CosmWasm
# no admite; wasm-opt las reemplaza por bucles y de paso reduce el tamano.
param(
    [Parameter(Mandatory = $true)][string]$Package,
    [string]$Out = ""
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$wasmOpt = if ($env:WASM_OPT) { $env:WASM_OPT } else { (Get-Command wasm-opt -ErrorAction SilentlyContinue).Source }
if (-not $wasmOpt) { throw "wasm-opt no encontrado. Instala binaryen o define WASM_OPT." }

cargo build -p $Package --lib --target wasm32-unknown-unknown --profile wasm
if ($LASTEXITCODE -ne 0) { throw "cargo build fallo" }

$name = $Package.Replace("-", "_")
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
$raw = Join-Path $targetDir "wasm32-unknown-unknown/wasm/$name.wasm"
if (-not $Out) { $Out = Join-Path $root "contracts/$Package/artifacts/$name.wasm" }
New-Item -ItemType Directory -Force (Split-Path -Parent $Out) | Out-Null

$mid = "$raw.mid"
& $wasmOpt $raw --enable-bulk-memory --enable-bulk-memory-opt --enable-sign-ext --enable-mutable-globals `
    --enable-nontrapping-float-to-int --enable-multivalue --llvm-memory-copy-fill-lowering --signext-lowering -o $mid
if ($LASTEXITCODE -ne 0) { throw "wasm-opt (lowering) fallo" }
& $wasmOpt $mid -Os --disable-bulk-memory --disable-bulk-memory-opt --disable-sign-ext `
    --disable-nontrapping-float-to-int --disable-multivalue --disable-reference-types -o $Out
if ($LASTEXITCODE -ne 0) { throw "wasm-opt (-Os) fallo" }
Remove-Item $mid

$hash = (Get-FileHash $Out -Algorithm SHA256).Hash.ToLower()
Write-Host "OK $Out ($((Get-Item $Out).Length) bytes) sha256=$hash"

# Una transacción admite 128 KiB. gzip normal puede pasarse; zopfli, si está, deja el módulo más chico.
$gzPath = "$Out.gz"
$zopfli = if ($env:ZOPFLI) { $env:ZOPFLI } else { (Get-Command zopfli -ErrorAction SilentlyContinue).Source }
if ($zopfli) {
    Copy-Item $Out "$Out.zopfli-src" -Force
    & $zopfli "$Out.zopfli-src"
    if ($LASTEXITCODE -ne 0) { throw "zopfli fallo" }
    Move-Item "$Out.zopfli-src.gz" $gzPath -Force
    Remove-Item "$Out.zopfli-src" -Force
    Write-Host "OK $gzPath ($((Get-Item $gzPath).Length) bytes gzip)"
}
