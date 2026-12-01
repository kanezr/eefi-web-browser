use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime},
};

use tauri::AppHandle;

const UPDATE_ARTIFACT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub fn run_if_requested() -> bool {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().as_deref() != Some(OsStr::new("--apply-update")) {
        return false;
    }
    let result = apply_arguments(arguments);
    if let Err(error) = result {
        show_update_error(&error);
        std::process::exit(1);
    }
    true
}

fn apply_arguments(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> Result<(), String> {
    let target = arguments
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| "the update helper did not receive the browser path".to_string())?;
    let staged = arguments
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| "the update helper did not receive the staged update path".to_string())?;
    if arguments.next().is_some() {
        return Err("the update helper received unexpected arguments".to_string());
    }
    apply_update(&target, &staged)
}

fn apply_update(target: &Path, staged: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "the browser executable has no parent directory".to_string())?;
    if staged.parent() != Some(parent) || !staged.is_file() {
        return Err("the staged update is missing or is outside the browser folder".to_string());
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match std::fs::rename(staged, target) {
            Ok(()) => break,
            Err(error)
                if Instant::now() < deadline
                    && (error.kind() == std::io::ErrorKind::PermissionDenied
                        || error.kind() == std::io::ErrorKind::WouldBlock) =>
            {
                thread::sleep(Duration::from_millis(250));
            }
            Err(error) => {
                return Err(format!(
                    "could not replace the browser executable. Close other Eefi Browser windows and make sure this folder is writable: {error}"
                ));
            }
        }
    }
    Command::new(target)
        .current_dir(parent)
        .spawn()
        .map_err(|error| {
            format!("the update was installed, but the browser could not restart: {error}")
        })?;
    Ok(())
}

#[cfg(windows)]
pub async fn launch_helper(app: &AppHandle, target: &Path, staged: &Path) -> Result<(), String> {
    use tokio::fs;

    let update_directory = target
        .parent()
        .ok_or_else(|| "the browser executable has no parent directory".to_string())?
        .to_path_buf();
    let helper_directory = std::env::temp_dir();
    let current_staged = staged.to_path_buf();
    let stale_before = SystemTime::now()
        .checked_sub(UPDATE_ARTIFACT_MAX_AGE)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if let Err(error) = tokio::task::spawn_blocking(move || {
        sweep_stale_update_files(
            &helper_directory,
            &update_directory,
            &current_staged,
            stale_before,
        );
    })
    .await
    {
        eprintln!("could not sweep stale updater files: {error}");
    }

    let current_exe = std::env::current_exe()
        .map_err(|error| format!("could not locate the updater helper executable: {error}"))?;
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|error| format!("system clock is invalid: {error}"))?
        .as_millis();
    let helper = std::env::temp_dir().join(format!(
        "eefi-browser-updater-{}-{nonce}.exe",
        std::process::id()
    ));
    fs::copy(current_exe, &helper)
        .await
        .map_err(|error| format!("could not prepare the update helper: {error}"))?;

    let mut command = Command::new(&helper);
    command.arg("--apply-update").arg(target).arg(staged);
    if let Err(error) = command.spawn() {
        if let Err(cleanup_error) = fs::remove_file(&helper).await {
            eprintln!("could not remove unused update helper: {cleanup_error}");
        }
        return Err(format!("could not start the update helper: {error}"));
    }
    app.exit(0);
    Ok(())
}

fn sweep_stale_update_files(
    helper_directory: &Path,
    update_directory: &Path,
    current_staged: &Path,
    stale_before: SystemTime,
) {
    for (directory, matches_name, protected_path, kind) in [
        (
            helper_directory,
            is_update_helper_name as fn(&str) -> bool,
            None,
            "temporary updater",
        ),
        (
            update_directory,
            is_staged_update_name as fn(&str) -> bool,
            Some(current_staged),
            "staged update",
        ),
    ] {
        match sweep_update_directory(directory, matches_name, protected_path, stale_before) {
            Ok(removed) if removed > 0 => {
                eprintln!("removed {removed} stale {kind} file(s)");
            }
            Ok(_) => {}
            Err(error) => eprintln!("could not sweep stale {kind} files: {error}"),
        }
    }
}

fn sweep_update_directory(
    directory: &Path,
    matches_name: fn(&str) -> bool,
    protected_path: Option<&Path>,
    stale_before: SystemTime,
) -> Result<usize, String> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(format!("could not read {}: {error}", directory.display())),
    };
    let mut removed = 0usize;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                eprintln!("could not inspect {}: {error}", directory.display());
                continue;
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                eprintln!("could not inspect {}: {error}", path.display());
                continue;
            }
        };
        if !file_type.is_file() {
            continue;
        }
        if protected_path == Some(path.as_path()) {
            continue;
        }
        let file_name = entry.file_name();
        if !matches_name(&file_name.to_string_lossy()) {
            continue;
        }
        let modified = match entry.metadata().and_then(|metadata| metadata.modified()) {
            Ok(modified) => modified,
            Err(error) => {
                eprintln!(
                    "could not read {} modification time: {error}",
                    path.display()
                );
                continue;
            }
        };
        if modified >= stale_before {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed = removed.saturating_add(1),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("could not remove {}: {error}", path.display()),
        }
    }
    Ok(removed)
}

fn is_update_helper_name(file_name: &str) -> bool {
    let Some(stem) = file_name
        .strip_prefix("eefi-browser-updater-")
        .and_then(|name| name.strip_suffix(".exe"))
    else {
        return false;
    };
    let Some((process_id, nonce)) = stem.rsplit_once('-') else {
        return false;
    };
    is_decimal(process_id) && is_decimal(nonce)
}

fn is_staged_update_name(file_name: &str) -> bool {
    let Some(stem) = file_name
        .strip_prefix(".eefi-browser-update-")
        .and_then(|name| name.strip_suffix(".exe"))
    else {
        return false;
    };
    if let Some((version_and_process_id, nonce)) = stem.rsplit_once('-') {
        if is_decimal(nonce) {
            if let Some((version, process_id)) = version_and_process_id.rsplit_once('-') {
                if is_decimal(process_id) && semver::Version::parse(version).is_ok() {
                    return true;
                }
            }
        }
    }
    stem.rsplit_once('-').is_some_and(|(version, process_id)| {
        is_decimal(process_id) && semver::Version::parse(version).is_ok()
    })
}

fn is_decimal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(not(windows))]
pub async fn launch_helper(_app: &AppHandle, _target: &Path, _staged: &Path) -> Result<(), String> {
    Err("automatic executable replacement is currently supported only on Windows.".to_string())
}

#[cfg(windows)]
fn show_update_error(error: &str) {
    use windows::{
        core::HSTRING,
        Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK},
    };
    let title = HSTRING::from("Eefi Browser update failed");
    let message = HSTRING::from(error);
    unsafe {
        let _ = MessageBoxW(None, &message, &title, MB_ICONERROR | MB_OK);
    }
}

#[cfg(not(windows))]
fn show_update_error(error: &str) {
    eprintln!("{error}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updater_artifact_patterns_are_specific() {
        assert!(is_update_helper_name("eefi-browser-updater-123-456.exe"));
        assert!(!is_update_helper_name("unrelated-updater-123-456.exe"));
        assert!(is_staged_update_name(
            ".eefi-browser-update-1.2.3-beta.1-123-456.exe"
        ));
        assert!(is_staged_update_name(".eefi-browser-update-1.2.3-123.exe"));
        assert!(!is_staged_update_name(
            ".eefi-browser-update-not-a-version-123.exe"
        ));
    }

    #[test]
    fn stale_sweep_preserves_unrelated_and_current_staged_files() {
        let helper_directory = tempfile::tempdir().expect("temporary helper directory");
        let update_directory = tempfile::tempdir().expect("temporary update directory");
        let helper_path = helper_directory
            .path()
            .join("eefi-browser-updater-123-456.exe");
        let stale_staged_path = update_directory
            .path()
            .join(".eefi-browser-update-1.2.3-123-456.exe");
        let current_staged_path = update_directory
            .path()
            .join(".eefi-browser-update-1.2.3-123-789.exe");
        let unrelated_path = update_directory.path().join("unrelated.exe");

        for path in [
            &helper_path,
            &stale_staged_path,
            &current_staged_path,
            &unrelated_path,
        ] {
            std::fs::write(path, b"test").expect("write fixture file");
        }

        sweep_stale_update_files(
            helper_directory.path(),
            update_directory.path(),
            &current_staged_path,
            SystemTime::now() + Duration::from_secs(1),
        );

        assert!(!helper_path.exists());
        assert!(!stale_staged_path.exists());
        assert!(current_staged_path.exists());
        assert!(unrelated_path.exists());
    }
}
