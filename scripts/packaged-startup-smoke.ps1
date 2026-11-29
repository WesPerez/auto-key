param(
    [string]$ExePath = "",
    [int]$StartupWaitSeconds = 18,
    [int]$HiddenSoakSeconds = 35,
    [switch]$LifecycleOnly
)

$ErrorActionPreference = "Stop"
$projectRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if (-not $ExePath) {
    $ExePath = Join-Path $projectRoot "target\release\AutoKeyRust.exe"
}
$ExePath = (Resolve-Path $ExePath).Path

Add-Type @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class AutoKeyWindowProbe {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr hWnd, StringBuilder text, int count);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool DestroyWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] static extern uint GetMenuState(IntPtr menu, uint command, uint flags);
    public static bool AutostartChecked(long menu, uint command) { uint state = GetMenuState(new IntPtr(menu), command, 0); return state != uint.MaxValue && (state & 8) != 0; }
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr CreateWindowEx(uint exStyle, string cls, string title, uint style, int x, int y, int w, int h, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);
    [StructLayout(LayoutKind.Sequential)] struct INPUT { public uint type; public INPUTUNION data; }
    [StructLayout(LayoutKind.Explicit)] struct INPUTUNION { [FieldOffset(0)] public KEYBDINPUT key; [FieldOffset(0)] public MOUSEINPUT mouse; }
    [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT { public ushort vk, scan; public uint flags, time; public UIntPtr extra; }
    [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT { public int x, y; public uint data, flags, time; public UIntPtr extra; }
    [DllImport("user32.dll", SetLastError=true)] static extern uint SendInput(uint count, INPUT[] inputs, int size);
    static IntPtr probe, previousForeground;

    public static void BeginKeyboardProbe() {
        foreach (int key in new int[] { 0x10, 0x11, 0x12, 0x5B, 0x5C, 0x5A })
            if ((GetAsyncKeyState(key) & 0x8000) != 0) throw new Exception("Release modifiers and Z before running the smoke test");
        previousForeground = GetForegroundWindow();
        probe = CreateWindowEx(0, "STATIC", "AutoKey isolated keyboard verification", 0x10CF0000, 0, 0, 340, 100, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        if (probe == IntPtr.Zero || !SetForegroundWindow(probe) || GetForegroundWindow() != probe)
            throw new Exception("Cannot focus the isolated keyboard target");
    }
    static INPUT Key(ushort key, bool up) { return new INPUT { type=1, data=new INPUTUNION { key=new KEYBDINPUT { vk=key, flags=up ? 2u : 0u } } }; }
    public static void CtrlZ(int presses, int repeats) {
        if (GetForegroundWindow() != probe) throw new Exception("Keyboard target lost focus; input cancelled");
        var inputs = new List<INPUT>();
        inputs.Add(Key(0xA2, false));
        for (int i=0; i<presses; i++) {
            inputs.Add(Key(0x5A, false));
            for (int r=0; r<repeats; r++) inputs.Add(Key(0x5A, false));
            inputs.Add(Key(0x5A, true));
        }
        inputs.Add(Key(0xA2, true));
        var batch = inputs.ToArray();
        if (SendInput((uint)batch.Length, batch, Marshal.SizeOf(typeof(INPUT))) != batch.Length)
            throw new Exception("SendInput failed: " + Marshal.GetLastWin32Error());
    }
    public static void EndKeyboardProbe() {
        if (probe == IntPtr.Zero) return;
        if (GetForegroundWindow() == probe) SetForegroundWindow(previousForeground);
        DestroyWindow(probe); probe = IntPtr.Zero;
    }
    public static void CloseWindow(long handle) {
        if (!PostMessage(new IntPtr(handle), 0x0010, IntPtr.Zero, IntPtr.Zero)) throw new Exception("WM_CLOSE failed");
    }
    public static void ExitTray(long handle, int command, int expectedPid) {
        uint pid;
        GetWindowThreadProcessId(new IntPtr(handle), out pid);
        if (pid != expectedPid) throw new Exception("tray HWND is not owned by the staged process");
        if (!PostMessage(new IntPtr(handle), 0x0111, new IntPtr(command), IntPtr.Zero)) throw new Exception("tray WM_COMMAND failed");
    }

    public static string[] VisibleWindowsForProcess(int targetPid) {
        var result = new List<string>();
        EnumWindows(delegate(IntPtr hwnd, IntPtr ignored) {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            if (pid == targetPid && IsWindowVisible(hwnd)) {
                var title = new StringBuilder(512);
                GetWindowText(hwnd, title, title.Capacity);
                result.Add(hwnd.ToInt64() + "|" + title.ToString());
            }
            return true;
        }, IntPtr.Zero);
        return result.ToArray();
    }
}
"@

function Wait-Until([string]$Label, [scriptblock]$Condition, [int]$Seconds) {
    $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (& $Condition) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "Timed out waiting for $Label"
}

function Find-StagedProcess([string]$Path, [DateTime]$StartedAfter) {
    $escaped = $Path.Replace("\", "\\")
    Get-CimInstance Win32_Process -Filter "Name='AutoKeyRust.exe'" |
        Where-Object {
            $created = if ($_.CreationDate -is [DateTime]) {
                $_.CreationDate
            } else {
                [Management.ManagementDateTimeConverter]::ToDateTime($_.CreationDate)
            }
            $_.ExecutablePath -eq $Path -and
            $created -ge $StartedAfter
        } |
        Select-Object -First 1
}

$smokeId = ([guid]::NewGuid().ToString("N")).Substring(0, 10)
$smokeRoot = Join-Path ([IO.Path]::GetTempPath()) "autokey-rust-packaged-smoke-$smokeId"
$appRoot = Join-Path $smokeRoot "app"
$appData = Join-Path $smokeRoot "appdata"
$startupDir = Join-Path $appData "Microsoft\Windows\Start Menu\Programs\Startup"
$stagedExe = Join-Path $appRoot "AutoKeyRust.exe"
$linkPath = Join-Path $startupDir "AutoKey-Rust.lnk"
$firstPid = $null
$secondPid = $null
$originalAppDataRoot = $env:AUTOKEY_APPDATA_ROOT
$originalInstanceId = $env:AUTOKEY_INSTANCE_ID

New-Item -ItemType Directory -Path $appRoot,$startupDir | Out-Null
Copy-Item -LiteralPath $ExePath -Destination $stagedExe

try {
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($linkPath)
    $shortcut.TargetPath = $stagedExe
    $shortcut.Arguments = "--autostart"
    $shortcut.WorkingDirectory = $appRoot
    $shortcut.Save()

    $readBack = $shell.CreateShortcut($linkPath)
    if ($readBack.TargetPath -ne $stagedExe) { throw "shortcut target mismatch" }
    if ($readBack.Arguments -ne "--autostart") { throw "shortcut arguments mismatch" }
    if ($readBack.WorkingDirectory -ne $appRoot) { throw "shortcut working directory mismatch" }

    $env:AUTOKEY_APPDATA_ROOT = $appData
    $env:AUTOKEY_INSTANCE_ID = $smokeId
    $launchStarted = [DateTime]::Now.AddSeconds(-1)
    Start-Process -FilePath $linkPath -WindowStyle Hidden | Out-Null

    $firstProcess = $null
    Wait-Until "shortcut-launched process" {
        $script:firstProcess = Find-StagedProcess $stagedExe $launchStarted
        $null -ne $script:firstProcess
    } $StartupWaitSeconds
    $firstPid = [int]$firstProcess.ProcessId
    if ($firstProcess.CommandLine -notmatch '--autostart') {
        throw "shortcut-launched process is missing --autostart: $($firstProcess.CommandLine)"
    }

    $appLog = Join-Path $appData "AutoKey-Rust\logs\app.log"
    Wait-Until "startup and renderer log" {
        if (-not (Test-Path -LiteralPath $appLog)) { return $false }
        $content = Get-Content -LiteralPath $appLog -Raw
        $content.Contains("autostart=true") -and $content.Contains("active=glow")
    } $StartupWaitSeconds
    Wait-Until "autostart viewport hiding" {
        $content = Get-Content -LiteralPath $appLog -Raw
        $content.Contains("main viewport hidden after first render")
    } $StartupWaitSeconds

    Wait-Until "autostart main window hidden" {
        @([AutoKeyWindowProbe]::VisibleWindowsForProcess($firstPid) | Where-Object {
            ($_.Split('|', 2)[1]).Length -gt 0
        }).Count -eq 0
    } $StartupWaitSeconds

    if (-not $LifecycleOnly -and -not (Get-Content -LiteralPath $appLog -Raw).Contains("Ctrl+Z registered with MOD_NOREPEAT")) {
        throw "Ctrl+Z system registration failed; refusing to inject input"
    }
    $menuInfo = [regex]::Match((Get-Content -LiteralPath $appLog -Raw), 'menu=(\d+) autostart_command=(\d+)')
    if (-not $menuInfo.Success) { throw "native autostart menu diagnostics missing" }
    Wait-Until "hidden startup menu reflects verified shortcut" {
        [AutoKeyWindowProbe]::AutostartChecked([long]$menuInfo.Groups[1].Value, [uint32]$menuInfo.Groups[2].Value)
    } $StartupWaitSeconds
    $configDir = Join-Path $appData "AutoKey-Rust\configs"
    $defaultConfig = Get-ChildItem -LiteralPath $configDir -Filter '*.json' | Select-Object -First 1
    foreach ($name in @('smoke-a','smoke-b')) {
        Copy-Item -LiteralPath $defaultConfig.FullName -Destination (Join-Path $configDir "$name.json")
    }
    $statePath = Join-Path $appData "AutoKey-Rust\app-state.json"
    function Get-SwitchCount {
        @((Get-Content -LiteralPath $appLog) | Where-Object { $_ -match 'profile_switch: selected=' }).Count
    }
    $firstSwitchMs = $null
    if (-not $LifecycleOnly) {
        [AutoKeyWindowProbe]::BeginKeyboardProbe()
        $switchTimer = [Diagnostics.Stopwatch]::StartNew()
        [AutoKeyWindowProbe]::CtrlZ(1, 0)
        Wait-Until "first hidden Ctrl+Z switch" { (Get-SwitchCount) -eq 1 } 3
        $firstSwitchMs = $switchTimer.ElapsedMilliseconds
        if ((Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json).selected_config -ne 'smoke-a') {
            throw "first Ctrl+Z did not persist the next profile"
        }
        [AutoKeyWindowProbe]::CtrlZ(1, 8)
        Wait-Until "held-key repeat suppression" { (Get-SwitchCount) -ge 2 } 3
        Start-Sleep -Milliseconds 150
        if ((Get-SwitchCount) -ne 2) { throw "held Z triggered more than one switch" }
        [AutoKeyWindowProbe]::CtrlZ(20, 0)
        Wait-Until "all rapid Ctrl+Z presses" { (Get-SwitchCount) -eq 22 } 5
        if ((Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json).selected_config -ne 'smoke-a') {
            throw "rapid presses were lost, duplicated, or left the wrong active profile"
        }
        [AutoKeyWindowProbe]::EndKeyboardProbe()
    }
    $cpuBefore = (Get-Process -Id $firstPid).TotalProcessorTime.TotalSeconds
    $soakTimer = [Diagnostics.Stopwatch]::StartNew()
    while ($soakTimer.Elapsed.TotalSeconds -lt $HiddenSoakSeconds) {
        Start-Sleep -Milliseconds 500
        if (-not (Get-Process -Id $firstPid -ErrorAction SilentlyContinue)) { throw "process exited during hidden soak" }
        if (@([AutoKeyWindowProbe]::VisibleWindowsForProcess($firstPid) | Where-Object { ($_.Split('|',2)[1]).Length -gt 0 }).Count -ne 0) {
            throw "background shortcut unexpectedly showed the main window"
        }
    }
    $cpuAfter = (Get-Process -Id $firstPid).TotalProcessorTime.TotalSeconds
    $idleCpuOneCorePercent = [Math]::Round(($cpuAfter - $cpuBefore) / $soakTimer.Elapsed.TotalSeconds * 100, 2)
    if ($HiddenSoakSeconds -ge 10 -and $idleCpuOneCorePercent -gt 10) {
        throw "hidden idle event loop is busy: $idleCpuOneCorePercent percent of one CPU core"
    }

    $second = Start-Process -FilePath $stagedExe -PassThru -WindowStyle Hidden
    $secondPid = $second.Id
    if (-not $second.WaitForExit($StartupWaitSeconds * 1000)) {
        throw "second instance did not exit"
    }
    if ($second.ExitCode -ne 0) { throw "second instance exit code was $($second.ExitCode)" }

    Wait-Until "first instance wake" {
        @([AutoKeyWindowProbe]::VisibleWindowsForProcess($firstPid) | Where-Object {
            ($_.Split('|', 2)[1]).Length -gt 0
        }).Count -gt 0
    } $StartupWaitSeconds

    $logContent = Get-Content -LiteralPath $appLog -Raw
    if (-not $logContent.Contains("activation received; showing main viewport")) {
        throw "activation log was not written"
    }

    $visibleMain = @([AutoKeyWindowProbe]::VisibleWindowsForProcess($firstPid) | Where-Object { ($_.Split('|',2)[1]).Length -gt 0 })[0]
    [AutoKeyWindowProbe]::CloseWindow([long]$visibleMain.Split('|',2)[0])
    Wait-Until "close to tray keeps process alive" {
        (Get-Process -Id $firstPid -ErrorAction SilentlyContinue) -and
        @([AutoKeyWindowProbe]::VisibleWindowsForProcess($firstPid) | Where-Object { ($_.Split('|',2)[1]).Length -gt 0 }).Count -eq 0
    } $StartupWaitSeconds
    if (-not $LifecycleOnly) {
        [AutoKeyWindowProbe]::BeginKeyboardProbe()
        [AutoKeyWindowProbe]::CtrlZ(1, 0)
        Wait-Until "Ctrl+Z after closing to tray" { (Get-SwitchCount) -eq 23 } 3
        [AutoKeyWindowProbe]::EndKeyboardProbe()
    }
    $trayInfo = [regex]::Match((Get-Content -LiteralPath $appLog -Raw), 'tray_ready: hwnd=(\d+) exit_command=(\d+)')
    if (-not $trayInfo.Success) { throw "tray menu diagnostics missing" }
    [AutoKeyWindowProbe]::ExitTray([long]$trayInfo.Groups[1].Value, [int]$trayInfo.Groups[2].Value, $firstPid)
    Wait-Until "clean tray exit while hidden" { -not (Get-Process -Id $firstPid -ErrorAction SilentlyContinue) } $StartupWaitSeconds
    if (-not (Get-Content -LiteralPath $appLog -Raw).Contains('clean shutdown complete')) { throw "normal shutdown log missing" }
    if (Test-Path -LiteralPath (Join-Path $appData 'AutoKey-Rust\logs\active-session.txt')) { throw "session marker not cleared on normal exit" }

    [pscustomobject]@{
        PackagedStartupSmoke = $true
        ShortcutPath = $linkPath
        ShortcutTarget = $readBack.TargetPath
        ShortcutArguments = $readBack.Arguments
        ShortcutWorkingDirectory = $readBack.WorkingDirectory
        FirstProcessId = $firstPid
        FirstCommandLine = $firstProcess.CommandLine
        AutostartMainWindowHidden = $true
        SecondInstanceExitCode = $second.ExitCode
        FirstInstanceWakeVisible = $true
        HiddenCtrlZSwitches = if ($LifecycleOnly) { 'Not tested' } else { 23 }
        HeldKeyRepeatSuppressed = if ($LifecycleOnly) { 'Not tested' } else { $true }
        FirstHiddenSwitchMs = $firstSwitchMs
        CloseToTrayHotkeyWorks = if ($LifecycleOnly) { 'Not tested' } else { $true }
        HiddenTrayExitClean = $true
        HiddenAutostartMenuChecked = $true
        HiddenSoakSeconds = $HiddenSoakSeconds
        IdleCpuOneCorePercent = $idleCpuOneCorePercent
        MaxSwitchProcessingMs = (([regex]::Matches((Get-Content -LiteralPath $appLog -Raw), 'profile_switch: .*elapsed_ms=(\d+)') | ForEach-Object { [int]$_.Groups[1].Value }) | Measure-Object -Maximum).Maximum
        AppLog = $appLog
    } | Format-List
}
finally {
    [AutoKeyWindowProbe]::EndKeyboardProbe()
    $env:AUTOKEY_APPDATA_ROOT = $originalAppDataRoot
    $env:AUTOKEY_INSTANCE_ID = $originalInstanceId
    foreach ($pidToStop in @($secondPid, $firstPid)) {
        if ($pidToStop) {
            $process = Get-CimInstance Win32_Process -Filter "ProcessId=$pidToStop" -ErrorAction SilentlyContinue
            if ($process -and $process.ExecutablePath -eq $stagedExe) {
                Stop-Process -Id $pidToStop -Force -ErrorAction SilentlyContinue
                Wait-Process -Id $pidToStop -ErrorAction SilentlyContinue
            }
        }
    }
    if (Test-Path -LiteralPath $smokeRoot) {
        $resolvedRoot = (Resolve-Path -LiteralPath $smokeRoot).Path
        $tempPrefix = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
        if (-not $resolvedRoot.StartsWith($tempPrefix, [StringComparison]::OrdinalIgnoreCase) -or
            (Split-Path -Leaf $resolvedRoot) -ne "autokey-rust-packaged-smoke-$smokeId") {
            throw "refusing cleanup outside this smoke test's exact temporary directory"
        }
        $removed = $false
        for ($attempt = 0; $attempt -lt 20; $attempt++) {
            try {
                Remove-Item -LiteralPath $smokeRoot -Recurse -Force
                $removed = $true
                break
            } catch {
                Start-Sleep -Milliseconds 250
            }
        }
        if (-not $removed) {
            throw "could not remove smoke-owned root after process exit: $smokeRoot"
        }
    }
}
