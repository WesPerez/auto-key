use crate::config;
use std::fs;
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

const LOG_FILE_LIMIT: u64 = 2 * 1024 * 1024;
const LOG_LINE_LIMIT: usize = 64 * 1024;
static LOG_WRITE_LOCK: Mutex<()> = Mutex::new(());

pub struct SessionLog;

impl SessionLog {
    pub fn start() -> Self {
        let path = config::app_directory()
            .join("logs")
            .join("active-session.txt");
        if let Ok(previous) = fs::read_to_string(&path) {
            log_event(
                "previous_session",
                &format!(
                    "no clean shutdown recorded (crash, termination or system shutdown): {}",
                    previous.trim()
                ),
            );
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(error) = fs::write(
            &path,
            format!(
                "pid={} version={} started={:?}",
                std::process::id(),
                env!("CARGO_PKG_VERSION"),
                std::time::SystemTime::now()
            ),
        ) {
            log_error("session_marker", &error);
        }
        Self
    }

    pub fn finish(self) {
        let path = config::app_directory()
            .join("logs")
            .join("active-session.txt");
        if let Err(error) = fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log_error("session_marker", &error);
            }
        }
    }
}

pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        log_error(
            "panic",
            &format!(
                "thread={} {info}\n{}",
                std::thread::current().name().unwrap_or("unnamed"),
                std::backtrace::Backtrace::force_capture()
            ),
        );
    }));
}

pub fn log_startup(started_by_autostart: bool) {
    let executable = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|error| format!("<unknown: {error}>"));
    let arguments = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    log_event(
        "startup",
        &format!(
            "version={} commit={} autostart={} exe={} args={}",
            env!("CARGO_PKG_VERSION"),
            env!("AUTOKEY_BUILD_GIT_HASH"),
            started_by_autostart,
            executable,
            arguments
        ),
    );
}

pub fn log_event(source: &str, message: &str) {
    write_log("app.log", source, message);
}

pub fn log_error(source: &str, error: &dyn std::fmt::Display) {
    write_log("error.log", source, &error.to_string());
}

fn write_log(file_name: &str, source: &str, message: &str) {
    let _lock = LOG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let result = (|| -> io::Result<()> {
        let directory = config::app_directory().join(&crate::obfstr!("logs"));
        fs::create_dir_all(&directory)?;
        let mut line = format!(
            "[{:?}] pid={} {source}: {message}\n",
            std::time::SystemTime::now(),
            std::process::id()
        );
        if line.len() > LOG_LINE_LIMIT {
            let suffix = " …[truncated]\n";
            let mut end = LOG_LINE_LIMIT - suffix.len();
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push_str(suffix);
        }
        append_record(&directory, file_name, line.as_bytes(), LOG_FILE_LIMIT)
    })();
    let _ = result;
}

fn append_record(directory: &Path, file_name: &str, line: &[u8], limit: u64) -> io::Result<()> {
    let path = directory.join(file_name);
    match fs::metadata(&path) {
        Ok(metadata) if metadata.len().saturating_add(line.len() as u64) > limit => {
            let archived = directory.join(format!("{file_name}.1"));
            let source: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let destination: Vec<u16> = archived.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: Both strings are NUL-terminated and live for the duration of the call.
            // On failure leave the existing log intact; the next write retries rotation.
            unsafe {
                MoveFileExW(
                    PCWSTR(source.as_ptr()),
                    PCWSTR(destination.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING,
                )
            }
            .map_err(|error| io::Error::other(error.to_string()))?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_rotation_keeps_one_complete_previous_file() {
        let root =
            std::env::temp_dir().join(format!("autokey-log-test-{:016x}", fastrand::u64(..)));
        fs::create_dir(&root).unwrap();
        let check = || {
            fs::write(root.join("app.log"), b"old line\n").unwrap();
            fs::write(root.join("app.log.1"), b"discarded\n").unwrap();
            append_record(&root, "app.log", b"new line\n", 12).unwrap();
            append_record(&root, "app.log", b"x\n", 12).unwrap();
            assert_eq!(fs::read(root.join("app.log")).unwrap(), b"new line\nx\n");
            assert_eq!(fs::read(root.join("app.log.1")).unwrap(), b"old line\n");
            assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        };
        let result = std::panic::catch_unwind(check);
        fs::remove_dir_all(root).unwrap();
        result.unwrap();
    }

    #[test]
    fn failed_log_rotation_does_not_truncate_the_active_file() {
        let root =
            std::env::temp_dir().join(format!("autokey-log-test-{:016x}", fastrand::u64(..)));
        fs::create_dir(&root).unwrap();
        let result = std::panic::catch_unwind(|| {
            fs::write(root.join("error.log"), b"keep this diagnostic\n").unwrap();
            fs::create_dir(root.join("error.log.1")).unwrap();
            assert!(append_record(&root, "error.log", b"new line\n", 25).is_err());
            assert_eq!(
                fs::read(root.join("error.log")).unwrap(),
                b"keep this diagnostic\n"
            );
        });
        fs::remove_dir_all(root).unwrap();
        result.unwrap();
    }
}
