# Sets up the Forgejo in compose.yaml and connects PCs to it with a short
# one-time passphrase (合言葉). Windows PowerShell 5.1 or later; setup.sh is
# the same for Linux and macOS. See README.md.
#
#   powershell -ExecutionPolicy Bypass -File setup.ps1            first run
#   powershell -ExecutionPolicy Bypass -File setup.ps1 pair       one more PC
#   powershell -ExecutionPolicy Bypass -File setup.ps1 password   new web password
#
# Options: -RootUrl <url>  -Yes  -Timeout <seconds>  (also VCC_PAIR_TIMEOUT).
# Run it again any time; it keeps what is there.
#
# How a passphrase works: see setup.sh and docs/DESIGN.md §22
# 「合言葉でつなぐ」. Secrets go to curl and sqlite3 inside the container on
# stdin, never as arguments. The admin's own password is never touched.
[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [ValidateSet('setup', 'pair', 'password', 'help')]
    [string]$Action = 'setup',
    [string]$RootUrl = '',
    [switch]$Yes,
    [int]$Timeout = -1
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

$Pair = 'vcc-git-sync-pair'
$Alphabet = 'ABCDEFGHJKMNPQRSTUVWXYZ23456789'
if ($Timeout -lt 0) {
    $Timeout = 600
    if ($env:VCC_PAIR_TIMEOUT -match '^\d+$') { $Timeout = [int]$env:VCC_PAIR_TIMEOUT }
}
Set-Location -LiteralPath $PSScriptRoot

$SetupMark = 'vcc-git-sync-setup: '
function Stop-Setup([string]$Message) { throw ($SetupMark + $Message) }

function Show-Usage {
    Write-Host @'
使い方（server フォルダの中で、PowerShell から）:
  powershell -ExecutionPolicy Bypass -File setup.ps1            はじめて立てる（アドレスを選び、起動し、1台目をつなぐ）
  powershell -ExecutionPolicy Bypass -File setup.ps1 pair       PC をもう1台つなぐ（新しい合言葉を出す）
  powershell -ExecutionPolicy Bypass -File setup.ps1 password   管理者のブラウザ用パスワードを新しくして表示する
オプション:
  -RootUrl <URL>    PC がつなぐアドレス（例: http://192.168.1.20:3000/）。選ぶ画面を出さない
  -Yes              確認を出さない（アドレスの候補が1つ目に決まる）
  -Timeout <秒>     合言葉の有効時間（既定 600 秒。環境変数 VCC_PAIR_TIMEOUT でも可）
'@
}

# ---------------------------------------------------------------- .env

function Get-EnvLines {
    if (Test-Path -LiteralPath '.env') {
        return @([IO.File]::ReadAllText((Join-Path $PSScriptRoot '.env')) -split "`r?`n")
    }
    return @()
}

function Get-EnvValue([string]$Key) {
    $value = ''
    foreach ($line in Get-EnvLines) {
        if ($line -match "^\s*$([regex]::Escape($Key))\s*=\s*(.*?)\s*$") {
            $value = $Matches[1] -replace '^"(.*)"$', '$1' -replace "^'(.*)'$", '$1'
        }
    }
    return $value
}

function Set-EnvValue([string]$Key, [string]$Value) {
    $lines = [Collections.Generic.List[string]]::new()
    $found = $false
    foreach ($line in Get-EnvLines) {
        if ($line -match "^\s*$([regex]::Escape($Key))\s*=") {
            $lines.Add("$Key=$Value")
            $found = $true
        } else {
            $lines.Add($line)
        }
    }
    while ($lines.Count -gt 0 -and $lines[$lines.Count - 1] -eq '') { $lines.RemoveAt($lines.Count - 1) }
    if (-not $found) { $lines.Add("$Key=$Value") }
    $text = ($lines -join "`n") + "`n"
    [IO.File]::WriteAllText((Join-Path $PSScriptRoot '.env'), $text, [Text.UTF8Encoding]::new($false))
}

function Get-OwnerName {
    $name = Get-EnvValue 'FORGEJO_ADMIN_USER'
    if (-not $name) { $name = 'vcc' }
    if ($name -notmatch '^[A-Za-z0-9._-]+$') { Stop-Setup "FORGEJO_ADMIN_USER に使えない文字があります: $name" }
    return $name
}

function Test-RootUrl([string]$Url) {
    return ($Url -match '^https?://[^\s<>]+$')
}

# ---------------------------------------------------------------- docker

# .NET Framework's Process stdin writer starts with a UTF-8 BOM when the
# console code page is UTF-8. What we send on stdin is ASCII, so the BOM
# bytes are dropped inside the container before curl or sqlite3 read it.
$StripBom = "tr -d '\357\273\277'"

# Run docker with the arguments (none may hold a secret) and optional text
# on stdin. Returns @{ Code; Out; Err }.
function Invoke-Docker([string[]]$Arguments, [string]$Stdin = $null) {
    $quoted = foreach ($arg in $Arguments) {
        if ($arg -match '[\s"]') { '"' + ($arg -replace '"', '\"') + '"' } else { $arg }
    }
    $info = [Diagnostics.ProcessStartInfo]::new('docker', ($quoted -join ' '))
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.RedirectStandardInput = $true
    $info.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
    $info.CreateNoWindow = $true
    $info.WorkingDirectory = $PSScriptRoot
    $process = [Diagnostics.Process]::Start($info)
    $errTask = $process.StandardError.ReadToEndAsync()
    if ($null -ne $Stdin) {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes($Stdin)
        $process.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
    }
    $process.StandardInput.Close()
    $out = $process.StandardOutput.ReadToEnd()
    $process.WaitForExit()
    $err = ''
    if ($errTask.Wait(5000)) { $err = $errTask.Result }
    return @{ Code = $process.ExitCode; Out = $out; Err = $err }
}

function Invoke-Forgejo([string[]]$Arguments) {
    $base = @('compose', 'exec', '-T', '-u', 'git', 'forgejo', 'forgejo',
        '--config', '/data/gitea/conf/app.ini', '--work-path', '/data/gitea')
    return Invoke-Docker ($base + $Arguments)
}

function Test-Docker {
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
        Stop-Setup 'docker が見つかりません。Docker Desktop を入れてから、もう一度実行してください。'
    }
    if ((Invoke-Docker @('compose', 'version')).Code -ne 0) {
        Stop-Setup 'docker compose が使えません。Docker Desktop を新しくしてください（docker compose version で確かめられます）。'
    }
    if ((Invoke-Docker @('info')).Code -ne 0) {
        Stop-Setup 'Docker が動いていません。Docker Desktop を起動してから、もう一度実行してください。'
    }
}

function Test-ForgejoRunning {
    $r = Invoke-Docker @('compose', 'ps', '-q', '--status', 'running', 'forgejo')
    return ($r.Code -eq 0 -and $r.Out.Trim() -ne '')
}

function Wait-Init {
    [void](Invoke-Docker @('compose', 'wait', 'init'))
    $code = $null
    for ($i = 0; $i -lt 300; $i++) {
        $id = ((Invoke-Docker @('compose', 'ps', '-aq', 'init')).Out -split "`r?`n" | Where-Object { $_ })
        if ($id) {
            $id = @($id)[0].Trim()
            $state = (Invoke-Docker @('inspect', '-f', '{{.State.Status}}', $id)).Out.Trim()
            if ($state -eq 'exited') {
                $code = (Invoke-Docker @('inspect', '-f', '{{.State.ExitCode}}', $id)).Out.Trim()
                break
            }
        }
        Start-Sleep -Seconds 2
    }
    if ($code -ne '0') {
        Stop-Setup '初期設定（init）が失敗しました。docker compose logs init を見て、README の「困ったとき」を確かめてください。'
    }
}

# ---------------------------------------------------------------- addresses

function Get-LanAddresses {
    $found = @()
    try {
        $found = Get-NetIPAddress -AddressFamily IPv4 -ErrorAction Stop |
            Where-Object {
                $_.InterfaceAlias -notmatch '^(Loopback|vEthernet|Tailscale)' -and
                $_.InterfaceAlias -notmatch 'WSL|Docker|VirtualBox|VMware' -and
                $_.AddressState -eq 'Preferred'
            } |
            ForEach-Object { $_.IPAddress }
    } catch {
        $found = [Net.Dns]::GetHostAddresses([Net.Dns]::GetHostName()) |
            Where-Object { $_.AddressFamily -eq 'InterNetwork' } |
            ForEach-Object { $_.ToString() }
    }
    return @($found | Where-Object {
            $_ -notmatch '^(127\.|169\.254\.|100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.)'
        } | Select-Object -Unique)
}

# Read-only Tailscale calls; no Tailscale setting is changed.
function Get-TailscaleAddresses {
    $exe = (Get-Command tailscale -ErrorAction SilentlyContinue)
    $path = if ($exe) { $exe.Source } else { Join-Path $env:ProgramFiles 'Tailscale\tailscale.exe' }
    if (-not (Test-Path -LiteralPath $path)) { return @() }
    $out = @()
    try {
        $status = (& $path status --json 2>$null | Out-String) | ConvertFrom-Json
        if ($status.Self -and $status.Self.DNSName) { $out += $status.Self.DNSName.TrimEnd('.') }
    } catch { }
    try {
        $ip = (& $path ip -4 2>$null | Select-Object -First 1)
        if ($ip) { $out += $ip.Trim() }
    } catch { }
    return @($out | Where-Object { $_ })
}

function Select-RootUrl {
    $port = Get-EnvValue 'FORGEJO_HTTP_PORT'
    if (-not $port) { $port = '3000' }
    $candidates = @()
    foreach ($h in Get-TailscaleAddresses) { $candidates += [pscustomobject]@{ Host = $h; Label = 'Tailscale' } }
    foreach ($h in Get-LanAddresses) { $candidates += [pscustomobject]@{ Host = $h; Label = 'LAN' } }
    Write-Host ''
    Write-Host 'PC がこのサーバーにつなぐときのアドレスを決めます。すべての PC が同じアドレスを使います。'
    Write-Host '外からもつなぐなら Tailscale などの VPN のアドレス、家の中だけなら LAN のアドレスを選んでください。'
    $n = 0
    foreach ($c in $candidates) {
        $n++
        Write-Host ("  {0}) http://{1}:{2}/   ({3})" -f $n, $c.Host, $port, $c.Label)
    }
    if ($n -eq 0) { Write-Host '  （このマシンのアドレスを見つけられませんでした）' }
    if ($Yes) {
        if ($n -eq 0) { Stop-Setup "アドレスの候補がありません。-RootUrl http://<アドレス>:$port/ で指定してください。" }
        $pick = '1'
    } else {
        $pick = Read-Host "番号を選ぶか、アドレスを入力してください（例: http://nas.local:$port/）"
        if ($null -eq $pick) { $pick = '' }
        $pick = $pick.Trim()
    }
    if ($pick -eq '') { Stop-Setup 'アドレスが選ばれませんでした。-RootUrl で指定するか、-Yes で1つ目を使ってください。' }
    if ($pick -match '^\d+$') {
        $index = [int]$pick
        if ($index -lt 1 -or $index -gt $n) { Stop-Setup "その番号はありません: $pick" }
        return "http://$($candidates[$index - 1].Host):$port/"
    }
    $chosen = $pick
    if ($chosen -notmatch '^https?://') { $chosen = "http://$chosen" }
    if ($chosen -match '^(http://[^/:]+)(/.*)?$') { $chosen = "$($Matches[1]):$port$($Matches[2])" }
    return $chosen
}

function Format-RootUrl([string]$Url) {
    $Url = $Url.Trim()
    if (-not $Url.EndsWith('/')) { $Url += '/' }
    return $Url
}

# ---------------------------------------------------------------- API

function New-RandomText([string]$Chars, [int]$Length) {
    $rng = [Security.Cryptography.RNGCryptoServiceProvider]::new()
    $limit = 256 - (256 % $Chars.Length)
    $sb = [Text.StringBuilder]::new()
    $buffer = [byte[]]::new(1)
    try {
        while ($sb.Length -lt $Length) {
            $rng.GetBytes($buffer)
            if ($buffer[0] -lt $limit) { [void]$sb.Append($Chars[$buffer[0] % $Chars.Length]) }
        }
    } finally {
        $rng.Dispose()
    }
    return $sb.ToString()
}

# One API call from inside the forgejo container; user:password and body on
# curl's stdin. Returns the HTTP status.
function Invoke-Api([string]$Method, [string]$Path, [string]$Credential, [string]$Json) {
    $config = "url = `"http://127.0.0.1:3000/api/v1/$Path`"`n" +
        "request = `"$Method`"`n" +
        "user = `"$Credential`"`n" +
        "header = `"Content-Type: application/json`"`n" +
        "data = `"$($Json -replace '"', '\"')`"`n"
    # Try again before giving up when no HTTP status came back.
    $script:ApiError = ''
    for ($try = 1; $try -le 3; $try++) {
        $r = Invoke-Docker @('compose', 'exec', '-T', 'forgejo', 'sh', '-c',
            "$StripBom | curl -sS -o /dev/null -w '%{http_code}' -K -") $config
        $status = $r.Out.Trim()
        if ($status -match '^\d{3}$' -and $status -ne '000') { return $status }
        $script:ApiError = $r.Err.Trim()
        Start-Sleep -Seconds 1
    }
    return $status
}

function Invoke-Sql([string]$Query) {
    $r = Invoke-Docker @('compose', 'exec', '-T', '-u', 'git', 'forgejo', 'sh', '-c',
        "$StripBom | sqlite3 -readonly /data/gitea/forgejo.db") ($Query + "`n")
    if ($r.Code -ne 0) { return $null }
    return $r.Out.Trim()
}

function Get-LastTokenId([string]$Owner) {
    return Invoke-Sql "select coalesce(max(id),0) from access_token where uid=(select id from user where lower_name=lower('$Owner'));"
}

$script:PairOpen = $false
function Close-PairAccount {
    if ($script:PairOpen) {
        $script:PairOpen = $false
        $r = Invoke-Forgejo @('admin', 'user', 'delete', '--username', $Pair)
        if ($r.Code -ne 0) {
            Write-Warning "一時アカウント $Pair を消せませんでした。もう一度 setup.ps1 pair を実行すると消えます。"
        }
    }
}

# Create the pairing account with Forgejo's random password (read from
# stdout, kept only here) and set its password to $Secret.
function Open-PairAccount([string]$Secret) {
    [void](Invoke-Forgejo @('admin', 'user', 'delete', '--username', $Pair))
    $r = Invoke-Forgejo @('admin', 'user', 'create', '--admin', '--username', $Pair,
        '--email', "$Pair@pair.invalid", '--random-password', '--random-password-length', '40',
        '--must-change-password=false')
    if ($r.Code -ne 0) { Stop-Setup '一時アカウントを作れませんでした。サーバーが動いているか（docker compose ps）確かめてください。' }
    $first = $null
    if ($r.Out -match "generated random password is '([^']+)'") { $first = $Matches[1] }
    $r = $null
    if (-not $first) { Stop-Setup '一時アカウントの準備に失敗しました。' }
    $script:PairOpen = $true
    $status = Invoke-Api 'PATCH' "admin/users/$Pair" "${Pair}:$first" `
        "{`"login_name`":`"$Pair`",`"source_id`":0,`"password`":`"$Secret`",`"must_change_password`":false}"
    $first = $null
    if ($status -ne '200') {
        Close-PairAccount
        Stop-Setup "一時アカウントに合言葉を設定できませんでした（$status）。$($script:ApiError) もう一度実行してください。"
    }
}

function Invoke-Pair {
    if (-not (Test-ForgejoRunning)) { Stop-Setup 'サーバーが動いていません。先に setup.ps1 を実行してください。' }
    $owner = Get-OwnerName
    $url = Get-EnvValue 'FORGEJO_ROOT_URL'
    $before = Get-LastTokenId $owner
    if ($null -eq $before -or $before -notmatch '^\d+$') {
        Stop-Setup 'サーバーのデータベースを読めませんでした。少し待ってからもう一度実行してください。'
    }
    $passphrase = New-RandomText $Alphabet 10
    $result = 'timeout'
    $now = $null
    try {
        Open-PairAccount $passphrase
        $shown = $passphrase.Substring(0, 5) + '-' + $passphrase.Substring(5)
        $minutes = [int][Math]::Ceiling($Timeout / 60)
        Write-Host ''
        Write-Host '================================================================'
        Write-Host ' PC をつなぐ準備ができました。つなぐ PC のアプリで:'
        Write-Host '   設定 → アクセストークン →「サーバーのアドレスと合言葉で登録」'
        Write-Host ''
        Write-Host "   サーバーのアドレス : $url"
        Write-Host "   合言葉             : $shown"
        if ($owner -ne 'vcc') { Write-Host "   ユーザー名         : $owner" }
        Write-Host ''
        Write-Host ' を入れて「合言葉で登録」を押してください。'
        Write-Host " 合言葉は1回だけ、$minutes 分のあいだ使えます。使われるか時間が来ると、"
        Write-Host ' 使えなくなります（Ctrl+C でもすぐ止まります）。'
        Write-Host ' 別の PC をつなぐときは、もう一度  setup.ps1 pair  を実行します。'
        Write-Host '================================================================'
        Write-Host ''
        Write-Host '待っています…'
        $shown = $null
        $deadline = (Get-Date).AddSeconds($Timeout)
        while ($true) {
            $now = Get-LastTokenId $owner
            if ($now -match '^\d+$' -and [long]$now -gt [long]$before) { $result = 'used'; break }
            if ((Get-Date) -ge $deadline) { break }
            Start-Sleep -Seconds 2
        }
    } finally {
        # Also on Ctrl+C.
        Close-PairAccount
        $passphrase = $null
    }
    if ($result -eq 'used') {
        $name = Invoke-Sql "select name from access_token where id=$now;"
        if (-not $name) { $name = '不明' }
        Write-Host "つながりました（この PC 用のトークン: $name）。合言葉はもう使えません。"
        Write-Host 'PC をもう1台つなぐときは  setup.ps1 pair  を実行してください。'
        return
    }
    Write-Host '時間が来たので合言葉を使えなくしました。つなぐときは  setup.ps1 pair  をもう一度実行してください。'
    $script:ExitCode = 2
}

function Invoke-Password {
    if (-not (Test-ForgejoRunning)) { Stop-Setup 'サーバーが動いていません。先に setup.ps1 を実行してください。' }
    $owner = Get-OwnerName
    $new = New-RandomText 'ABCDEFGHJKMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789' 20
    $temp = New-RandomText $Alphabet 24
    try {
        Open-PairAccount $temp
        $status = Invoke-Api 'PATCH' "admin/users/$owner" "${Pair}:$temp" `
            "{`"login_name`":`"$owner`",`"source_id`":0,`"password`":`"$new`",`"must_change_password`":false}"
    } finally {
        Close-PairAccount
        $temp = $null
    }
    if ($status -ne '200') { Stop-Setup "パスワードを変えられませんでした（$status）。" }
    Write-Host ''
    Write-Host "管理者（$owner）のブラウザ用のパスワードを新しくしました。いま表示するだけで、どこにも保存しません:"
    Write-Host ''
    Write-Host "   $new"
    Write-Host ''
    Write-Host "$(Get-EnvValue 'FORGEJO_ROOT_URL') にブラウザでサインインするときに使います。アプリには要りません。"
}

function Invoke-Setup {
    Test-Docker
    if (-not (Test-Path -LiteralPath 'compose.yaml')) {
        Stop-Setup 'compose.yaml が見つかりません。server フォルダの中の setup.ps1 を実行してください。'
    }
    if (-not (Test-Path -LiteralPath '.env')) {
        if (Test-Path -LiteralPath '.env.example') { Copy-Item -LiteralPath '.env.example' -Destination '.env' }
        else { [IO.File]::WriteAllText((Join-Path $PSScriptRoot '.env'), '') }
    }
    $current = Get-EnvValue 'FORGEJO_ROOT_URL'
    if ($RootUrl) {
        $url = Format-RootUrl $RootUrl
    } elseif (Test-RootUrl $current) {
        $url = $current
    } else {
        $url = Format-RootUrl (Select-RootUrl)
    }
    if (-not (Test-RootUrl $url)) { Stop-Setup "アドレスの形が違います: $url（例: http://192.168.1.20:3000/）" }
    if ($url -ne $current) {
        if (Test-RootUrl $current) {
            Write-Host "注意: アドレスを $current から $url に変えます。つないだ PC は登録し直しが要ります。"
        }
        Set-EnvValue 'FORGEJO_ROOT_URL' $url
    }
    Write-Host 'サーバーを起動します（はじめてのときは、ダウンロードに数分かかります）…'
    & docker compose up -d
    if ($LASTEXITCODE -ne 0) {
        Stop-Setup '起動できませんでした。上のメッセージと README の「困ったとき」を確かめてください。'
    }
    Wait-Init
    Write-Host "サーバーが動いています: $url"
    Invoke-Pair
}

$script:ExitCode = 0
try {
    switch ($Action) {
        'help' { Show-Usage }
        'pair' { Test-Docker; Invoke-Pair }
        'password' { Test-Docker; Invoke-Password }
        default { Invoke-Setup }
    }
} catch {
    $text = $_.Exception.Message
    if (-not $text.StartsWith($SetupMark)) { throw }
    Write-Host ('エラー: ' + $text.Substring($SetupMark.Length))
    exit 1
}
exit $script:ExitCode
