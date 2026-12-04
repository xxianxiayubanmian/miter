param(
    [Parameter(Mandatory = $true)][string]$Archive,
    [Parameter(Mandatory = $true)][string]$Version
)
$ErrorActionPreference = 'Stop'
$archivePath = (Resolve-Path -LiteralPath $Archive).Path
$work = Join-Path $env:RUNNER_TEMP ('Miter smoke ' + [Guid]::NewGuid().ToString('N'))
$env:MISAKI_NATIVE_PROFILE = Join-Path $work 'workspace.json'
New-Item -ItemType Directory -Path $work | Out-Null
foreach ($var in 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA', 'XDG_CONFIG_HOME') {
    $dir = Join-Path $work $var
    New-Item -ItemType Directory -Path $dir | Out-Null
    [Environment]::SetEnvironmentVariable($var, $dir, 'Process')
}
$env:PATH = "$env:SystemRoot\System32;$env:SystemRoot"
$env:GSETTINGS_BACKEND = 'memory'
$env:GIO_USE_VFS = 'local'
$ready = Join-Path $work 'terminal-ready'
$command = "[IO.File]::WriteAllText('$($ready.Replace("'", "''"))', 'ready')"
$profile = @{
    autoLocal = $true
    shell = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
    shellArgs = @('-NoLogo', '-NoProfile', '-NoExit', '-Command', $command)
    localDirectory = $env:USERPROFILE
}
$profile | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $env:MISAKI_NATIVE_PROFILE -Encoding utf8NoBOM
$app = $null
try {
    Expand-Archive -LiteralPath $archivePath -DestinationPath $work
    $root = Join-Path $work 'Miter'
    $binary = Join-Path $root 'bin\miter.exe'
    $line = & $binary --version
    if ($LASTEXITCODE -ne 0 -or $line -ne "Miter $Version") { throw "Packaged CLI failed its version check: $line" }
    $launcher = Start-Process -FilePath (Join-Path $root 'Miter.exe') -WorkingDirectory $root -PassThru
    if (-not $launcher.WaitForExit(10000) -or $launcher.ExitCode -ne 0) { throw 'The desktop launcher did not start Miter' }
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    do {
        $app = Get-Process -Name 'miter' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq $binary } | Select-Object -First 1
        $windowReady = $app -and $app.MainWindowHandle -ne 0 -and $app.Responding
        $shellReady = (Test-Path -LiteralPath $ready) -and (Get-Content -LiteralPath $ready -Raw) -eq 'ready'
        if ($windowReady -and $shellReady) {
            Write-Host "PASS: packaged Miter $Version starts its GUI and a native ConPTY shell"
            exit 0
        }
        Start-Sleep -Milliseconds 250
    } until ([DateTime]::UtcNow -ge $deadline)
    throw "Packaged Miter did not become ready: PID=$($app.Id), responsive window=$windowReady, ConPTY shell=$shellReady"
} finally {
    Get-Process -Name 'miter' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq (Join-Path $work 'Miter\bin\miter.exe') } | ForEach-Object {
            if (-not $_.CloseMainWindow() -or -not $_.WaitForExit(3000)) { Stop-Process -Id $_.Id -Force }
        }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
