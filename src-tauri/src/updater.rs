//! Keeps release builds on the newest GitHub release.
//!
//! The endpoint in `tauri.conf.json` is the `latest.json` the release workflow
//! uploads with every release, fetched from whichever release is marked
//! latest, and the plugin only installs an update whose signature checks out
//! against the public key next to it.
//!
//! Two ways in:
//! - In the background, while "Update automatically" is on in Settings: a check
//!   at launch and then hourly. An installed update replaces the bundle on disk
//!   but not the running process, so it starts the next time the app opens.
//!   The app never relaunches by itself: a relaunch opens the app again, and
//!   macOS brings a newly opened app to the front, taking focus from whatever
//!   the user was doing. Instead it tells the main window (`UPDATE_READY`),
//!   which shows an Update button in the title bar that relaunches it.
//!   The hourly checks go on while an update waits, and a newer release
//!   replaces the waiting one. The button also checks once more before it
//!   relaunches (`relaunch_into_update`), because the hour doesn't pass while
//!   the Mac sleeps.
//!   It never installs an update that needs an admin password (the app is in
//!   a folder this account can't write to, such as /Applications for a
//!   non-admin user), because the plugin would ask for one with no warning,
//!   and again every hour if the dialog were cancelled.
//! - "Check for Updates…" in the app menu, whatever the setting: it says what
//!   it found in a dialog and relaunches straight away if asked to. Here the
//!   admin password dialog is expected, since someone asked for the update.
//!
//! Every dialog here is a sheet on one of the app's windows (`dialog`). With
//! no window to attach to, the dialog plugin shows a `CFUserNotification`
//! alert instead, which a separate system process draws: on some Macs macOS
//! doesn't make that alert active, so neither it nor any of the app's windows
//! has focus until someone clicks.

use semver::Version;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tauri_plugin_dialog::{
    DialogExt, MessageDialogBuilder, MessageDialogButtons, MessageDialogKind,
};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::Notify;

use crate::diagnostics;
use crate::settings::SettingsStore;

/// How often to look for a new release. Every push to `main` is one.
const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How long to wait for `latest.json`.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a download may go without receiving anything. Without a limit, one
/// that stalls would stop the hourly checks for good. There is no limit on the
/// whole download, because on a slow connection it would fail every time.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the Update button may spend getting a release newer than the one
/// already installed before it relaunches into that one instead.
const LAST_LOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// Sent to the windows, with the version, once an update is installed and
/// waiting for a relaunch.
pub const UPDATE_READY: &str = "update-ready";

/// Shared by the background loop and "Check for Updates…".
#[derive(Default)]
pub struct Updater {
    /// Held while installing, so two installs never overlap.
    installing: tokio::sync::Mutex<()>,
    /// The version already installed on disk, waiting for a relaunch.
    installed: Mutex<Option<Version>>,
    /// Wakes the background loop early, when "Update automatically" is turned on.
    wake: Notify,
}

pub type UpdaterState = Arc<Updater>;

impl Updater {
    /// Tells the background loop the setting changed, so turning it on checks
    /// now rather than at the next hourly tick.
    pub fn setting_changed(&self) {
        self.wake.notify_one();
    }

    fn installed(&self) -> Option<Version> {
        self.installed.lock().unwrap().clone()
    }
}

/// Debug builds never update: they would replace a `tauri dev` binary with
/// the release build, which uses the real library rather than `~/Timelapse_dev`.
const ENABLED: bool = !cfg!(debug_assertions);

/// The background loop, for the life of the app.
pub fn spawn(app: AppHandle) {
    if !ENABLED {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let updater = Arc::clone(app.state::<UpdaterState>().inner());
        loop {
            if app.state::<SettingsStore>().get().update_automatically && can_install_silently() {
                match install_newer(&app, &updater).await {
                    Ok(Some(version)) => {
                        if let Err(e) = app.emit(UPDATE_READY, version) {
                            eprintln!("Couldn't announce the update: {}", e);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("Update check failed: {}", e),
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(CHECK_INTERVAL) => {}
                _ = updater.wake.notified() => {}
            }
        }
    });
}

/// Installs the newest release if it isn't already running or installed, and
/// returns its version.
async fn install_newer(app: &AppHandle, updater: &Updater) -> Result<Option<String>, String> {
    let _installing = updater.installing.lock().await;
    let Some(update) = check(app, updater).await? else {
        return Ok(None);
    };
    install(&update).await?;
    let version = Version::parse(&update.version).map_err(|e| e.to_string())?;
    *updater.installed.lock().unwrap() = Some(version);
    Ok(Some(update.version))
}

/// The newest release, if it is newer than both the running version and the
/// one waiting for a relaunch.
async fn check(app: &AppHandle, updater: &Updater) -> Result<Option<Update>, String> {
    let installed = updater.installed();
    let checker = app
        .updater_builder()
        .timeout(CHECK_TIMEOUT)
        // Unlike `timeout`, this also applies to the update's download.
        .configure_client(|client| client.read_timeout(STALL_TIMEOUT))
        .version_comparator(move |running, release| {
            is_newer(&release.version, &running, installed.as_ref())
        })
        .build()
        .map_err(|e| e.to_string())?;
    let checked = checker.check().await.map_err(|e| e.to_string());
    match &checked {
        Ok(Some(update)) => diagnostics::info("updater", format!("Found {}", update.version)).record(),
        Ok(None) => {}
        Err(e) => diagnostics::warn("updater", format!("Check failed: {}", e)).record(),
    }
    checked
}

/// The plugin alone compares with the running version only, so it would find
/// an update that is already installed again on every check.
fn is_newer(release: &Version, running: &Version, installed: Option<&Version>) -> bool {
    release > installed.unwrap_or(running)
}

async fn install(update: &Update) -> Result<(), String> {
    println!(
        "Installing update {} (running {})",
        update.version, update.current_version
    );
    let started = std::time::Instant::now();
    let silently = can_install_silently();
    let installed = if silently {
        update
            .download_and_install(|_, _| {}, || {})
            .await
            .map_err(|e| e.to_string())
    } else {
        install_with_password(update).await
    };
    let event = match &installed {
        Ok(()) => diagnostics::info("updater", format!("Installed {}", update.version)),
        Err(e) => diagnostics::warn("updater", format!("Could not install {}: {}", update.version, e)),
    };
    event
        .took(started.elapsed())
        .data(serde_json::json!({ "from": update.current_version, "withPassword": !silently }))
        .record();
    installed
}

/// Installs an update into a folder this account can't write to. The plugin
/// would do this through an AppleScript admin prompt run on the main thread,
/// which beachballs every window until the prompt is answered, so instead
/// `osascript` asks for the password in a process of its own while this
/// waits off the main thread. `download` checks the signature, as
/// `download_and_install` does.
#[cfg(target_os = "macos")]
async fn install_with_password(update: &Update) -> Result<(), String> {
    let bytes = update
        .download(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    let bundle = current_bundle().ok_or("Couldn't find the running app")?;
    tauri::async_runtime::spawn_blocking(move || replace_with_password(&bytes, &bundle))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(not(target_os = "macos"))]
async fn install_with_password(update: &Update) -> Result<(), String> {
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())
}

/// Unpacks the update next to nothing that matters (a temp folder), then has
/// an admin move it over `bundle`.
#[cfg(target_os = "macos")]
fn replace_with_password(archive: &[u8], bundle: &std::path::Path) -> Result<(), String> {
    let staging = std::env::temp_dir().join(format!("timelapse-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let result = unpack_app(archive, &staging).and_then(|new_app| {
        let output = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "set {oldApp, newApp} to {quoted form of item 1 of argv, quoted form of item 2 of argv}",
                "-e",
                "do shell script \"rm -rf \" & oldApp & \" && mv -f \" & newApp & \" \" & oldApp & \" && touch \" & oldApp with administrator privileges",
                "-e",
                "end run",
            ])
            .arg(bundle)
            .arg(&new_app)
            .output()
            .map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
        }
    });
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// Unpacks an updater archive (a gzipped tar of one `.app`) into `dir`, and
/// returns the app's path.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn unpack_app(archive: &[u8], dir: &std::path::Path) -> Result<std::path::PathBuf, String> {
    tar::Archive::new(flate2::read::GzDecoder::new(archive))
        .unpack(dir)
        .map_err(|e| format!("Couldn't unpack the update: {}", e))?;
    std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(|| "The update has no app in it".to_string())
}

/// Whether the user cancelled the admin password prompt.
fn cancelled(error: &str) -> bool {
    error.contains("(-128)")
}

/// "Check for Updates…": check now and say what was found.
pub fn check_from_menu(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let current = app.package_info().version.to_string();
        if !ENABLED {
            tell(
                &app,
                "Updates are off in development builds",
                "A development build would replace itself with the release build, which uses your real library.",
            );
            return;
        }
        let updater = Arc::clone(app.state::<UpdaterState>().inner());
        let checked = check(&app, &updater).await;
        let version = match (checked, updater.installed()) {
            (Ok(Some(update)), _) => update.version,
            (_, Some(installed)) => {
                offer_relaunch(&app, &installed);
                return;
            }
            (Ok(None), None) => {
                tell(
                    &app,
                    "You're up to date",
                    &format!("Timelapse App {} is the newest version.", current),
                );
                return;
            }
            (Err(e), None) => {
                warn(&app, "Couldn't check for updates", &e);
                return;
            }
        };
        let install_it = dialog(
            &app,
            "A new version is available",
            format!("Timelapse App {} is available. You have {}.", version, current),
        )
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Install and Relaunch".into(),
                "Later".into(),
            ))
            .blocking_show();
        if !install_it {
            return;
        }
        // Checks again, since the dialog may have been open for a while. It
        // finds nothing if the background loop installed the update meanwhile.
        match install_newer(&app, &updater).await {
            Ok(_) => relaunch(&app),
            Err(e) if cancelled(&e) => {}
            Err(e) => warn(&app, "Couldn't install the update", &e),
        }
    });
}

/// The version installed on disk and waiting for a relaunch, if any, for a
/// window that opens after `UPDATE_READY` was sent.
pub fn installed_version(updater: &Updater) -> Option<String> {
    updater.installed().map(|version| version.to_string())
}

/// The title bar's Update button: relaunch into the installed update, or into
/// a newer release if one has come out since. If that one can't be had
/// (offline, a slow download, an admin password needed), the update already
/// installed will do.
pub async fn relaunch_into_update(app: &AppHandle) {
    if ENABLED && can_install_silently() {
        let updater = Arc::clone(app.state::<UpdaterState>().inner());
        match tokio::time::timeout(LAST_LOOK_TIMEOUT, install_newer(app, &updater)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => eprintln!("Couldn't get a newer update: {}", e),
            Err(_) => diagnostics::warn("updater", "Gave up on a newer update; relaunching without it").record(),
        }
    }
    relaunch(app);
}

fn offer_relaunch(app: &AppHandle, version: &Version) {
    let relaunch = dialog(
        app,
        "An update is ready",
        format!(
            "Timelapse App {} is installed and starts the next time the app opens.",
            version
        ),
    )
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Relaunch Now".into(),
            "Later".into(),
        ))
        .blocking_show();
    if relaunch {
        self::relaunch(app);
    }
}

/// Quits, and opens the app again once this process has gone.
///
/// Tauri's `restart` opens the new copy with `open -n` before this one exits,
/// and macOS gives a second copy of a running app a Dock icon of its own,
/// which it keeps after the first copy quits: a new Dock icon next to the kept
/// one after every update. Opened only after this process has gone, the new
/// copy is the app's only copy and takes the kept icon.
fn relaunch(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    if let Some(bundle) = current_bundle() {
        let reopen = after_exit(std::process::id(), "/usr/bin/open", &[bundle.as_os_str()]).spawn();
        match reopen {
            // Quitting runs `before_quit` on the way out.
            Ok(_) => return app.exit(0),
            Err(e) => eprintln!("Couldn't relaunch through open: {}", e),
        }
    }
    crate::before_quit(app);
    app.restart();
}

/// How long `after_exit` waits for the process to go before running the
/// program anyway.
#[cfg(unix)]
const EXIT_WAIT_SECONDS: u32 = 60;

/// A command that waits in the background until process `pid` has exited and
/// then runs `program`. It is in a process group of its own, with no stdio, so
/// nothing that happens to this process reaches it.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn after_exit(pid: u32, program: &str, args: &[&std::ffi::OsStr]) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let script = format!(
        "pid=$1; shift; i=0; \
         while kill -0 \"$pid\" 2>/dev/null && [ $i -lt {} ]; do sleep 0.2; i=$((i + 1)); done; \
         exec \"$@\"",
        EXIT_WAIT_SECONDS * 5
    );
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(pid.to_string())
        .arg(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    command
}

fn tell(app: &AppHandle, title: &str, message: &str) {
    dialog(app, title, message).blocking_show();
}

fn warn(app: &AppHandle, title: &str, message: &str) {
    dialog(app, title, message)
        .kind(MessageDialogKind::Warning)
        .blocking_show();
}

/// A dialog shown as a sheet on the window the person is in, so it takes
/// focus within the app (see the module comment).
fn dialog(
    app: &AppHandle,
    title: &str,
    message: impl Into<String>,
) -> MessageDialogBuilder<tauri::Wry> {
    let builder = app.dialog().message(message).title(title);
    match dialog_window(app) {
        Some(window) => builder.parent(&window),
        None => builder,
    }
}

/// The focused window, else the main window if it is on screen, else any
/// window on screen. A sheet on a hidden or minimised window can't be seen.
fn dialog_window(app: &AppHandle) -> Option<WebviewWindow> {
    let windows = app.webview_windows();
    let on_screen = |window: &&WebviewWindow| {
        window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(true)
    };
    windows
        .values()
        .find(|window| window.is_focused().unwrap_or(false))
        .or_else(|| windows.get(crate::windows::MAIN_WINDOW).filter(on_screen))
        .or_else(|| windows.values().find(on_screen))
        .cloned()
}

/// Whether this account can replace the running app bundle by itself. The
/// plugin moves the bundle out of its folder and the new one in, and asks for
/// an admin password when it can't.
fn can_install_silently() -> bool {
    current_bundle().is_some_and(|bundle| can_replace(&bundle))
}

/// The running app's `.app`, from `….app/Contents/MacOS/<binary>`.
fn current_bundle() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.ancestors().nth(3).map(std::path::Path::to_path_buf))
}

/// Moving a bundle needs write access to the folder it is in, and to the
/// bundle itself (a moved directory's `..` entry changes).
fn can_replace(bundle: &std::path::Path) -> bool {
    bundle.parent().is_some_and(writable) && writable(bundle)
}

#[cfg(target_os = "macos")]
fn writable(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(target_os = "macos"))]
fn writable(path: &std::path::Path) -> bool {
    path.metadata().is_ok_and(|m| !m.permissions().readonly())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_must_beat_both_the_running_and_the_installed_version() {
        let v = |version: &str| Version::parse(version).unwrap();
        let running = v("0.2.9");
        assert!(is_newer(&v("0.2.10"), &running, None));
        assert!(!is_newer(&v("0.2.9"), &running, None));

        let installed = v("0.2.10");
        assert!(is_newer(&v("0.2.11"), &running, Some(&installed)));
        assert!(!is_newer(&v("0.2.10"), &running, Some(&installed)));
        assert!(!is_newer(&v("0.2.9"), &running, Some(&installed)));
    }

    #[test]
    fn a_bundle_in_a_writable_folder_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Timelapse App.app");
        std::fs::create_dir(&bundle).unwrap();
        assert!(can_replace(&bundle));
    }

    #[test]
    fn unpacks_the_app_from_an_update_archive() {
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let plist = b"<plist/>";
        let mut header = tar::Header::new_gnu();
        header.set_size(plist.len() as u64);
        header.set_mode(0o644);
        archive
            .append_data(
                &mut header,
                "Timelapse App.app/Contents/Info.plist",
                &plist[..],
            )
            .unwrap();
        let bytes = archive.into_inner().unwrap().finish().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let app = unpack_app(&bytes, dir.path()).unwrap();
        assert_eq!(app, dir.path().join("Timelapse App.app"));
        assert!(app.join("Contents/Info.plist").is_file());
    }

    #[test]
    fn recognises_a_cancelled_password_prompt() {
        assert!(cancelled("execution error: User canceled. (-128)"));
        assert!(!cancelled("execution error: rm: Permission denied (1)"));
    }

    #[cfg(unix)]
    #[test]
    fn after_exit_runs_the_program_once_the_process_has_gone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("relaunched");
        let mut running = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        after_exit(running.id(), "touch", &[marker.as_os_str()])
            .spawn()
            .unwrap();

        std::thread::sleep(Duration::from_millis(600));
        assert!(!marker.exists(), "ran while the process was still running");

        running.kill().unwrap();
        running.wait().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(marker.exists(), "didn't run after the process exited");
    }

    #[test]
    fn a_missing_bundle_cannot_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!can_replace(&dir.path().join("Gone.app")));
    }

    // Root can write anywhere, so this only means something as a normal user
    // (as on the macOS CI runner).
    #[cfg(unix)]
    #[test]
    fn a_bundle_in_a_read_only_folder_cannot_be_replaced() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Applications");
        let bundle = folder.join("Timelapse App.app");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let replaceable = can_replace(&bundle);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!replaceable);
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        std::env::var("USER").is_ok_and(|u| u == "root")
            || std::process::Command::new("id")
                .arg("-u")
                .output()
                .is_ok_and(|o| o.stdout.trim_ascii() == b"0")
    }
}
