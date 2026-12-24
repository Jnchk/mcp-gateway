param(
    [string]$RunScript = (Join-Path $env:APPDATA "mcp-gateway\run-gateway.ps1")
)

$action = New-ScheduledTaskAction -Execute "powershell.exe" `
    -Argument "-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$RunScript`""
$trigger = New-ScheduledTaskTrigger -AtLogOn
$settings = New-ScheduledTaskSettingsSet `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 1) `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries

Register-ScheduledTask `
    -TaskName "mcp-gateway" `
    -Action $action `
    -Trigger $trigger `
    -Settings $settings `
    -Description "mcp-gateway user session gateway" `
    -Force

Start-ScheduledTask -TaskName "mcp-gateway"
