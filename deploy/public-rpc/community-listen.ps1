# Misma API que rsc-community-node, en PowerShell.
# Windows Device Guard bloquea el .exe; este proceso escucha en 127.0.0.1:8547.
$ErrorActionPreference = "Stop"
$Api = "http://rpc.reeskova-chain.xyz/rpc"
$StatePath = Join-Path $PSScriptRoot "var\community-state.json"

function Read-Users {
    if (-not (Test-Path $StatePath)) { return @() }
    $raw = Get-Content $StatePath -Raw
    if (-not $raw) { return @() }
    $data = $raw | ConvertFrom-Json
    @($data.users)
}

function Save-Users([string[]]$Users) {
    $dir = Split-Path $StatePath
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $json = @{ users = @($Users) } | ConvertTo-Json -Compress
    $tmp = "$StatePath.tmp"
    [System.IO.File]::WriteAllText($tmp, $json)
    Move-Item -Force $tmp $StatePath
}

function Send-Http($Stream, [int]$Status, [string]$Body) {
    $reason = switch ($Status) {
        200 { "OK" }
        400 { "Bad Request" }
        404 { "Not Found" }
        405 { "Method Not Allowed" }
        default { "Error" }
    }
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($Body)
    $head = "HTTP/1.1 $Status $reason`r`nContent-Type: application/json`r`nAccess-Control-Allow-Origin: *`r`nAccess-Control-Allow-Methods: GET, POST, OPTIONS`r`nAccess-Control-Allow-Headers: Content-Type`r`nContent-Length: $($bytes.Length)`r`nConnection: close`r`n`r`n"
    $writer = New-Object System.IO.StreamWriter($Stream, [System.Text.Encoding]::ASCII, 1024, $true)
    $writer.NewLine = "`r`n"
    $writer.Write($head)
    $writer.Flush()
    $Stream.Write($bytes, 0, $bytes.Length)
    $Stream.Flush()
}

function Get-StateJson([string[]]$Users, $Changed, $Opened, $Closed) {
    $links = @()
    for ($i = 0; $i -lt $Users.Count; $i++) {
        $links += @{ index = $i; user = $Users[$i]; open = $true; api = $Api }
    }
    @{
        changed    = $Changed
        opened     = $Opened
        closed     = $Closed
        open_nodes = $Users.Count
        api        = $Api
        links      = $links
    } | ConvertTo-Json -Compress -Depth 5
}

function Get-User([string]$Body) {
    try { $value = $Body | ConvertFrom-Json } catch { return $null }
    $user = [string]$value.user
    if ($null -eq $user) { return "" }
    $user = $user.Trim()
    if ($user.Length -lt 1 -or $user.Length -gt 128) { return "" }
    return $user
}

$endpoint = New-Object System.Net.IPEndPoint ([System.Net.IPAddress]::Parse("127.0.0.1"), 8547)
$listener = New-Object System.Net.Sockets.TcpListener $endpoint
$listener.Start()
Write-Host "community listen 127.0.0.1:8547"

while ($true) {
    $client = $listener.AcceptTcpClient()
    try {
        $stream = $client.GetStream()
        $stream.ReadTimeout = 5000
        $buffer = New-Object System.IO.MemoryStream
        $tmp = New-Object byte[] 2048
        $headerEnd = -1
        while ($headerEnd -lt 0 -and $buffer.Length -lt 8192) {
            $read = $stream.Read($tmp, 0, $tmp.Length)
            if ($read -le 0) { break }
            $buffer.Write($tmp, 0, $read)
            $text = [System.Text.Encoding]::ASCII.GetString($buffer.ToArray())
            $headerEnd = $text.IndexOf("`r`n`r`n")
        }
        if ($headerEnd -lt 0) { continue }
        $raw = [System.Text.Encoding]::ASCII.GetString($buffer.ToArray())
        $head = $raw.Substring(0, $headerEnd)
        $lines = $head -split "`r`n"
        $request = $lines[0].Split(" ")
        $method = $request[0]
        $path = ($request[1] -split "\?")[0]
        $length = 0
        foreach ($line in $lines) {
            if ($line -match "^Content-Length:\s*(\d+)") { $length = [int]$Matches[1] }
        }
        $bodyBytes = New-Object System.Collections.Generic.List[byte]
        $already = [System.Text.Encoding]::ASCII.GetBytes($raw.Substring($headerEnd + 4))
        $bodyBytes.AddRange($already)
        while ($bodyBytes.Count -lt $length) {
            $read = $stream.Read($tmp, 0, $tmp.Length)
            if ($read -le 0) { break }
            $slice = New-Object byte[] $read
            [Array]::Copy($tmp, $slice, $read)
            $bodyBytes.AddRange($slice)
        }
        if ($bodyBytes.Count -gt $length) { $bodyBytes = $bodyBytes.GetRange(0, $length) }
        $body = [System.Text.Encoding]::UTF8.GetString($bodyBytes.ToArray())

        $route = switch ($path) {
            "/" { "status" }
            "/status" { "status" }
            "/community" { "status" }
            "/community/" { "status" }
            "/link" { "link" }
            "/community/link" { "link" }
            "/unlink" { "unlink" }
            "/community/unlink" { "unlink" }
            default { "" }
        }
        $users = @(Read-Users | Where-Object { $_ })
        if ($route -eq "status" -and $method -eq "GET") {
            Send-Http $stream 200 (Get-StateJson $users $null $null $null)
        }
        elseif (($route -eq "link" -or $route -eq "unlink") -and $method -eq "POST") {
            # La firma Ed25519 la verifica rsc-community-node. Este proceso no liga.
            Send-Http $stream 400 '{"error":"firma"}'
        }
        elseif ($route) {
            Send-Http $stream 405 '{"error":"método"}'
        }
        else {
            Send-Http $stream 404 '{"error":"ruta"}'
        }
    }
    catch {
        Write-Host $_
    }
    finally {
        $client.Close()
    }
}
