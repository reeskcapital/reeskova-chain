$ErrorActionPreference = "Stop"
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "..\deploy\public-rpc\start-universal-api.ps1")
exit $LASTEXITCODE
