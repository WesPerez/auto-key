[CmdletBinding()]
param([switch]$StopOnly)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$release = Join-Path $root 'target\release\AutoKeyRust.exe'
$dist = Join-Path $root 'dist'
$published = Join-Path $dist 'AutoKeyRust.exe'
$obsolete = Join-Path $dist 'AutoKeyRust-20slots.exe'

function Get-ReleaseHash([string]$Path) {
    $stream = [IO.File]::OpenRead($Path)
    $algorithm = [Security.Cryptography.SHA256]::Create()
    try {
        return [BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-', '')
    } finally {
        $algorithm.Dispose()
        $stream.Dispose()
    }
}

if (-not $StopOnly -and -not (Test-Path -LiteralPath $release -PathType Leaf)) {
    throw "Missing release build: $release"
}

$knownPaths = @($published, $obsolete, $release, (Join-Path $root 'target\debug\AutoKeyRust.exe'))
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class AutoKeyReleaseWindow {
    [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool QueryFullProcessImageName(IntPtr process, uint flags, StringBuilder path, ref uint size);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr process);
    public static string ImagePath(uint pid) {
        var process = OpenProcess(0x1000, false, pid);
        if (process == IntPtr.Zero) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        try {
            uint size = 32768; var path = new StringBuilder((int)size);
            if (!QueryFullProcessImageName(process, 0, path, ref size)) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            return path.ToString();
        } finally { CloseHandle(process); }
    }
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool MoveFileEx(string existing, string destination, uint flags);
    public static uint Owner(IntPtr hwnd) {
        uint pid; GetWindowThreadProcessId(hwnd, out pid); return pid;
    }
    public static void Replace(string existing, string destination) {
        if (!MoveFileEx(existing, destination, 9)) {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        }
    }
}
"@

foreach ($running in Get-CimInstance Win32_Process -Filter "Name='AutoKeyRust.exe' OR Name='AutoKeyRust-20slots.exe'") {
    # CIM/Get-Process omit image paths for elevated processes. Limited query
    # access can verify them without elevation; never silently miss a live EXE.
    $imagePath = $running.ExecutablePath
    if (-not $imagePath) { $imagePath = [AutoKeyReleaseWindow]::ImagePath($running.ProcessId) }
    if ($imagePath -notin $knownPaths) { continue }
    $app = Get-Process -Id $running.ProcessId -ErrorAction SilentlyContinue
    if (-not $app -or $app.HasExited) { continue }
    if ([AutoKeyReleaseWindow]::ImagePath($app.Id) -notin $knownPaths) { throw "Could not verify executable for PID $($app.Id)" }

    # Older releases signal true shutdown through the tray menu. The PID and HWND
    # owner must both match the process with the verified application path.
    $quitSent = $false
    $log = Join-Path $env:APPDATA 'AutoKey-Rust\logs\app.log'
    $diagnostic = Join-Path $env:APPDATA 'AutoKey-Rust\logs\diagnostic.log'
    foreach ($logFile in @($diagnostic, $log, "$log.1")) {
        if (-not (Test-Path -LiteralPath $logFile -PathType Leaf)) { continue }
        $pattern = '(?m)pid=' + $app.Id + '\b[^\r\n]*?tray_ready: hwnd=(\d+) exit_command=(\d+)'
        $entries = [regex]::Matches([string](Get-Content -LiteralPath $logFile -Raw), $pattern)
        if ($entries.Count -gt 0) {
            $entry = $entries[$entries.Count - 1]
            $hwnd = [IntPtr][long]$entry.Groups[1].Value
            if ([AutoKeyReleaseWindow]::Owner($hwnd) -eq $app.Id) {
                $command = [IntPtr][long]$entry.Groups[2].Value
                $quitSent = [AutoKeyReleaseWindow]::PostMessage($hwnd, 0x0111, $command, [IntPtr]::Zero)
            }
        }
        if ($quitSent) { break }
    }
    if (-not $quitSent) { $quitSent = $app.CloseMainWindow() }
    if (-not $app.HasExited -and (-not $quitSent -or -not $app.WaitForExit(15000))) {
        throw "PID $($app.Id) did not exit cleanly. Exit AutoKeyRust from its tray menu before publishing."
    }
    Write-Host "Exited $imagePath (PID $($running.ProcessId))"
}
if ($StopOnly) { return }

New-Item -ItemType Directory -Path $dist -Force | Out-Null
if (Test-Path -LiteralPath $obsolete -PathType Leaf) {
    # Do not silently invalidate a user's existing startup entry.
    $startup = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Startup'
    $shortcut = Join-Path $startup 'AutoKey-Rust.lnk'
    if (Test-Path -LiteralPath $shortcut -PathType Leaf) {
        $shell = New-Object -ComObject WScript.Shell
        if ($shell.CreateShortcut($shortcut).TargetPath -eq $obsolete) {
            throw "Startup still uses $obsolete. Point it to $published before removing the old copy."
        }
    }
    $registered = Get-ScheduledTask | Where-Object {
        $_.Actions | Where-Object { $_.Execute -and $_.Execute.Trim('"') -eq $obsolete }
    }
    if ($registered) {
        throw "A scheduled task still uses $obsolete. Point it to $published before removing the old copy."
    }
}

$hash = Get-ReleaseHash $release
$stage = Join-Path $dist ('.publish-' + [guid]::NewGuid().ToString('N') + '.tmp')
try {
    Copy-Item -LiteralPath $release -Destination $stage
    if ((Get-ReleaseHash $stage) -ne $hash) {
        throw 'Copied executable does not match the release build.'
    }
    [AutoKeyReleaseWindow]::Replace($stage, $published)
    if ((Get-ReleaseHash $published) -ne $hash) {
        throw 'Published executable does not match the release build.'
    }
    if (Test-Path -LiteralPath $obsolete -PathType Leaf) {
        Remove-Item -LiteralPath $obsolete
    }
    Write-Host "Published $published"
    Write-Host "SHA-256 $hash"
} finally {
    if (Test-Path -LiteralPath $stage -PathType Leaf) {
        Remove-Item -LiteralPath $stage
    }
}
