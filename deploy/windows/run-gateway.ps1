param(
    [string]$EnvFile = (Join-Path $env:APPDATA "mcp-gateway\env"),
    [string]$Config  = (Join-Path $env:APPDATA "mcp-gateway\config.json"),
    [string]$Binary  = (Join-Path $env:USERPROFILE ".me\bin\mcp-gateway.exe")
)

# The gateway expands ${NAME} references from the process environment.
if (Test-Path -LiteralPath $EnvFile) {
    foreach ($line in Get-Content -LiteralPath $EnvFile) {
        $trimmed = $line.Trim()
        if (-not $trimmed -or $trimmed.StartsWith("#")) { continue }
        $eq = $trimmed.IndexOf("=")
        if ($eq -lt 1) { continue }
        $name = $trimmed.Substring(0, $eq).Trim()
        $value = $trimmed.Substring($eq + 1)
        [Environment]::SetEnvironmentVariable($name, $value, "Process")
    }
}

$logDir = Join-Path $env:LOCALAPPDATA "mcp-gateway"
New-Item -ItemType Directory -Force -Path $logDir | Out-Null
& $Binary --config $Config *>> (Join-Path $logDir "gateway.log")
