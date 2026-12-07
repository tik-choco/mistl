#Requires -Version 7.4
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$baseUrl = ([string]$env:MISTL_FIRST_RUN_BASE_URL).Trim()
$model = ([string]$env:MISTL_FIRST_RUN_MODEL).Trim()
if (!$baseUrl) {
    throw 'Set MISTL_FIRST_RUN_BASE_URL to an OpenAI-compatible base URL, such as http://127.0.0.1:11434/v1.'
}
if (!$model) {
    throw 'Set MISTL_FIRST_RUN_MODEL to the exact model ID your endpoint serves.'
}
$uri = $null
if ($baseUrl -notmatch '^https?://' -or $baseUrl -match '[\s\x00-\x1f\\?#]' -or
    ![uri]::TryCreate($baseUrl, [UriKind]::Absolute, [ref]$uri) -or
    !$uri.Host -or $baseUrl -match '^https?://[^/]*@' -or $uri.Port -eq 0) {
    throw 'MISTL_FIRST_RUN_BASE_URL must be an HTTP(S) base URL without credentials, a query or a fragment.'
}
$mistl = (Get-Command mistl -CommandType Application -ErrorAction Ignore | Select-Object -First 1).Source
if (!$mistl) { throw 'Put the mistl executable on PATH.' }

$demo = [IO.Directory]::CreateTempSubdirectory('mistl-first-run.').FullName
$notes = Join-Path $demo 'notes'
$restored = Join-Path $demo 'restored'
$state = Join-Path $demo 'state'
$repo = Split-Path -Parent $PSScriptRoot
New-Item -ItemType Directory -Path $notes, $restored | Out-Null
Copy-Item -Path (Join-Path $repo 'examples/first-run/*.md') -Destination $notes
Write-Host "First-run files: $demo"

$instanceArgs = @('--instance', 'first-run', '--state-dir', $state, '--no-tray')
function Invoke-Mistl {
    & $mistl @instanceArgs @args
    if ($LASTEXITCODE -ne 0) { throw "mistl $($args[0]) failed (exit $LASTEXITCODE)." }
}

$channel = (((Invoke-Mistl build-info) -join "`n") | ConvertFrom-Json).channel
$configDir = Join-Path $state "$channel/first-run/config"
New-Item -ItemType Directory -Force -Path $configDir | Out-Null
$urlString = ConvertTo-Json -InputObject $baseUrl -Compress
$modelString = ConvertTo-Json -InputObject $model -Compress
$apiKey = $env:MISTL_FIRST_RUN_API_KEY
$keyString = ConvertTo-Json -InputObject ([string]$apiKey) -Compress
@"
[ai]
default_ref = { provider_id = "first-run-http", model = $modelString }
api_listen = "127.0.0.1:0"

[[ai.providers]]
id = "first-run-http"
base_url = $urlString
api_key = $keyString
models = [$modelString]

[ui]
enabled = false
[web]
enabled = false
[update]
auto_check = false
auto_apply = false
auto_restart = false
"@ | Set-Content -LiteralPath (Join-Path $configDir 'config.toml') -Encoding utf8

$manifest = Join-Path $demo 'cids.tsv'
$summary = Join-Path $demo 'summary.md'
$followUp = Join-Path $demo 'follow-up.txt'
$saved = [ordered]@{}
function Save-Document($path) {
    $name = Split-Path -Leaf $path
    $cid = Invoke-Mistl store put $path
    if ($cid -isnot [string] -or $cid -cnotmatch '^b[a-z2-7]+$') {
        throw "Expected a CID from store put for $path."
    }
    $saved[$name] = @{ Cid = $cid; Path = $path }
    Add-Content -LiteralPath $manifest -Value "$cid`t$name" -Encoding utf8
    Write-Host "$cid  $name"
}

function Save-AgentReply($prompt, $path) {
    & $mistl @instanceArgs agent --approval ask -p $prompt > $path
    if ($LASTEXITCODE -ne 0) { throw "mistl agent failed (exit $LASTEXITCODE)." }
    if ([string]::IsNullOrWhiteSpace((Get-Content -LiteralPath $path -Raw -Encoding utf8))) {
        throw 'The Agent returned an empty answer. Check the configured endpoint and model.'
    }
}

$started = $false
$env:MISTL_FIRST_RUN_API_KEY = $null
try {
    Invoke-Mistl autostart disable
    $started = $true
    Invoke-Mistl daemon start
    Invoke-Mistl network status
    foreach ($note in (Get-ChildItem -LiteralPath $notes -Filter '*.md' -File)) { Save-Document $note.FullName }

    Invoke-Mistl network on
    $ready = $false
    for ($attempt = 0; $attempt -lt 30; $attempt++) {
        # daemon status leaves startup to the restarting daemon.
        try {
            $status = ((Invoke-Mistl daemon status 2>$null) -join "`n") | ConvertFrom-Json
            $ready = $status.network.state -eq 'on'
        }
        catch { $ready = $false }
        if ($ready) { break }
        Start-Sleep -Seconds 1
    }
    if (!$ready) { throw 'The connection switch did not complete. Check daemon status and the daemon log in the first-run files.' }
    Invoke-Mistl ai serve start
    Invoke-Mistl ai status

    Push-Location -LiteralPath $notes
    try {
        Save-AgentReply 'Use read_file to read desk-garden.md, reading-corner.md and weekend-plan.md. Summarize the plans in three Markdown bullets and include the first Saturday task. Return only the summary.' $summary
    } finally { Pop-Location }
    Save-Document $summary

    Invoke-Mistl daemon restart
    Invoke-Mistl store ls
    foreach ($name in $saved.Keys) {
        $output = Join-Path $restored $name
        $document = $saved[$name]
        Invoke-Mistl store get $document.Cid --output $output
        if ((Get-FileHash -LiteralPath $output).Hash -ne (Get-FileHash -LiteralPath $document.Path).Hash) {
            throw "Restored $name differs from the original."
        }
    }

    Push-Location -LiteralPath $restored
    try {
        Save-AgentReply 'Use read_file to read the restored summary.md and weekend-plan.md. What is the first Saturday task? Answer in one sentence.' $followUp
    } finally { Pop-Location }
    Get-Content -LiteralPath $followUp -Encoding utf8
    Write-Host "Summary and all notes were restored and matched the originals. Files: $demo"
} finally {
    if ($started) {
        try { Invoke-Mistl daemon stop | Out-Null }
        catch { Write-Warning "Could not stop the first-run daemon. See the daemon log in $demo." }
    }
    $env:MISTL_FIRST_RUN_API_KEY = $apiKey
}
