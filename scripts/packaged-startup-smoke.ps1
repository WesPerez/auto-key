param(
    [string]$ExePath = "",
    [int]$StartupWaitSeconds = 18,
    [int]$HiddenSoakSeconds = 35,
    [switch]$LifecycleOnly,
    [switch]$BackgroundOnly,
    [switch]$SkipProfileHotkey
)

$ErrorActionPreference = "Stop"
if ($BackgroundOnly) { $LifecycleOnly = $true }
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
    [DllImport("user32.dll")] static extern bool GetCursorPos(out POINT point);
    [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(POINT point);
    [DllImport("user32.dll")] static extern bool DestroyWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] static extern uint GetMenuState(IntPtr menu, uint command, uint flags);
    public static bool AutostartChecked(long menu, uint command) { uint state = GetMenuState(new IntPtr(menu), command, 0); return state != uint.MaxValue && (state & 8) != 0; }
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr CreateWindowEx(uint exStyle, string cls, string title, uint style, int x, int y, int w, int h, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);
    [StructLayout(LayoutKind.Sequential)] struct POINT { public int x, y; }
    [StructLayout(LayoutKind.Sequential)] struct INPUT { public uint type; public INPUTUNION data; }
    [StructLayout(LayoutKind.Explicit)] struct INPUTUNION { [FieldOffset(0)] public KEYBDINPUT key; [FieldOffset(0)] public MOUSEINPUT mouse; }
    [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT { public ushort vk, scan; public uint flags, time; public UIntPtr extra; }
    [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT { public int x, y; public uint data, flags, time; public UIntPtr extra; }
    [DllImport("user32.dll", SetLastError=true)] static extern uint SendInput(uint count, INPUT[] inputs, int size);
    static IntPtr probe, previousForeground;

    public static void BeginKeyboardProbe() {
        foreach (int key in new int[] { 0x10, 0x11, 0x12, 0x20, 0x5B, 0x5C, 0x5A })
            if ((GetAsyncKeyState(key) & 0x8000) != 0) throw new Exception("Release shortcut keys before running the smoke test");
        previousForeground = GetForegroundWindow();
        POINT cursor;
        if (!GetCursorPos(out cursor)) throw new Exception("Cannot read the pointer position");
        probe = CreateWindowEx(0, "STATIC", "AutoKey isolated keyboard verification", 0x10CF0000, cursor.x - 170, cursor.y - 50, 340, 100, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        if (probe == IntPtr.Zero || !SetForegroundWindow(probe) || GetForegroundWindow() != probe)
            throw new Exception("Cannot focus the isolated keyboard target");
    }
    static INPUT Key(ushort key, bool up) { return new INPUT { type=1, data=new INPUTUNION { key=new KEYBDINPUT { vk=key, flags=up ? 2u : 0u } } }; }
    public static void Shortcut(ushort[] modifiers, ushort key, int presses, int repeats) {
        if (GetForegroundWindow() != probe) throw new Exception("Keyboard target lost focus; input cancelled");
        if (key == 0x20) {
            POINT cursor;
            if (!GetCursorPos(out cursor) || WindowFromPoint(cursor) != probe)
                throw new Exception("Pointer left the isolated binding target; input cancelled");
        }
        var inputs = new List<INPUT>();
        foreach (ushort modifier in modifiers) inputs.Add(Key(modifier, false));
        for (int i=0; i<presses; i++) {
            inputs.Add(Key(key, false));
            for (int r=0; r<repeats; r++) inputs.Add(Key(key, false));
            inputs.Add(Key(key, true));
        }
        for (int i=modifiers.Length - 1; i>=0; i--) inputs.Add(Key(modifiers[i], true));
        var batch = inputs.ToArray();
        if (SendInput((uint)batch.Length, batch, Marshal.SizeOf(typeof(INPUT))) != batch.Length)
            throw new Exception("SendInput failed: " + Marshal.GetLastWin32Error());
    }
    public static void CtrlZ(int presses, int repeats) { Shortcut(new ushort[] { 0xA2 }, 0x5A, presses, repeats); }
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
$originalBackgroundSmoke = $env:AUTOKEY_BACKGROUND_SMOKE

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
    if ($BackgroundOnly) { $env:AUTOKEY_BACKGROUND_SMOKE = '1' }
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

    $appLog = Join-Path $appData "AutoKey-Rust\logs\diagnostic.log"
    Wait-Until "startup and renderer log" {
        if (-not (Test-Path -LiteralPath $appLog)) { return $false }
        $content = Get-Content -LiteralPath $appLog -Raw
        $content.Contains("autostart=true") -and $content.Contains("active=glow")
    } $StartupWaitSeconds
    if (-not $BackgroundOnly) { Wait-Until "autostart viewport hiding" {
        $content = Get-Content -LiteralPath $appLog -Raw
        $content.Contains("main viewport hidden after first render")
    } $StartupWaitSeconds }

    Wait-Until "autostart main window hidden" {
        @([AutoKeyWindowProbe]::VisibleWindowsForProcess($firstPid) | Where-Object {
            ($_.Split('|', 2)[1]).Length -gt 0
        }).Count -eq 0
    } $StartupWaitSeconds

    if (-not $LifecycleOnly) {
        $registeredLog = Get-Content -LiteralPath $appLog -Raw
        $shortcuts = @('Ctrl+Shift+Z', 'Ctrl+Alt+Space')
        if (-not $SkipProfileHotkey) { $shortcuts += 'Ctrl+Z' }
        foreach ($label in $shortcuts) {
            if (-not $registeredLog.Contains("$label registered with MOD_NOREPEAT")) {
                throw "$label system registration failed; refusing to inject input"
            }
        }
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
    function Get-ShortcutLogCount([string]$Text) {
        [regex]::Matches((Get-Content -LiteralPath $appLog -Raw), [regex]::Escape($Text)).Count
    }
    $firstSwitchMs = $null
    if (-not $LifecycleOnly) {
        [AutoKeyWindowProbe]::BeginKeyboardProbe()
        [AutoKeyWindowProbe]::Shortcut([uint16[]]@(0xA2, 0xA0), 0x5A, 1, 8)
        [AutoKeyWindowProbe]::Shortcut([uint16[]]@(0xA2, 0xA4), 0x20, 1, 8)
        Wait-Until 'global Ctrl+Shift+Z and Ctrl+Alt+Space' {
            (Get-ShortcutLogCount 'Ctrl+Shift+Z toggled repeat') -eq 1 -and
            (Get-ShortcutLogCount 'window_binding: gesture=accepted') -eq 1
        } 4
        [AutoKeyWindowProbe]::Shortcut([uint16[]]@(0xA4), 0x46, 1, 0)
        [AutoKeyWindowProbe]::Shortcut([uint16[]]@(), 0xA4, 1, 4)
        Wait-Until 'injected solo Alt and cancelled Alt chord' {
            (Get-ShortcutLogCount 'left_alt: release=accepted') -eq 1 -and
            (Get-ShortcutLogCount 'left_alt: release=other_input') -ge 1 -and
            (Get-ShortcutLogCount 'run_command: source=left_alt') -eq 1
        } 4
        if ((Get-ShortcutLogCount 'Ctrl+Shift+Z toggled repeat') -ne 1 -or
            (Get-ShortcutLogCount 'window_binding: gesture=accepted') -ne 1 -or
            (Get-SwitchCount) -ne 0) {
            throw 'A held chord fired more than once or selected the wrong action'
        }
        [AutoKeyWindowProbe]::EndKeyboardProbe()
    }
    if (-not $LifecycleOnly -and -not $SkipProfileHotkey) {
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

    if ($BackgroundOnly) {
        $second = Start-Process -FilePath $stagedExe -ArgumentList '--autostart' -PassThru -WindowStyle Hidden
    } else {
        $second = Start-Process -FilePath $stagedExe -PassThru -WindowStyle Hidden
    }
    $secondPid = $second.Id
    if (-not $second.WaitForExit($StartupWaitSeconds * 1000)) {
        throw "second instance did not exit"
    }
    if ($second.ExitCode -ne 0) { throw "second instance exit code was $($second.ExitCode)" }

    if (-not $BackgroundOnly) {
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
    }
    if (-not $LifecycleOnly -and -not $SkipProfileHotkey) {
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
    $diagnosticContent = Get-Content -LiteralPath $appLog -Raw
    if ($diagnosticContent -notmatch '\[\d{4}-\d{2}-\d{2}T[^\]]+Z\] unix_ms=\d+ pid=\d+ level=INFO' -or
        -not $diagnosticContent.Contains('schema=1') -or
        -not $diagnosticContent.Contains('per_press_logging=false')) { throw 'diagnostic format or policy missing' }
    if ((Get-Item -LiteralPath $appLog).Length -gt 4MB) { throw 'diagnostic file exceeded its limit' }
    if ($BackgroundOnly) { Copy-Item -LiteralPath $appLog -Destination (Join-Path $projectRoot 'target\diagnostic-smoke.log') -Force }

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
        FirstInstanceWakeVisible = if ($BackgroundOnly) { 'Skipped: background only' } else { $true }
        HiddenCtrlZSwitches = if ($LifecycleOnly -or $SkipProfileHotkey) { 'Not tested' } else { 23 }
        HiddenInjectedShortcuts = if ($LifecycleOnly) { 'Not tested' } else { $true }
        HeldKeyRepeatSuppressed = if ($LifecycleOnly) { 'Not tested' } else { $true }
        FirstHiddenSwitchMs = $firstSwitchMs
        CloseToTrayHotkeyWorks = if ($LifecycleOnly -or $SkipProfileHotkey) { 'Not tested' } else { $true }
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
    $env:AUTOKEY_BACKGROUND_SMOKE = $originalBackgroundSmoke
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
