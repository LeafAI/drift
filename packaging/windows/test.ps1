# This test installs and uninstalls software only on a disposable Windows runner.
$ErrorActionPreference = "Stop"
$root = Join-Path $env:LOCALAPPDATA "Drift"
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
if ($env:GITHUB_ACTIONS -ne "true" -or (Test-Path $root) -or
    (Get-ItemProperty -Path $runKey -Name "LeafAI.Drift" -ErrorAction SilentlyContinue)) {
    throw "Requires a clean Windows CI user"
}

function Invoke-Installer($file, $arguments) {
    $result = Start-Process $file -ArgumentList $arguments -PassThru
    if (!$result.WaitForExit(60000)) { throw "Installer timeout" }
    if ($result.ExitCode -ne 0) { throw "$file exited with $($result.ExitCode)" }
}

function Wait-Drift([int]$previous = 0) {
    for ($i = 0; $i -lt 60; $i++) {
        $child = Get-CimInstance Win32_Process -Filter "Name='drift.exe'" |
            Where-Object { $_.ExecutablePath -eq "$root\drift.exe" -and $_.ProcessId -ne $previous }
        if ($child) {
            if ($child.CommandLine -notlike "* acp --listen 127.0.0.1:8765 --stream") {
                throw "Unexpected command line $($child.CommandLine)"
            }
            Write-Host "Drift running with PID $($child.ProcessId)"
            return $child.ProcessId
        }
        Start-Sleep -Milliseconds 500
    }
    throw "No new Drift process"
}

$msi = (Get-Item "dist/*.msi").FullName
$setup = (Get-Item "dist/*-setup.exe").FullName
$configDir = Join-Path $HOME ".drift"
New-Item -ItemType Directory -Path $configDir | Out-Null
@"
default_provider: mock
providers:
  mock:
    type: openai-compatible
    model: test
    api_key: unused
    base_url: http://127.0.0.1:1
"@ | Set-Content "$configDir/config.yaml"
try {
    Invoke-Installer "msiexec.exe" "/i `"$msi`" /qn /norestart /l*v install.log"
    $current = Wait-Drift
    $entry = Get-ItemPropertyValue -Path $runKey -Name "LeafAI.Drift"
    if ($entry -ne "`"$root\DriftAgent.exe`"") { throw "Unexpected login entry $entry" }
    Stop-Process -Id $current -Force
    Wait-Drift $current
    Invoke-Installer "msiexec.exe" "/x `"$msi`" /qn /norestart /l*v uninstall.log"
    Invoke-Installer $setup "/S"
    Wait-Drift
} catch {
    if (Test-Path uninstall.log) {
        Write-Host "=== uninstall.log ==="
        Get-Content uninstall.log -Tail 120
    } elseif (Test-Path install.log) {
        Write-Host "=== install.log ==="
        Get-Content install.log -Tail 100
    }
    throw
} finally {
    if (Test-Path "$root\DriftAgent.exe") {
        try {
            Invoke-Installer "msiexec.exe" "/x `"$msi`" /qn /norestart /l*v uninstall-cleanup.log"
        } catch {
            if (Test-Path uninstall-cleanup.log) {
                Write-Host "=== uninstall-cleanup.log ==="
                Get-Content uninstall-cleanup.log -Tail 120
            }
            throw
        }
    }
}
if ((Test-Path "$root\drift.exe") -or (Get-Process DriftAgent -ErrorAction SilentlyContinue) -or
    (Get-ItemProperty -Path $runKey -Name "LeafAI.Drift" -ErrorAction SilentlyContinue)) {
    throw "Incomplete uninstall"
}
