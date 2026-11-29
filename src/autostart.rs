use anyhow::{bail, Context, Result};
use once_cell::sync::Lazy;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_WRITE};
use winreg::RegKey;

pub const STARTUP_LINK_NAME: &str = "AutoKey-Rust.lnk";
pub const STARTUP_ARGUMENT: &str = "--autostart";
const TASK_PATH: &str = r"\";

const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(30);
const STATUS_CACHE_TTL: Duration = Duration::from_secs(30);
const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED_RUN: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const STARTUP_APPROVED_RUN32: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run32";
const STARTUP_APPROVED_FOLDER: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder";
const CURRENT_RUN_VALUE: &str = "AutoKeyRust";
const LEGACY_RUST_RUN_VALUE: &str = "{A1B2C3D4-E5F6-7890-ABCD-EF1234567890}";
const LEGACY_CSHARP_RUN_VALUE: &str = "AutoKey";

static STATUS_CACHE: Lazy<Mutex<Option<(Instant, AutostartStatus)>>> =
    Lazy::new(|| Mutex::new(None));
static STATUS_REFRESHING: AtomicBool = AtomicBool::new(false);
static OPERATION_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub supported: bool,
    pub enabled: bool,
    pub link_path: PathBuf,
    pub target_path: PathBuf,
    pub arguments: String,
    pub working_dir: PathBuf,
    pub backend: Option<AutostartBackend>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartBackend {
    StartupShortcut,
    ElevatedScheduledTask,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct ShortcutInfo {
    target: PathBuf,
    arguments: String,
    working_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct ScheduledTaskInfo {
    target: PathBuf,
    arguments: String,
    working_dir: PathBuf,
    run_level: String,
    state: String,
    execution_time_limit: String,
    disallow_start_on_batteries: bool,
    stop_on_batteries: bool,
}

impl ScheduledTaskInfo {
    fn has_resident_settings(&self) -> bool {
        matches!(self.execution_time_limit.as_str(), "PT0S" | "PT0M" | "PT0H")
            && !self.disallow_start_on_batteries
            && !self.stop_on_batteries
    }
}

#[derive(Debug, Clone)]
struct StartupManager {
    link_path: PathBuf,
    target_path: PathBuf,
    arguments: String,
    working_dir: PathBuf,
    task_name: String,
    isolated: bool,
}

impl StartupManager {
    fn current() -> Result<Self> {
        let override_root = std::env::var_os("AUTOKEY_APPDATA_ROOT");
        let isolated = override_root.is_some();
        let appdata = override_root
            .or_else(|| std::env::var_os("APPDATA"))
            .context("APPDATA 未设置")?;
        let target_path = std::env::current_exe().context("无法确定程序路径")?;
        let working_dir = target_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        Ok(Self {
            link_path: startup_link_path_from_appdata(appdata),
            target_path,
            arguments: STARTUP_ARGUMENT.to_owned(),
            working_dir,
            task_name: scheduled_task_name(),
            isolated,
        })
    }

    fn status(&self) -> Result<AutostartStatus> {
        let shortcut = read_shortcut_info(&self.link_path)?;
        let task = self.read_task()?;
        Ok(self.status_from_info(shortcut, self.shortcut_disabled(), task))
    }

    fn read_task(&self) -> Result<Option<ScheduledTaskInfo>> {
        if self.isolated {
            return Ok(None);
        }
        read_scheduled_task(&self.task_name)
    }

    fn shortcut_disabled(&self) -> bool {
        !self.isolated && startup_folder_disabled()
    }

    fn matches_shortcut(&self, shortcut: &ShortcutInfo) -> bool {
        same_path(&shortcut.target, &self.target_path)
            && shortcut
                .arguments
                .trim()
                .eq_ignore_ascii_case(&self.arguments)
            && same_path(&shortcut.working_dir, &self.working_dir)
    }

    fn matches_task(&self, task: &ScheduledTaskInfo) -> bool {
        same_path(&task.target, &self.target_path)
            && task.arguments.trim().eq_ignore_ascii_case(&self.arguments)
            && same_path(&task.working_dir, &self.working_dir)
            && task.run_level.eq_ignore_ascii_case("Highest")
    }

    fn refresh_status(&self) -> Result<AutostartStatus> {
        let shortcut = read_shortcut_info(&self.link_path)?;
        let mut task = self.read_task()?;
        if task
            .as_ref()
            .is_some_and(|task| self.matches_task(task) && !task.has_resident_settings())
        {
            if current_process_is_elevated() {
                repair_scheduled_task_settings(self)?;
                task = self.read_task()?;
                if !task
                    .as_ref()
                    .is_some_and(|task| self.matches_task(task) && task.has_resident_settings())
                {
                    bail!("开机启动计划任务的常驻设置验证失败");
                }
                crate::logging::log_event(
                    "autostart",
                    "repaired resident task settings: unlimited runtime; battery allowed",
                );
            } else {
                crate::logging::log_error("autostart", &"existing startup task has runtime/battery limits; launch this executable as administrator once to repair");
            }
        }
        Ok(self.status_from_info(shortcut, self.shortcut_disabled(), task))
    }

    fn status_from_info(
        &self,
        info: Option<ShortcutInfo>,
        disabled_by_windows: bool,
        task: Option<ScheduledTaskInfo>,
    ) -> AutostartStatus {
        let shortcut_enabled =
            !disabled_by_windows && info.is_some_and(|info| self.matches_shortcut(&info));
        let task_enabled = task.is_some_and(|task| {
            self.matches_task(&task) && !task.state.eq_ignore_ascii_case("Disabled")
        });
        let backend = if task_enabled {
            Some(AutostartBackend::ElevatedScheduledTask)
        } else if shortcut_enabled {
            Some(AutostartBackend::StartupShortcut)
        } else {
            None
        };
        AutostartStatus {
            supported: cfg!(windows),
            enabled: backend.is_some(),
            link_path: self.link_path.clone(),
            target_path: self.target_path.clone(),
            arguments: self.arguments.clone(),
            working_dir: self.working_dir.clone(),
            backend,
        }
    }

    fn set_enabled(&self, enabled: bool) -> Result<AutostartStatus> {
        let shortcut = read_shortcut_info(&self.link_path)?;
        let task = self.read_task()?;
        let current =
            self.status_from_info(shortcut.clone(), self.shortcut_disabled(), task.clone());
        if enabled {
            let elevated = !self.isolated && current_process_is_elevated();
            let desired_backend = desired_backend(elevated);
            match (desired_backend, current.backend) {
                (AutostartBackend::ElevatedScheduledTask, _) => {
                    match task {
                        Some(task) if self.matches_task(&task) => {
                            if !task.has_resident_settings() {
                                repair_scheduled_task_settings(self)?;
                            }
                            if task.state.eq_ignore_ascii_case("Disabled") {
                                change_matching_task(self, true)?;
                            }
                        }
                        Some(_) => bail!("同名开机启动计划任务指向不同的程序或参数，已保留原任务"),
                        None => write_scheduled_task(
                            &self.task_name,
                            &self.target_path,
                            &self.arguments,
                            &self.working_dir,
                        )?,
                    }
                    // Keep the shortcut and all legacy Run entries until the task has
                    // been read back, including its runtime and battery settings.
                    let verified = self.read_task()?.is_some_and(|task| {
                        self.matches_task(&task)
                            && task.has_resident_settings()
                            && !task.state.eq_ignore_ascii_case("Disabled")
                    });
                    if !verified {
                        bail!("开机启动计划任务写入后验证失败，已保留旧自启入口");
                    }
                    self.remove_matching_shortcut()?;
                }
                (
                    AutostartBackend::StartupShortcut,
                    Some(AutostartBackend::ElevatedScheduledTask),
                ) => {}
                (AutostartBackend::StartupShortcut, _) => {
                    if self.link_path.try_exists()? {
                        if !shortcut
                            .as_ref()
                            .is_some_and(|info| self.matches_shortcut(info))
                        {
                            bail!("同名开机启动快捷方式指向不同的程序或参数，已保留原快捷方式");
                        }
                    } else {
                        write_verified_shortcut(self)?;
                    }
                    if !self.isolated {
                        clear_startup_folder_approval()?;
                    }
                }
            }
        } else {
            // Remove the administrator task first: if access is denied, the
            // ordinary shortcut must not disappear while the toggle reports failure.
            if task.as_ref().is_some_and(|task| {
                self.matches_task(task) && !task.state.eq_ignore_ascii_case("Disabled")
            }) {
                change_matching_task(self, false)?;
            }
            let removed_shortcut = self.remove_matching_shortcut()?;
            if removed_shortcut && !self.isolated {
                clear_startup_folder_approval()?;
            }
        }

        let verified = self.status()?;
        if verified.enabled != enabled {
            bail!(
                "开机启动快捷方式写入后验证失败: link={} target={} args={} working_dir={}",
                verified.link_path.display(),
                verified.target_path.display(),
                verified.arguments,
                verified.working_dir.display()
            );
        }
        if !self.isolated {
            cleanup_previous_registry_autostart()
                .context("新自启状态已验证，但清理旧版注册表自启入口失败")?;
        }
        Ok(verified)
    }

    fn remove_matching_shortcut(&self) -> Result<bool> {
        let Some(info) = read_shortcut_info(&self.link_path)? else {
            return Ok(false);
        };
        if self.matches_shortcut(&info) {
            fs::remove_file(&self.link_path).context("无法删除开机启动快捷方式")?;
            return Ok(true);
        }
        Ok(false)
    }
}

pub fn is_enabled() -> bool {
    let mut enabled = false;
    if let Ok(cache) = STATUS_CACHE.lock() {
        if let Some((checked_at, status)) = cache.as_ref() {
            enabled = status.enabled;
            if checked_at.elapsed() < STATUS_CACHE_TTL {
                return enabled;
            }
        }
    }
    // Startup-folder COM and Task Scheduler PowerShell queries can take seconds.
    // Keep them off the GUI thread, returning the last known value meanwhile.
    if !STATUS_REFRESHING.swap(true, Ordering::AcqRel) {
        let spawned = thread::Builder::new()
            .name("autostart-status".to_owned())
            .spawn(|| {
                let _operation = OPERATION_LOCK
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let result = StartupManager::current().and_then(|manager| manager.refresh_status());
                if let Ok(mut cache) = STATUS_CACHE.lock() {
                    let status = match result {
                        Ok(status) => status,
                        Err(error) => {
                            crate::logging::log_error("autostart_status", &error);
                            cache
                                .as_ref()
                                .map(|(_, status)| status.clone())
                                .unwrap_or_else(unsupported_status)
                        }
                    };
                    *cache = Some((Instant::now(), status));
                }
                STATUS_REFRESHING.store(false, Ordering::Release);
            });
        if let Err(error) = spawned {
            STATUS_REFRESHING.store(false, Ordering::Release);
            crate::logging::log_error("autostart_status_worker", &error);
        }
    }
    enabled
}

pub fn toggle_enabled() -> Result<AutostartStatus> {
    let _operation = OPERATION_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let manager = StartupManager::current()?;
    let enabled = !manager.status()?.enabled;
    let status = manager.set_enabled(enabled)?;
    if let Ok(mut cache) = STATUS_CACHE.lock() {
        *cache = Some((Instant::now(), status.clone()));
    }
    Ok(status)
}

fn unsupported_status() -> AutostartStatus {
    AutostartStatus {
        supported: false,
        enabled: false,
        link_path: PathBuf::new(),
        target_path: PathBuf::new(),
        arguments: STARTUP_ARGUMENT.to_owned(),
        working_dir: PathBuf::new(),
        backend: None,
    }
}

pub fn startup_link_path_from_appdata(appdata: impl AsRef<Path>) -> PathBuf {
    appdata
        .as_ref()
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
        .join(STARTUP_LINK_NAME)
}

fn read_shortcut_info(path: &Path) -> Result<Option<ShortcutInfo>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let script = format!(
        "$s=New-Object -ComObject WScript.Shell; \
         $l=$s.CreateShortcut({}); \
         [pscustomobject]@{{target=[string]$l.TargetPath;arguments=[string]$l.Arguments; \
         working_dir=[string]$l.WorkingDirectory}} | ConvertTo-Json -Compress",
        ps_quote(path)
    );
    let output = run_powershell(&script)?;
    let info: ShortcutInfo = serde_json::from_str(&output).context("无法解析启动快捷方式的内容")?;
    Ok((!info.target.as_os_str().is_empty()).then_some(info))
}

fn write_shortcut(
    link_path: &Path,
    target_path: &Path,
    arguments: &str,
    working_dir: &Path,
) -> Result<()> {
    let script = format!(
        "$s=New-Object -ComObject WScript.Shell; \
         $l=$s.CreateShortcut({}); \
         $l.TargetPath={}; \
         $l.Arguments={}; \
         $l.WorkingDirectory={}; \
         $l.Save()",
        ps_quote(link_path),
        ps_quote(target_path),
        ps_quote(arguments),
        ps_quote(working_dir)
    );
    run_powershell(&script).map(|_| ())
}

fn write_verified_shortcut(manager: &StartupManager) -> Result<()> {
    let startup = manager
        .link_path
        .parent()
        .context("启动快捷方式缺少所在目录")?;
    fs::create_dir_all(startup).context("无法创建 Windows 启动文件夹")?;
    // An unfinished .lnk must never be visible to the Startup folder.
    let staging = startup
        .parent()
        .context("Windows 启动文件夹缺少上一级目录")?
        .join(format!(".autokey-startup-{:016x}", fastrand::u64(..)));
    fs::create_dir(&staging).context("无法创建启动快捷方式的临时目录")?;
    let temporary_link = staging.join(STARTUP_LINK_NAME);
    let result = (|| {
        write_shortcut(
            &temporary_link,
            &manager.target_path,
            &manager.arguments,
            &manager.working_dir,
        )?;
        if !read_shortcut_info(&temporary_link)?.is_some_and(|info| manager.matches_shortcut(&info))
        {
            bail!("新开机启动快捷方式回读与预期不一致");
        }
        let source: Vec<u16> = temporary_link
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let destination: Vec<u16> = manager
            .link_path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: Both strings are NUL-terminated and live throughout the call.
        // The absence of REPLACE_EXISTING protects a shortcut created during validation.
        unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(destination.as_ptr()),
                MOVEFILE_WRITE_THROUGH,
            )
        }
        .context("无法安装已验证的开机启动快捷方式")
    })();
    let _ = fs::remove_file(temporary_link);
    let _ = fs::remove_dir(staging);
    result
}

fn scheduled_task_name() -> String {
    let identity = [
        std::env::var("USERDOMAIN").ok(),
        std::env::var("USERNAME").ok(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("_");
    let identity = identity
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .take(80)
        .collect::<String>();
    if identity.is_empty() {
        "AutoKey-Rust Startup".to_owned()
    } else {
        format!("AutoKey-Rust Startup - {identity}")
    }
}

fn read_scheduled_task(task_name: &str) -> Result<Option<ScheduledTaskInfo>> {
    let script = format!(
        "try {{$t=Get-ScheduledTask -TaskPath {} -TaskName {} -ErrorAction Stop}} \
         catch {{if($_.FullyQualifiedErrorId -like 'CmdletizationQuery_NotFound*'){{exit 0}}; throw}}; \
         $actions=@($t.Actions); \
         $a=if($actions.Count -eq 1){{$actions[0]}}; \
         [pscustomobject]@{{target=[string]$a.Execute;arguments=[string]$a.Arguments; \
         working_dir=[string]$a.WorkingDirectory;run_level=[string]$t.Principal.RunLevel; \
         state=[string]$t.State;execution_time_limit=[string]$t.Settings.ExecutionTimeLimit; \
         disallow_start_on_batteries=[bool]$t.Settings.DisallowStartIfOnBatteries; \
         stop_on_batteries=[bool]$t.Settings.StopIfGoingOnBatteries}} | ConvertTo-Json -Compress",
        ps_quote(TASK_PATH),
        ps_quote(task_name)
    );
    let output = run_powershell(&script)?;
    if output.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_str(&output).context("无法解析开机启动计划任务的内容")?,
    ))
}

fn write_scheduled_task(
    task_name: &str,
    target_path: &Path,
    arguments: &str,
    working_dir: &Path,
) -> Result<()> {
    let script = format!(
        "$identity=[System.Security.Principal.WindowsIdentity]::GetCurrent().Name; \
         $action=New-ScheduledTaskAction -Execute {} -Argument {} -WorkingDirectory {}; \
         $trigger=New-ScheduledTaskTrigger -AtLogOn -User $identity; \
         $principal=New-ScheduledTaskPrincipal -UserId $identity -LogonType Interactive -RunLevel Highest; \
         $settings=New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; \
         Register-ScheduledTask -TaskPath {} -TaskName {} -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Description 'AutoKey-Rust per-user startup' -ErrorAction Stop | Out-Null",
        ps_quote(target_path),
        ps_quote(arguments),
        ps_quote(working_dir),
        ps_quote(TASK_PATH),
        ps_quote(task_name)
    );
    run_powershell(&script).map(|_| ())
}

fn repair_scheduled_task_settings(manager: &StartupManager) -> Result<()> {
    let script = format!(
        "$t=Get-ScheduledTask -TaskPath {} -TaskName {} -ErrorAction Stop; \
         $a=@($t.Actions); \
         if($a.Count -ne 1 -or $a[0].Execute -ne {} -or $a[0].Arguments -ne {} -or $a[0].WorkingDirectory -ne {} -or $t.Principal.RunLevel -ne 'Highest'){{throw 'Startup task identity changed; refusing to modify'}}; \
         $s=$t.Settings; $s.ExecutionTimeLimit='PT0S'; $s.DisallowStartIfOnBatteries=$false; $s.StopIfGoingOnBatteries=$false; \
         Set-ScheduledTask -TaskPath {} -TaskName {} -Settings $s -ErrorAction Stop | Out-Null",
        ps_quote(TASK_PATH), ps_quote(&manager.task_name), ps_quote(&manager.target_path),
        ps_quote(&manager.arguments), ps_quote(&manager.working_dir),
        ps_quote(TASK_PATH), ps_quote(&manager.task_name),
    );
    run_powershell(&script).map(|_| ())
}

fn change_matching_task(manager: &StartupManager, enable: bool) -> Result<()> {
    let command = if enable {
        "Enable-ScheduledTask -InputObject $t | Out-Null"
    } else {
        "Unregister-ScheduledTask -InputObject $t -Confirm:$false"
    };
    let script = format!(
        "$t=Get-ScheduledTask -TaskPath {} -TaskName {} -ErrorAction Stop; \
         $a=@($t.Actions); \
         if($a.Count -ne 1 -or $a[0].Execute -ne {} -or $a[0].Arguments -ne {} -or $a[0].WorkingDirectory -ne {} -or $t.Principal.RunLevel -ne 'Highest'){{throw 'Startup task identity changed; refusing to modify'}}; \
         {command}",
        ps_quote(TASK_PATH),
        ps_quote(&manager.task_name),
        ps_quote(&manager.target_path),
        ps_quote(&manager.arguments),
        ps_quote(&manager.working_dir),
    );
    run_powershell(&script)
        .map(|_| ())
        .context("无法修改管理员开机启动计划任务，请以管理员身份运行后重试")
}

fn current_process_is_elevated() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

fn desired_backend(elevated: bool) -> AutostartBackend {
    if elevated {
        AutostartBackend::ElevatedScheduledTask
    } else {
        AutostartBackend::StartupShortcut
    }
}

fn run_powershell(script: &str) -> Result<String> {
    let script = format!(
        "[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); \
         $ErrorActionPreference='Stop'; {script}"
    );
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_no_window_flag(&mut command);
    let mut child = command
        .spawn()
        .context("无法启动 PowerShell 创建快捷方式")?;
    let mut stdout = child
        .stdout
        .take()
        .context("无法读取 PowerShell 标准输出")?;
    let mut stderr = child
        .stderr
        .take()
        .context("无法读取 PowerShell 错误输出")?;
    let (status, stdout, stderr) = thread::scope(|scope| -> Result<_> {
        // Drain both pipes while waiting. A longer error can fill a redirected
        // pipe before the child exits, turning a real error into a false timeout.
        let read_stdout = scope.spawn(|| {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).map(|_| output)
        });
        let read_stderr = scope.spawn(|| {
            let mut output = Vec::new();
            stderr.read_to_end(&mut output).map(|_| output)
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if started.elapsed() < POWERSHELL_TIMEOUT => {
                    thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => break Err(anyhow::anyhow!("PowerShell 快捷方式操作超时")),
                Err(error) => break Err(error.into()),
            }
        };
        if status.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok((
            status?,
            read_stdout
                .join()
                .map_err(|_| anyhow::anyhow!("读取 PowerShell 标准输出失败"))??,
            read_stderr
                .join()
                .map_err(|_| anyhow::anyhow!("读取 PowerShell 错误输出失败"))??,
        ))
    })?;
    if !status.success() {
        let error = String::from_utf8_lossy(&stderr).trim().to_owned();
        bail!(
            "PowerShell 快捷方式操作失败: {}",
            if error.is_empty() {
                "未知错误"
            } else {
                &error
            }
        );
    }
    String::from_utf8(stdout).context("PowerShell 返回的内容不是有效的 UTF-8")
}

#[cfg(windows)]
fn apply_no_window_flag(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn apply_no_window_flag(_command: &mut Command) {}

fn cleanup_previous_registry_autostart() -> Result<()> {
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let mut removed_legacy_csharp = false;
    if let Ok(run_key) =
        current_user.open_subkey_with_flags(RUN_KEY_PATH, KEY_WRITE | KEY_QUERY_VALUE)
    {
        delete_value_if_present(&run_key, CURRENT_RUN_VALUE)?;
        delete_value_if_present(&run_key, LEGACY_RUST_RUN_VALUE)?;
        if let Ok(command) = run_key.get_value::<String, _>(LEGACY_CSHARP_RUN_VALUE) {
            if shortcut_target_from_command(&command).is_some_and(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.eq_ignore_ascii_case("AutoKey.exe")
                            || name.eq_ignore_ascii_case("KeyScheduler.exe")
                    })
            }) {
                delete_value_if_present(&run_key, LEGACY_CSHARP_RUN_VALUE)?;
                removed_legacy_csharp = true;
            }
        }
    }
    for path in [STARTUP_APPROVED_RUN, STARTUP_APPROVED_RUN32] {
        if let Ok(key) = current_user.open_subkey_with_flags(path, KEY_WRITE) {
            delete_value_if_present(&key, CURRENT_RUN_VALUE)?;
            delete_value_if_present(&key, LEGACY_RUST_RUN_VALUE)?;
            if removed_legacy_csharp {
                delete_value_if_present(&key, LEGACY_CSHARP_RUN_VALUE)?;
            }
        }
    }
    Ok(())
}

fn clear_startup_folder_approval() -> Result<()> {
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok(key) = current_user.open_subkey_with_flags(STARTUP_APPROVED_FOLDER, KEY_WRITE) {
        delete_value_if_present(&key, STARTUP_LINK_NAME)?;
    }
    Ok(())
}

fn startup_folder_disabled() -> bool {
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = current_user.open_subkey(STARTUP_APPROVED_FOLDER) else {
        return false;
    };
    let Ok(value) = key.get_raw_value(STARTUP_LINK_NAME) else {
        return false;
    };
    value.bytes.first().copied() == Some(3)
}

fn delete_value_if_present(key: &RegKey, name: &str) -> Result<()> {
    if let Err(error) = key.delete_value(name) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
    }
    Ok(())
}

fn shortcut_target_from_command(command: &str) -> Option<PathBuf> {
    let command = command.trim();
    if let Some(rest) = command.strip_prefix('"') {
        return rest.find('"').map(|end| PathBuf::from(&rest[..end]));
    }
    command.split_whitespace().next().map(PathBuf::from)
}

fn ps_quote<T: PathOrStr + ?Sized>(value: &T) -> String {
    let value = value.as_os_string();
    format!("'{}'", value.to_string_lossy().replace('\'', "''"))
}

fn same_path(left: &Path, right: &Path) -> bool {
    let left = left.canonicalize().unwrap_or_else(|_| left.to_path_buf());
    let right = right.canonicalize().unwrap_or_else(|_| right.to_path_buf());
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

trait PathOrStr {
    fn as_os_string(&self) -> OsString;
}

impl PathOrStr for Path {
    fn as_os_string(&self) -> OsString {
        self.as_os_str().to_os_string()
    }
}

impl PathOrStr for PathBuf {
    fn as_os_string(&self) -> OsString {
        self.as_os_str().to_os_string()
    }
}

impl PathOrStr for str {
    fn as_os_string(&self) -> OsString {
        OsString::from(self)
    }
}

impl PathOrStr for String {
    fn as_os_string(&self) -> OsString {
        OsString::from(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn startup_link_uses_user_startup_folder() {
        let path = startup_link_path_from_appdata(Path::new(r"C:\Users\me\AppData\Roaming"));
        assert_eq!(path.file_name().unwrap(), STARTUP_LINK_NAME);
        assert!(path.to_string_lossy().contains("Start Menu"));
        assert!(path.to_string_lossy().contains("Startup"));
    }

    #[test]
    fn status_requires_target_arguments_and_working_directory() {
        let manager = StartupManager {
            link_path: PathBuf::from(r"C:\Startup\AutoKey-Rust.lnk"),
            target_path: PathBuf::from(r"C:\Apps\AutoKeyRust.exe"),
            arguments: STARTUP_ARGUMENT.to_owned(),
            working_dir: PathBuf::from(r"C:\Apps"),
            task_name: "AutoKey-Rust Startup - test".to_owned(),
            isolated: true,
        };
        let matching = ShortcutInfo {
            target: manager.target_path.clone(),
            arguments: STARTUP_ARGUMENT.to_owned(),
            working_dir: manager.working_dir.clone(),
        };
        assert!(
            manager
                .status_from_info(Some(matching.clone()), false, None)
                .enabled
        );
        assert!(
            !manager
                .status_from_info(Some(matching.clone()), true, None)
                .enabled
        );
        let mut wrong_args = matching;
        wrong_args.arguments.clear();
        assert!(
            !manager
                .status_from_info(Some(wrong_args), false, None)
                .enabled
        );
    }

    #[test]
    fn elevation_selects_scheduled_task_backend() {
        assert_eq!(desired_backend(false), AutostartBackend::StartupShortcut);
        assert_eq!(
            desired_backend(true),
            AutostartBackend::ElevatedScheduledTask
        );
    }

    #[test]
    fn matching_highest_task_is_enabled() {
        let manager = StartupManager {
            link_path: PathBuf::from(r"C:\Startup\AutoKey-Rust.lnk"),
            target_path: PathBuf::from(r"C:\Apps\AutoKeyRust.exe"),
            arguments: STARTUP_ARGUMENT.to_owned(),
            working_dir: PathBuf::from(r"C:\Apps"),
            task_name: "AutoKey-Rust Startup - test".to_owned(),
            isolated: true,
        };
        let task = ScheduledTaskInfo {
            target: manager.target_path.clone(),
            arguments: STARTUP_ARGUMENT.to_owned(),
            working_dir: manager.working_dir.clone(),
            run_level: "Highest".to_owned(),
            state: "Ready".to_owned(),
            execution_time_limit: "PT0S".to_owned(),
            disallow_start_on_batteries: false,
            stop_on_batteries: false,
        };
        let status = manager.status_from_info(None, false, Some(task));
        assert!(status.enabled);
        assert_eq!(
            status.backend,
            Some(AutostartBackend::ElevatedScheduledTask)
        );
    }

    #[test]
    fn default_task_limits_require_resident_settings_migration() {
        let mut task = ScheduledTaskInfo {
            target: PathBuf::new(),
            arguments: String::new(),
            working_dir: PathBuf::new(),
            run_level: "Highest".to_owned(),
            state: "Ready".to_owned(),
            execution_time_limit: "PT72H".to_owned(),
            disallow_start_on_batteries: true,
            stop_on_batteries: true,
        };
        assert!(!task.has_resident_settings());
        task.execution_time_limit = "PT0S".to_owned();
        assert!(!task.has_resident_settings());
        task.disallow_start_on_batteries = false;
        task.stop_on_batteries = false;
        assert!(task.has_resident_settings());
    }

    #[test]
    fn powershell_reads_both_pipes_and_keeps_unicode() {
        let stdout =
            run_powershell("[Console]::Error.Write(('e' * 65536)); Write-Output '中文 é'").unwrap();
        assert_eq!(stdout.trim(), "中文 é");
    }

    #[cfg(windows)]
    #[test]
    fn writes_reads_and_removes_isolated_shortcut() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("autokey-rust-开机 é-{stamp}"));
        let working_dir = root.join("程序 '测试");
        fs::create_dir_all(&working_dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let target_path = working_dir.join("按键.exe");
        fs::write(&target_path, b"an inert shortcut target; never launched").unwrap();
        let manager = StartupManager {
            link_path: root.join("Startup").join(STARTUP_LINK_NAME),
            target_path,
            arguments: STARTUP_ARGUMENT.to_owned(),
            working_dir: working_dir.clone(),
            task_name: "AutoKey-Rust Startup - isolated-test".to_owned(),
            isolated: true,
        };
        assert!(manager.set_enabled(true).unwrap().enabled);
        assert!(manager.status().unwrap().enabled);

        let conflicting_target = working_dir.join("其他程序.exe");
        fs::write(&conflicting_target, b"another inert shortcut target").unwrap();
        assert!(!manager.set_enabled(false).unwrap().enabled);
        assert!(!manager.link_path.exists());
        write_shortcut(
            &manager.link_path,
            &conflicting_target,
            &manager.arguments,
            &manager.working_dir,
        )
        .unwrap();
        assert!(manager.set_enabled(true).is_err());
        assert!(!manager.set_enabled(false).unwrap().enabled);
        assert!(same_path(
            &read_shortcut_info(&manager.link_path)
                .unwrap()
                .unwrap()
                .target,
            &conflicting_target
        ));
    }
}
