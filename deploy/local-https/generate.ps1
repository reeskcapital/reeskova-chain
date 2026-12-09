# Certificado de esta máquina, sin dominio.
$ErrorActionPreference = "Stop"

$Out = Join-Path $PSScriptRoot "..\public-rpc\var\tls"
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$Out = (Resolve-Path $Out).Path

$ips = @("127.0.0.1")
ipconfig | Select-String "IPv4" | ForEach-Object {
    $addr = ($_.Line -split ":")[-1].Trim()
    if ($addr -and $addr -notlike "127.*") { $ips += $addr }
}
$ips = $ips | Select-Object -Unique

$san = (@("DNS=localhost") + ($ips | ForEach-Object { "IPAddress=$_" })) -join "&"
Get-ChildItem Cert:\CurrentUser\My |
    Where-Object { $_.FriendlyName -eq "RSC Chain local API" } |
    Remove-Item -ErrorAction SilentlyContinue

$cert = New-SelfSignedCertificate `
    -Subject "CN=RSC Chain" `
    -CertStoreLocation "Cert:\CurrentUser\My" `
    -KeyAlgorithm RSA `
    -KeyLength 2048 `
    -HashAlgorithm SHA256 `
    -NotAfter (Get-Date).AddYears(10) `
    -KeyExportPolicy Exportable `
    -TextExtension @("2.5.29.17={text}$san") `
    -FriendlyName "RSC Chain local API"

function ConvertTo-Pem([byte[]]$Bytes, [string]$Label) {
    $b64 = [Convert]::ToBase64String($Bytes, [System.Base64FormattingOptions]::InsertLineBreaks)
    "-----BEGIN $Label-----`n$b64`n-----END $Label-----`n"
}

function Get-DerLen([int]$Length) {
    if ($Length -lt 128) { return ,([byte[]]@([byte]$Length)) }
    $parts = New-Object System.Collections.Generic.List[byte]
    $value = $Length
    while ($value -gt 0) {
        $parts.Insert(0, [byte]($value -band 0xff))
        $value = $value -shr 8
    }
    return ,([byte[]](@([byte](0x80 -bor $parts.Count)) + $parts.ToArray()))
}

function Join-Bytes {
    $all = New-Object System.Collections.Generic.List[byte]
    foreach ($part in $args) { foreach ($b in $part) { $all.Add([byte]$b) } }
    return ,$all.ToArray()
}

function Get-DerInt([byte[]]$Raw) {
    $start = 0
    while ($start -lt ($Raw.Length - 1) -and $Raw[$start] -eq 0) { $start++ }
    $body = New-Object System.Collections.Generic.List[byte]
    if (($Raw[$start] -band 0x80) -ne 0) { $body.Add(0) }
    for ($i = $start; $i -lt $Raw.Length; $i++) { $body.Add($Raw[$i]) }
    return ,(Join-Bytes ([byte[]]@(0x02)) (Get-DerLen $body.Count) $body.ToArray())
}

function Get-DerSeq([byte[]]$Content) {
    return ,(Join-Bytes ([byte[]]@(0x30)) (Get-DerLen $Content.Length) $Content)
}

function Get-Pkcs8([System.Security.Cryptography.RSAParameters]$P) {
    $rsa = Get-DerSeq (Join-Bytes `
        (Get-DerInt ([byte[]]@(0))) `
        (Get-DerInt $P.Modulus) `
        (Get-DerInt $P.Exponent) `
        (Get-DerInt $P.D) `
        (Get-DerInt $P.P) `
        (Get-DerInt $P.Q) `
        (Get-DerInt $P.DP) `
        (Get-DerInt $P.DQ) `
        (Get-DerInt $P.InverseQ))
    $alg = [byte[]]@(0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00)
    $octet = Join-Bytes ([byte[]]@(0x04)) (Get-DerLen $rsa.Length) $rsa
    return ,(Get-DerSeq (Join-Bytes (Get-DerInt ([byte[]]@(0))) $alg $octet))
}

$crtPath = Join-Path $Out "api.crt"
$keyPath = Join-Path $Out "api.key"
$crt = $cert.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Cert)
[IO.File]::WriteAllText($crtPath, (ConvertTo-Pem $crt "CERTIFICATE"))
$rsa = [System.Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey($cert)
$key = Get-Pkcs8 ($rsa.ExportParameters($true))
[IO.File]::WriteAllText($keyPath, (ConvertTo-Pem $key "PRIVATE KEY"))

$caddy = @"
{
	auto_https off
	admin off
}

:8443 {
	tls $crtPath $keyPath
	reverse_proxy 127.0.0.1:8545
}
"@
$caddyPath = Join-Path $Out "Caddyfile"
[IO.File]::WriteAllText($caddyPath, $caddy.Replace("\", "/"))
Write-Output "certificado $($cert.Thumbprint)"
Write-Output "vence $($cert.NotAfter.ToString('yyyy-MM-dd'))"
Write-Output "direcciones $($ips -join ', ')"
Write-Output "caddy $caddyPath"
