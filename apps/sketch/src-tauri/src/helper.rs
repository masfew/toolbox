//! Background capture, as the Snipping Tool does it: a small process of its own,
//! `sketch-capture.exe`, holds the capture keys with `RegisterHotKey` (so they can be any keys,
//! Print Screen included) and captures with the same overlay and notification as Sketch, without
//! starting Sketch. Clicking the notification opens the capture in Sketch.
//!
//! So that the click opens it at once (F12), a hidden Sketch starts with the capture as the
//! notification shows. The click shows it; the notification going without a click (after the
//! user's Windows notification time, `note.rs`) closes it.
//!
//! The helper has no window anyone sees and does nothing until the keys are pressed. It runs
//! whenever capture keys are set or background updates are on (1.5.0: it also keeps the install up
//! to date while Sketch is closed), with Sketch open or closed: it starts when you sign in to Windows
//! (a `Run` entry) and Sketch leaves it running when it quits.
//!
//! Sketch and the helper share `capture.json` in the data folder: the keys and what happens after a
//! capture. Sketch changes it and restarts the helper, which reads it as it starts.
//! The helper's hidden window, found by its class and a title made from the data folder, is how
//! Sketch and the installer find it and tell it to quit.
//!
//! A Sketch of a newer version replaces a helper of an older one (`start`). A helper with a capture's
//! notification out hands over by itself once the notification has gone (`retire_later`), since the
//! click reaches only the helper that showed it.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::capture::{self, Shot};
use crate::{helperlog, instance, note};

/// The helper's file name, next to `sketch.exe`.
pub const HELPER_EXE: &str = "sketch-capture.exe";
/// The class of the helper's hidden window. The installer looks for it too (`windows/hooks.nsh`).
const CLASS: &str = "SketchCaptureHelper";
/// The sign-in entry that starts the helper.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Sketch Capture";
/// The Task Scheduler task that starts the helper again within a minute when it has gone (the
/// installer deletes it by this name too, `windows/hooks.nsh`).
const CHECK_TASK: &str = "Sketch Capture Check";
/// Written by `stop` and removed by `start`: Sketch is restarting the helper, so the minute check
/// leaves it to Sketch rather than starting one with the settings from before.
const STOPPING: &str = "helper-stopping.txt";
/// How long `STOPPING` counts: a Sketch that stopped the helper and then ended leaves it behind.
const STOPPING_FOR: Duration = Duration::from_secs(60);

/// What happens once a capture is picked.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum After {
    /// On the clipboard, with a notification that opens it in Sketch, like the Snipping Tool.
    #[default]
    Notify,
    /// Straight into Sketch (and on the clipboard too).
    Open,
}

/// `capture.json` in the data folder.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    /// Like "PrintScreen" or "Ctrl+Alt+S"; None when capture has no keys. Files from before 22 Oct
    /// 2026 also hold `background`, a switch that's gone: the keys always work with Sketch closed.
    pub keys: Option<String>,
    pub after: After,
    /// Hide Sketch's windows before a capture taken while it's open. Off by default (also for files
    /// from before 22 Oct 2026, which don't have it), so Sketch can be in the shot.
    pub hide: bool,
    /// A tap of Left Shift within a second of the notification opens the capture (F16). On by
    /// default, also for files from before it.
    pub shift_open: bool,
    /// The helper keeps the install up to date while Sketch is closed, with or without keys (1.5.0).
    /// On by default, also for files from before it. Not called `background`, which older files
    /// still hold for the switch that's gone.
    pub updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { keys: None, after: After::Notify, hide: false, shift_open: true, updates: true }
    }
}

fn settings_path(dir: &Path) -> PathBuf {
    dir.join("capture.json")
}

/// The capture keys a new install starts with (1.5.0).
const DEFAULT_KEYS: &str = "Alt+Shift+S";

/// The capture keys a new data folder gets. Checks (a data folder of their own) never take the real
/// ones, which the person's own helper may hold: they get `SKETCH_TEST_DEFAULT_KEYS` (test hooks) or
/// none.
fn default_keys() -> Option<String> {
    if crate::data_dir_override().is_none() {
        return Some(DEFAULT_KEYS.into());
    }
    let hooks = std::env::var("SKETCH_TEST_HOOKS").is_ok_and(|v| v == "1");
    std::env::var("SKETCH_TEST_DEFAULT_KEYS").ok().filter(|k| hooks && !k.is_empty())
}

/// A data folder no Sketch has used yet: missing or empty. Sketch asks as it starts, before anything
/// writes there.
pub fn is_new(dir: &Path) -> bool {
    fs::read_dir(dir).map_or(true, |mut list| list.next().is_none())
}

/// A new install's capture settings: the default keys, or none (and no message) when another app
/// holds them. Sketch and the helper can start together on a new install, so this writes
/// `capture.json` whole in one step and only when it isn't there yet: the first one decides.
pub fn claim_defaults(dir: &Path) {
    let keys = default_keys().filter(|k| parse_keys(k).is_some_and(|(mods, vk)| !capture::hotkey_taken(mods, vk)));
    let Ok(body) = serde_json::to_vec_pretty(&Settings { keys, ..Settings::default() }) else { return };
    let _ = fs::create_dir_all(dir);
    let path = settings_path(dir);
    let part = dir.join(format!("capture.json.{}.part", std::process::id()));
    if fs::write(&part, &body).is_ok() {
        // A hard link never replaces a file that's there.
        if fs::hard_link(&part, &path).is_err_and(|e| e.kind() != std::io::ErrorKind::AlreadyExists) {
            if let Ok(mut f) = fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                let _ = f.write_all(&body);
            }
        }
    }
    let _ = fs::remove_file(&part);
}

/// Why the helper couldn't hold the keys, written by the helper and shown in Settings.
fn error_path(dir: &Path) -> PathBuf {
    dir.join("capture-error.txt")
}

pub fn load(dir: &Path) -> Settings {
    fs::read(settings_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save(dir: &Path, settings: &Settings) -> Result<(), String> {
    let _ = fs::create_dir_all(dir);
    let body = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    crate::write_atomic(&settings_path(dir), &body)
}

/// Captures waiting for their notification, and the notification thumbnails, live in `captures`.
/// Anything there older than a day was left by a run that ended without tidying up.
pub fn clean_old(dir: &Path) {
    let Ok(list) = fs::read_dir(dir.join("captures")) else { return };
    let day = Duration::from_secs(24 * 60 * 60);
    for entry in list.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age > day);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// ---------- Capture files ----------

/// A capture saved for Sketch to open: the width and height (little-endian u32), then straight RGBA.
/// Not compressed, so writing and reading it takes milliseconds.
fn write_shot(path: &Path, shot: &Shot) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = BufWriter::new(fs::File::create(path)?);
    f.write_all(&shot.width.to_le_bytes())?;
    f.write_all(&shot.height.to_le_bytes())?;
    f.write_all(&shot.rgba)?;
    f.flush()
}

/// Reads a capture the helper saved, and deletes the file.
pub fn take_shot(path: &Path) -> Option<Shot> {
    let shot = read_shot(path);
    let _ = fs::remove_file(path);
    shot
}

/// Reads a capture the helper saved and leaves the file, for a hidden Sketch (F12): the helper
/// deletes it if the notification goes unclicked, and Sketch once it's shown.
pub fn read_shot(path: &Path) -> Option<Shot> {
    let bytes = fs::read(path).ok()?;
    let width = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?);
    let height = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let rgba = bytes.get(8..)?.to_vec();
    (rgba.len() == width as usize * height as usize * 4).then_some(Shot { width, height, rgba })
}

// ---------- Keys ----------

/// "Ctrl+Alt+S" (Sketch's order), "Alt+Ctrl+S" (Windows') or "PrintScreen" as hotkey modifiers and a
/// virtual key.
pub fn parse_keys(keys: &str) -> Option<(u32, u32)> {
    const MOD_ALT: u32 = 1;
    const MOD_CONTROL: u32 = 2;
    const MOD_SHIFT: u32 = 4;
    let parts: Vec<String> = keys.split('+').map(|p| p.trim().to_uppercase()).collect();
    let (key, mods) = parts.split_last()?;
    let mut bits = 0;
    for m in mods {
        bits |= match m.as_str() {
            "CTRL" => MOD_CONTROL,
            "ALT" => MOD_ALT,
            "SHIFT" => MOD_SHIFT,
            _ => return None,
        };
    }
    let vk = match key.as_str() {
        "PRINTSCREEN" => VK_SNAPSHOT,
        k if k.len() == 1 && (k.as_bytes()[0].is_ascii_uppercase() || k.as_bytes()[0].is_ascii_digit()) => k.as_bytes()[0] as u32,
        k if k.len() > 1 && k.starts_with('F') => 0x6f + k[1..].parse::<u32>().ok().filter(|n| (1..=12).contains(n))?,
        _ => return None,
    };
    Some((bits, vk))
}

pub const VK_SNAPSHOT: u32 = 0x2c;

/// Whether Windows itself takes Print Screen to open its own screen capture (Settings >
/// Accessibility > Keyboard, "Use the Print screen key to open screen capture"). On Windows 11 that's
/// on until someone turns it off; Windows only writes the setting once it has been changed.
pub fn windows_owns_print_screen() -> bool {
    #[cfg(windows)]
    {
        if let Some(v) = reg_dword(r"Control Panel\Keyboard", "PrintScreenKeyForSnippingEnabled") {
            return v != 0;
        }
        // Windows 11 is build 22000 and later; the default changed to on in 2023 (22621).
        windows_build() >= 22621
    }
    #[cfg(not(windows))]
    false
}

pub const PRINT_SCREEN_TAKEN: &str =
    "Windows uses Print Screen for its own screen capture. Turn off \"Use the Print screen key to open screen capture\" in Windows Settings, then pick Print Screen again.";

// ---------- Finding and controlling the helper ----------

/// The helper's window title, and the end of its mutex's name: one helper per data folder, like
/// Sketch's own pipe, so a check's helper never meets the user's.
fn tag(dir: &Path) -> String {
    format!("sketch-capture-{}", instance::key_hash(&dir.to_string_lossy()))
}

fn helper_exe() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.with_file_name(HELPER_EXE))
}

/// What the helper starts to open a capture: the launcher in the install layout (F6.1), so the
/// capture opens in the newest Sketch, or the Sketch beside the helper outside it.
fn sketch_exe() -> Option<PathBuf> {
    match crate::layout::install_root() {
        Some(root) => Some(root.join(crate::layout::LAUNCHER_EXE)),
        None => Some(std::env::current_exe().ok()?.with_file_name("sketch.exe")),
    }
}

/// The sign-in entry's command: through the launcher in the install layout, so it always starts
/// the newest version's helper rather than one in a version folder that will be deleted.
fn run_command() -> Option<String> {
    Some(match crate::layout::install_root() {
        Some(root) => format!("\"{}\" --capture-helper", root.join(crate::layout::LAUNCHER_EXE).to_string_lossy()),
        None => format!("\"{}\"", helper_exe()?.to_string_lossy()),
    })
}

pub fn running(dir: &Path) -> bool {
    #[cfg(windows)]
    return imp::find(&tag(dir)).is_some();
    #[cfg(not(windows))]
    {
        let _ = dir;
        false
    }
}

/// Starts the helper if it isn't running, and waits until it holds the keys. Err when it couldn't.
/// A helper from another version (Sketch has restarted into an update since it started) is
/// replaced with this version's.
pub fn start(dir: &Path) -> Result<(), String> {
    if running(dir) {
        #[cfg(windows)]
        let other = imp::helper_path(&tag(dir)).zip(helper_exe()).is_some_and(|(theirs, mine)| !theirs.to_string_lossy().eq_ignore_ascii_case(&mine.to_string_lossy()));
        #[cfg(not(windows))]
        let other = false;
        if !other {
            return Ok(());
        }
        // Stopping a helper takes its notifications away, so the first capture after an update
        // (which starts this Sketch hidden) lost its notification at once until 1.5.2. A helper
        // with one out says so and hands over to this version once it has gone.
        #[cfg(windows)]
        if imp::ask_to_retire(&tag(dir)) {
            return Ok(());
        }
        stop(dir, "a helper from another version of Sketch is running");
    }
    let _ = fs::remove_file(dir.join(STOPPING));
    let exe = helper_exe().filter(|p| p.exists()).ok_or("sketch-capture.exe is missing, so capture keys can't work. Reinstall Sketch.")?;
    let _ = fs::remove_file(error_path(dir));
    let mut cmd = std::process::Command::new(exe);
    if let Some(over) = crate::data_dir_override() {
        cmd.arg(format!("--data-dir={}", over.to_string_lossy()));
    }
    // Out of Sketch's job, if it has one: a Sketch started from a terminal or an app that closes its
    // whole group of programs at once took its helper with it (13 Dec 2026). The helper outlives
    // Sketch on purpose.
    #[cfg(windows)]
    let spawned = {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0100_0000).spawn().or_else(|_| cmd.creation_flags(0).spawn())
    };
    #[cfg(not(windows))]
    let spawned = cmd.spawn();
    let mut child = spawned.map_err(|e| format!("Couldn't start the capture helper: {e}"))?;
    for _ in 0..100 {
        if running(dir) {
            return Ok(());
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    Err(fs::read_to_string(error_path(dir)).unwrap_or_else(|_| "The capture helper didn't start.".into()))
}

/// Tells the helper to quit, and waits until it has. `why` goes in the helper's log.
pub fn stop(dir: &Path, why: &str) {
    #[cfg(windows)]
    if imp::find(&tag(dir)).is_some() {
        let _ = fs::write(dir.join(STOPPING), why);
        helperlog::write(dir, "sketch", &format!("stops the helper: {why}"));
        if let Some(pid) = imp::stop(&tag(dir)) {
            helperlog::write(dir, "sketch", &format!("ended helper {pid}, which didn't quit within 3 seconds of being asked"));
        }
    }
    #[cfg(not(windows))]
    let _ = (dir, why);
}

/// Whether Sketch stopped the helper in the last minute and is about to start it again.
fn sketch_restarting(dir: &Path) -> bool {
    fs::metadata(dir.join(STOPPING)).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age < STOPPING_FOR)
}

/// Starts the helper when you sign in to Windows, or stops doing so. Checks (a data folder of their
/// own) write a stand-in file instead, so they never touch the user's sign-in entries.
/// Taking the entry out also takes out the minute check (`set_check`), which only the helper makes.
fn set_run_entry(on: bool) -> Result<(), String> {
    if let Some(over) = crate::data_dir_override() {
        let file = over.join("run-entry.txt");
        return if on {
            fs::write(&file, run_command().unwrap_or_default().as_bytes()).map_err(|e| e.to_string())
        } else {
            if fs::remove_file(&file).is_ok() {
                set_check(false);
            }
            Ok(())
        };
    }
    #[cfg(windows)]
    {
        if on {
            imp::reg_set(RUN_KEY, RUN_VALUE, &run_command().ok_or("no exe path")?)
        } else {
            // Only when there was an entry, so Sketch doesn't start Task Scheduler on every start.
            if imp::reg_delete(RUN_KEY, RUN_VALUE) {
                set_check(false);
            }
            Ok(())
        }
    }
    #[cfg(not(windows))]
    Ok(())
}

/// The minute check (16 Dec 2026): a Task Scheduler task that runs the launcher with `--capture-helper
/// --if-gone` every minute. The launcher looks for the helper's window and, when it's gone, starts it
/// again (with `--from-check`, so its log says so). Only in the install layout, which has a launcher.
/// Checks (a data folder of their own) get a stand-in file, `check-task.xml`, unless test hooks name
/// a real task to make (`SKETCH_TEST_CHECK_TASK`), which the check deletes afterwards.
fn set_check(on: bool) {
    let Some(root) = crate::layout::install_root() else { return };
    let dir = crate::default_data_dir();
    let name = match crate::data_dir_override() {
        None => CHECK_TASK.to_string(),
        Some(over) => {
            let hooks = std::env::var("SKETCH_TEST_HOOKS").is_ok_and(|v| v == "1");
            match std::env::var("SKETCH_TEST_CHECK_TASK").ok().filter(|n| hooks && !n.is_empty()) {
                Some(name) => name,
                None => {
                    let file = over.join("check-task.xml");
                    let _ = if on { fs::write(&file, check_task_xml(root, Some(over))) } else { fs::remove_file(&file) };
                    return;
                }
            }
        }
    };
    #[cfg(windows)]
    {
        let result = if on { imp::task_set(&name, &check_task_xml(root, crate::data_dir_override().map(|p| p.as_path())), &dir) } else { imp::task_delete(&name) };
        if let Err(e) = result {
            helperlog::helper(&dir, &format!("couldn't {} the minute check ({name}): {e}", if on { "set up" } else { "remove" }));
        }
    }
    #[cfg(not(windows))]
    let _ = (name, dir);
}

/// Escapes text for an XML element.
fn xml_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// The minute check's task, for `schtasks /Create /XML`. It runs only while the user is signed in (the
/// helper needs their desktop), on battery too, and never more than one at a time.
fn check_task_xml(root: &Path, data_dir: Option<&Path>) -> String {
    let launcher = root.join(crate::layout::LAUNCHER_EXE);
    let mut args = "--capture-helper --if-gone".to_string();
    if let Some(d) = data_dir {
        args.push_str(&format!(" \"--data-dir={}\"", d.to_string_lossy()));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts Sketch's capture helper again if it has stopped, so the capture keys keep working. It looks once a minute and does nothing while the helper runs. Sketch removes it when the helper has nothing to do, and when Sketch is uninstalled.</Description>
  </RegistrationInfo>
  <Triggers>
    <TimeTrigger>
      <Repetition>
        <Interval>PT1M</Interval>
        <StopAtDurationEnd>false</StopAtDurationEnd>
      </Repetition>
      <StartBoundary>2026-01-01T00:00:00</StartBoundary>
      <Enabled>true</Enabled>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
      <WorkingDirectory>{}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        xml_text(&launcher.to_string_lossy()),
        xml_text(&args),
        xml_text(&root.to_string_lossy()),
    )
}

/// Whether the helper keeps the install up to date while Sketch is closed: the switch is on, and
/// this is an installed Sketch that has somewhere to update from. A build run from `target` has
/// nothing the helper could update.
fn updates_on(settings: &Settings) -> bool {
    settings.updates && crate::layout::install_root().is_some() && !matches!(crate::update::source(), crate::update::Source::None)
}

/// Whether the helper has anything to do: hold the keys, or keep the install up to date.
fn wanted(settings: &Settings) -> bool {
    settings.keys.as_deref().and_then(parse_keys).is_some() || updates_on(settings)
}

/// Makes the helper match the settings: running (or not), and the sign-in entry. `restart`: the
/// running helper's settings changed, and it reads them only as it starts.
fn apply(dir: &Path, settings: &Settings, restart: bool) -> Result<(), String> {
    if !wanted(settings) {
        stop(dir, "capture has no keys and background updates are off");
        return set_run_entry(false);
    }
    set_run_entry(true)?;
    if restart {
        stop(dir, "its settings changed, so it starts again with them");
    }
    start(dir)
}

/// Sets the capture keys, or removes them (None). Keys Windows or another app already holds are
/// refused, since the helper would never hear them.
pub fn set_keys(dir: &Path, keys: Option<String>, paste_keys: Option<(u32, u32)>) -> Result<(), String> {
    let mut settings = load(dir);
    let Some(keys) = keys else {
        settings.keys = None;
        save(dir, &settings)?;
        // A helper kept for updates lets go of the keys.
        return apply(dir, &settings, true);
    };
    let wanted = parse_keys(&keys).ok_or_else(|| format!("{keys} can't be a Windows shortcut"))?;
    if paste_keys == Some(wanted) {
        return Err(format!("{keys} already opens Sketch with the clipboard picture. Pick other keys."));
    }
    if wanted == (0, VK_SNAPSHOT) && windows_owns_print_screen() {
        return Err(PRINT_SCREEN_TAKEN.into());
    }
    // The helper holds the keys it has now, so they'd look taken.
    stop(dir, "new capture keys are being tried");
    if capture::hotkey_taken(wanted.0, wanted.1) {
        let _ = apply(dir, &settings, false);
        return Err(format!("Another app already uses {}. Pick other keys.", keys.replace("PrintScreen", "Print Screen")));
    }
    settings.keys = Some(keys);
    save(dir, &settings)?;
    apply(dir, &settings, false)
}

/// What happens after a capture, whether Sketch hides first, whether Left Shift opens it and
/// whether the helper updates Sketch while it's closed; the keys stay as they are, and so does
/// anything not given.
pub fn set_options(dir: &Path, after: Option<After>, hide: Option<bool>, shift_open: Option<bool>, updates: Option<bool>) -> Result<(), String> {
    let mut settings = load(dir);
    if let Some(after) = after {
        settings.after = after;
    }
    if let Some(hide) = hide {
        settings.hide = hide;
    }
    if let Some(shift_open) = shift_open {
        settings.shift_open = shift_open;
    }
    let switched = updates.is_some_and(|u| u != settings.updates);
    if let Some(updates) = updates {
        settings.updates = updates;
    }
    save(dir, &settings)?;
    if switched {
        // The helper starts or stops, or restarts to start or stop its update checks.
        apply(dir, &settings, true)?;
    }
    Ok(())
}

/// What Settings shows: the after-capture choice, whether Sketch hides while capturing, whether
/// Left Shift opens a capture, whether the helper updates Sketch while it's closed, and why the
/// keys aren't working, if they aren't.
#[derive(Serialize)]
pub struct Options {
    after: After,
    hide: bool,
    #[serde(rename = "shiftOpen")]
    shift_open: bool,
    updates: bool,
    error: Option<String>,
}

pub fn options(dir: &Path) -> Options {
    let s = load(dir);
    let error = s.keys.as_ref().and_then(|_| fs::read_to_string(error_path(dir)).ok());
    Options { after: s.after, hide: s.hide, shift_open: s.shift_open, updates: s.updates, error }
}

/// As Sketch starts: the capture shortcut Sketch used to keep in the Start menu (until Oct 2026)
/// moves to the helper, so the same keys keep working with Sketch closed, and the helper starts if
/// it has anything to do. Runs on a thread of its own, so it never slows the start.
pub fn init(dir: PathBuf, old_keys: impl FnOnce() -> Option<String> + Send + 'static) {
    std::thread::spawn(move || {
        clean_old(&dir);
        if crate::data_dir_override().is_none() && !settings_path(&dir).exists() {
            if let Some(keys) = old_keys().filter(|k| parse_keys(k).is_some()) {
                let settings = Settings { keys: Some(keys), ..Settings::default() };
                if save(&dir, &settings).is_ok() {
                    crate::shell::remove_capture_shortcut();
                }
            }
        }
        let settings = load(&dir);
        // Also puts back the sign-in entry that the old "Keep capture ready" switch took out. A build
        // run from `target` with nothing to do leaves an installed Sketch's helper for the same data
        // folder alone.
        if wanted(&settings) || crate::layout::install_root().is_some() {
            let _ = apply(&dir, &settings, false);
        }
    });
}

/// Opens Windows Settings at the keyboard page, where the Print Screen setting is.
pub fn open_keyboard_settings() {
    #[cfg(windows)]
    let _ = crate::shell::quiet("explorer.exe").arg("ms-settings:easeofaccess-keyboard").spawn();
}

// ---------- The helper process ----------

struct Helper {
    dir: PathBuf,
    sketch: PathBuf,
}

static HELPER: OnceLock<Helper> = OnceLock::new();

/// For checks (test hooks only): act as if the keys were pressed, as if the newest notification
/// was clicked, and as if it was dismissed.
pub const WM_TEST_KEYS: u32 = 0x8000 + 3;
pub const WM_TEST_CLICK: u32 = 0x8000 + 4;
pub const WM_TEST_DISMISS: u32 = 0x8000 + 5;
/// Answers how many Left Shift watches (F16) are listening.
pub const WM_TEST_WATCHING: u32 = 0x8000 + 6;
/// From a Sketch of another version (not test-only): make way for that version's helper. Answers 1
/// when the helper will once its notifications have gone, 0 when Sketch should stop it now. Helpers
/// from before 1.5.2 don't know it and answer 0.
const WM_RETIRE: u32 = 0x8000 + 7;
/// Posted by a retiring helper to itself once its last notification has gone.
const WM_HAND_OVER: u32 = 0x8000 + 8;

/// A Sketch of another version is waiting for this helper to make way.
static RETIRING: AtomicBool = AtomicBool::new(false);
/// This helper is handing over: once it has ended, the launcher starts the current version's.
static HANDING_OVER: AtomicBool = AtomicBool::new(false);

/// `sketch-capture.exe`'s whole life: hold the keys until told to quit.
pub fn main() {
    // Run by Sketch for its own captures (F16): only watch for the Left Shift tap, then quit.
    if let Some(id) = std::env::args().find_map(|a| a.strip_prefix("--shift-tap=").and_then(|id| id.parse().ok())) {
        crate::shift_tap::watch_for_sketch(id);
        return;
    }
    capture::dpi_aware();
    let dir = crate::default_data_dir();
    // Asked before the log's first line makes the folder look used.
    let new = is_new(&dir);
    log_panics(dir.clone());
    let from_check = std::env::args().any(|a| a == "--from-check");
    helperlog::helper(&dir, &format!("started{}: {}", if from_check { " by the minute check" } else { "" }, about_this_process()));
    if from_check && sketch_restarting(&dir) {
        end(&dir, "Sketch is restarting the helper itself, so the minute check leaves it to Sketch");
        return;
    }
    // The installer starts the helper after a new install, maybe before Sketch's first start.
    if new {
        claim_defaults(&dir);
    }
    let settings = load(&dir);
    let keys = settings.keys.as_deref().and_then(parse_keys);
    let updates = updates_on(&settings);
    if keys.is_none() && !updates {
        // Nothing to do. The installer starts the helper after every install, and a sign-in entry
        // may be left from before, so that goes too.
        let _ = set_run_entry(false);
        end(&dir, "nothing to do (capture has no keys and background updates are off), so it quits and won't start at sign-in");
        return;
    }
    let Some(sketch) = sketch_exe() else {
        end(&dir, "couldn't work out where sketch.exe is");
        return;
    };
    #[cfg(windows)]
    {
        let tag = tag(&dir);
        // One helper per data folder: a second start (the sign-in entry and Sketch at once) quits.
        let Some(_mutex) = imp::claim(&tag) else {
            end(&dir, "another helper is already running for this data folder");
            return;
        };
        // Now the only helper: if the one before ended without a word, it was ended from outside.
        if let Some((pid, at)) = helperlog::silent_end(&helperlog::read(&dir)) {
            helperlog::helper(
                &dir,
                &format!("the helper before (pid {pid}, last heard from {at}) ended without saying why: something ended it from outside (Task Manager, taskkill /F, the group of programs it was started from closing, or Windows) or it crashed hard"),
            );
        }
        helperlog::helper(&dir, helperlog::RUNNING);
        // After an install, before Sketch has started, only the helper is there to make it.
        if let Err(e) = set_run_entry(true) {
            helperlog::helper(&dir, &format!("couldn't add the sign-in entry: {e}"));
        }
        set_check(true);
        imp::com_init();
        clean_old(&dir);
        // Notifications left in the notification centre by Sketch before F12, which do nothing
        // when clicked. Not for checks, which mustn't touch the user's, nor while a Sketch runs,
        // whose own capture notifications still work.
        if crate::data_dir_override().is_none() && !instance::running(&dir.to_string_lossy()) {
            note::clear_centre();
        }
        let _ = HELPER.set(Helper { dir: dir.clone(), sketch });
        // F16: with no Sketch window open, the helper keeps the install up to date.
        if updates {
            crate::update::run_in_helper(dir.clone());
        }
        // Keys another app took are no reason to stop updating.
        imp::serve(&tag, keys, settings.keys.as_deref().unwrap_or(""), updates, &error_path(&dir));
        end(&dir, "its window closed for a reason it didn't hear");
        note::close_all();
        if HANDING_OVER.load(Ordering::SeqCst) {
            start_successor();
        }
    }
    #[cfg(not(windows))]
    let _ = (keys, sketch);
}

/// Logs why the helper is ending, once: the first reason is the real one.
fn end(dir: &Path, why: &str) {
    static ENDED: AtomicBool = AtomicBool::new(false);
    if !ENDED.swap(true, Ordering::SeqCst) {
        helperlog::helper(dir, &format!("{} {why}", helperlog::END));
    }
}

/// A line in the log from the helper's window, which has no data folder of its own.
fn helper_note(text: &str) {
    if let Some(h) = HELPER.get() {
        helperlog::helper(&h.dir, text);
    }
}

/// `end` from the helper's window.
fn end_here(why: &str) {
    if let Some(h) = HELPER.get() {
        end(&h.dir, why);
    }
}

/// A panic ends the helper at once (`panic = "abort"`), so it's logged on the way.
fn log_panics(dir: PathBuf) {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        end(&dir, &format!("crashed: {info}"));
        before(info);
    }));
}

/// The version, and who started this helper and how, for the log.
fn about_this_process() -> String {
    let stamp = crate::stamp::get();
    let commit = if stamp.commit.is_empty() { "no build stamp".to_string() } else { stamp.commit.chars().take(7).collect() };
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    #[cfg(windows)]
    let more = format!(", {}, {}", imp::parent(), imp::job());
    #[cfg(not(windows))]
    let more = String::new();
    format!("version {} ({commit}), {exe}{more}", env!("CARGO_PKG_VERSION"))
}

/// The keys were pressed.
fn on_keys() {
    let Some(h) = HELPER.get() else { return };
    // In Sketch, Sketch takes it: it hides its own windows before freezing the screen.
    if imp_sketch_in_front(&h.sketch) {
        let message = instance::Message { args: vec![h.sketch.to_string_lossy().into_owned(), "--capture".into()], cwd: String::new() };
        if instance::send(&h.dir.to_string_lossy(), &message) {
            return;
        }
    }
    if !capture::begin() {
        return;
    }
    std::thread::spawn(|| {
        let shot = capture::pick();
        capture::end();
        if let Some(shot) = shot {
            deliver(shot);
        }
    });
}

fn imp_sketch_in_front(sketch: &Path) -> bool {
    #[cfg(windows)]
    return imp::foreground_path().is_some_and(|p| crate::layout::is_sketch_exe(&p) || p == sketch);
    #[cfg(not(windows))]
    {
        let _ = sketch;
        false
    }
}

/// On the clipboard, then a notification that opens it in Sketch, or straight into Sketch.
fn deliver(shot: Shot) {
    let Some(h) = HELPER.get() else { return };
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    // Read now rather than at start, so a change in Settings counts without restarting the helper.
    let settings = load(&h.dir);
    // F16: a tap of Left Shift in the next second opens it, as the click does. Listening starts
    // before the clipboard, the file and the notification, which take a few hundred ms on a big
    // capture: until 24 Oct 2026 it started after them, and a quick tap went unheard. A tap that
    // beats the notification waits for it.
    if settings.after == After::Notify && settings.shift_open {
        crate::shift_tap::watch(move || note::click_soon(id));
    }
    crate::copy_shot(&shot);
    let file = h.dir.join("captures").join(format!("{}-{id}.rgba", std::process::id()));
    if write_shot(&file, &shot).is_err() {
        return;
    }
    if settings.after == After::Open {
        open_in_sketch(&file, false);
        return;
    }
    let waiting = file.clone();
    let shown = note::show(&h.dir, id, &shot, move |event| {
        match event {
            note::Event::Clicked => hand_to_sketch(&waiting, &["--from-note".into(), format!("--reveal={id}")]),
            note::Event::Closed => {
                let _ = fs::remove_file(&waiting);
                // The hidden Sketch waiting for this notification closes with it.
                let _ = send_to_sketch(&h.dir, &h.sketch, &[format!("--drop-hidden={id}")]);
            }
        }
        hand_over_if_free();
    });
    if !shown {
        open_in_sketch(&file, false);
        return;
    }
    // F12: with Sketch closed, a hidden Sketch starts now with the capture loaded, so clicking the
    // notification only has to show it. A running Sketch ignores this unless its own hidden window
    // is waiting for an older capture, which this one replaces.
    hand_to_sketch(&file, &["--from-note".into(), format!("--hidden={id}")]);
    note::close_older(id);
}

/// A Sketch of another version asks this helper to make way (`WM_RETIRE`). With no notification out,
/// it answers no and Sketch stops it as before. With one out it answers yes, keeps the keys, and
/// hands over once the last notification has gone (`hand_over_if_free`). Outside the install layout
/// there's no launcher to start the next helper, so Sketch stops it as before.
fn retire_later() -> bool {
    if crate::layout::install_root().is_none() || !note::showing() {
        return false;
    }
    RETIRING.store(true, Ordering::SeqCst);
    // The last notification may have gone since `showing`.
    hand_over_if_free();
    true
}

/// A retiring helper with no notification left hands over (`WM_HAND_OVER`), once.
fn hand_over_if_free() {
    if !RETIRING.load(Ordering::SeqCst) || note::showing() || HANDING_OVER.swap(true, Ordering::SeqCst) {
        return;
    }
    #[cfg(windows)]
    if let Some(h) = HELPER.get() {
        imp::post_hand_over(&tag(&h.dir));
    }
}

/// A retiring helper's last step: the launcher waits for this helper to end, then starts the current
/// version's helper, so the two never hold the keys at once.
fn start_successor() {
    let Some(root) = crate::layout::install_root() else { return };
    let mut cmd = std::process::Command::new(root.join(crate::layout::LAUNCHER_EXE));
    cmd.arg("--wait-pid").arg(std::process::id().to_string()).arg("--capture-helper");
    if let Some(over) = crate::data_dir_override() {
        cmd.arg(format!("--data-dir={}", over.to_string_lossy()));
    }
    // The install folder, never a version folder, which a working folder would keep from being deleted.
    cmd.current_dir(root);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Out of the helper's job, if it has one, so it outlives this helper.
        cmd.creation_flags(0x0100_0000);
        if cmd.spawn().is_ok() {
            return;
        }
        cmd.creation_flags(0);
    }
    let _ = cmd.spawn();
}

/// Hands a command line to the running Sketch over its pipe, as a second launch would, without
/// starting a process. False when no Sketch is running.
fn send_to_sketch(dir: &Path, sketch: &Path, args: &[String]) -> bool {
    let mut all = vec![sketch.to_string_lossy().into_owned()];
    all.extend_from_slice(args);
    instance::send(&dir.to_string_lossy(), &instance::Message { args: all, cwd: String::new() })
}

/// The capture and `args` to the running Sketch, or to a new one started with them.
fn hand_to_sketch(file: &Path, args: &[String]) {
    let Some(h) = HELPER.get() else { return };
    let mut all = vec![format!("--open-capture={}", file.to_string_lossy())];
    all.extend_from_slice(args);
    // `send_to_sketch` passes the foreground on too, so a shown capture comes to the front.
    if !send_to_sketch(&h.dir, &h.sketch, &all) {
        let _ = std::process::Command::new(&h.sketch).args(&all).spawn();
    }
}

/// Starts Sketch with the capture, or hands it to the running Sketch, which opens it like a paste.
/// `from_note`: the notification was clicked, so closing the capture won't ask about saving.
fn open_in_sketch(file: &Path, from_note: bool) {
    let Some(h) = HELPER.get() else { return };
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let mut cmd = std::process::Command::new(&h.sketch);
    cmd.arg(format!("--open-capture={}", file.to_string_lossy()));
    if from_note {
        cmd.arg("--from-note");
    }
    let _ = cmd.spawn();
}

#[cfg(windows)]
fn reg_dword(key: &str, value: &str) -> Option<u32> {
    imp::reg_dword(key, value)
}

#[cfg(windows)]
fn windows_build() -> u32 {
    imp::reg_string_hklm(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuildNumber").and_then(|s| s.parse().ok()).unwrap_or(0)
}

#[cfg(windows)]
mod imp {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::*;
    use windows::Win32::System::Threading::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
    use windows::Win32::UI::WindowsAndMessaging::*;

    use super::{on_keys, CLASS, WM_HAND_OVER, WM_RETIRE, WM_TEST_CLICK, WM_TEST_DISMISS, WM_TEST_KEYS, WM_TEST_WATCHING};

    pub fn find(tag: &str) -> Option<HWND> {
        unsafe { FindWindowW(&HSTRING::from(super::CLASS), &HSTRING::from(tag)).ok().filter(|h| !h.is_invalid()) }
    }

    /// Asks the running helper to make way for this version's (`WM_RETIRE`): true when it will hand
    /// over by itself once its notifications have gone.
    pub fn ask_to_retire(tag: &str) -> bool {
        let Some(hwnd) = find(tag) else { return false };
        let mut answer = 0usize;
        let sent = unsafe { SendMessageTimeoutW(hwnd, WM_RETIRE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 2000, Some(&mut answer)) };
        sent.0 != 0 && answer == 1
    }

    pub fn post_hand_over(tag: &str) {
        if let Some(hwnd) = find(tag) {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_HAND_OVER, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Some(pid) when the helper didn't quit when asked and was ended.
    pub fn stop(tag: &str) -> Option<u32> {
        let hwnd = find(tag)?;
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
            let process = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid).ok();
            let _ = SendMessageTimeoutW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 2000, None);
            let mut ended = None;
            if let Some(p) = process {
                if WaitForSingleObject(p, 3000) != windows::Win32::Foundation::WAIT_OBJECT_0 {
                    let _ = TerminateProcess(p, 1);
                    let _ = WaitForSingleObject(p, 1000);
                    ended = Some(pid);
                }
                let _ = CloseHandle(p);
            }
            ended
        }
    }

    /// Makes or replaces a Task Scheduler task from its XML, through `schtasks` (no window). The XML
    /// goes through a file, UTF-16 as the XML says.
    pub fn task_set(name: &str, xml: &str, dir: &std::path::Path) -> Result<(), String> {
        let file = dir.join(format!("check-task.{}.xml", std::process::id()));
        let bytes: Vec<u8> = [0xff, 0xfe].into_iter().chain(xml.encode_utf16().flat_map(|u| u.to_le_bytes())).collect();
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
        let out = crate::shell::quiet("schtasks.exe").args(["/Create", "/F", "/TN", name, "/XML"]).arg(&file).output();
        let _ = std::fs::remove_file(&file);
        let out = out.map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(crate::update::first_line(&String::from_utf8_lossy(&out.stderr)))
        }
    }

    pub fn task_delete(name: &str) -> Result<(), String> {
        let out = crate::shell::quiet("schtasks.exe").args(["/Delete", "/F", "/TN", name]).output().map_err(|e| e.to_string())?;
        // A task that isn't there is gone already.
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.success() || err.contains("cannot find") {
            Ok(())
        } else {
            Err(crate::update::first_line(&err))
        }
    }

    /// The process that started this one: `parent 1234 (explorer.exe)`.
    pub fn parent() -> String {
        use windows::Win32::System::Diagnostics::ToolHelp::*;
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return "parent unknown".into() };
            let mut list: Vec<(u32, u32, String)> = Vec::new();
            let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut entry).is_ok();
            while ok {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                list.push((entry.th32ProcessID, entry.th32ParentProcessID, String::from_utf16_lossy(&entry.szExeFile[..len])));
                ok = Process32NextW(snap, &mut entry).is_ok();
            }
            let _ = CloseHandle(snap);
            let me = GetCurrentProcessId();
            let Some(&(_, parent, _)) = list.iter().find(|p| p.0 == me) else { return "parent unknown".into() };
            match list.iter().find(|p| p.0 == parent) {
                Some((_, _, name)) => format!("parent {parent} ({name})"),
                None => format!("parent {parent} (already ended)"),
            }
        }
    }

    /// Whether this process is in a job (a group of programs that can be ended together), and whether
    /// closing it ends this one.
    pub fn job() -> String {
        use windows::Win32::System::JobObjects::*;
        unsafe {
            let mut inside = windows::core::BOOL(0);
            if IsProcessInJob(GetCurrentProcess(), None, &mut inside).is_err() || !inside.as_bool() {
                return "not in a job".into();
            }
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            if QueryInformationJobObject(None, JobObjectExtendedLimitInformation, &mut info as *mut _ as *mut _, size, None).is_err() {
                return "in a job".into();
            }
            let flags = info.BasicLimitInformation.LimitFlags;
            let kills = flags.contains(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
            format!("in a job{}", if kills { " that ends it when the job closes" } else { "" })
        }
    }

    /// Held for the helper's whole life; None when another helper for this data folder has it.
    pub fn claim(tag: &str) -> Option<HANDLE> {
        unsafe {
            let m = CreateMutexW(None, true, &HSTRING::from(format!(r"Local\{tag}"))).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(m);
                return None;
            }
            Some(m)
        }
    }

    /// Notifications are WinRT, which needs COM on the threads that show them.
    pub fn com_init() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
    }

    fn test_hooks() -> bool {
        std::env::var("SKETCH_TEST_HOOKS").is_ok_and(|v| v == "1")
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_HOTKEY => on_keys(),
            WM_TEST_KEYS if test_hooks() => on_keys(),
            WM_TEST_CLICK if test_hooks() => {
                std::thread::spawn(|| crate::note::click_newest());
            }
            WM_TEST_DISMISS if test_hooks() => {
                std::thread::spawn(|| crate::note::dismiss_newest());
            }
            WM_TEST_WATCHING if test_hooks() => return LRESULT(crate::shift_tap::watching() as isize),
            WM_RETIRE => return LRESULT(super::retire_later() as isize),
            WM_HAND_OVER => {
                super::end_here("handing over to the newer version's helper");
                let _ = DestroyWindow(hwnd);
            }
            WM_CLOSE => {
                // Windows doesn't say who sent it: Sketch and the installer log a line first.
                let how = if InSendMessageEx(None) & ISMEX_SEND != 0 { "sent by another program" } else { "posted" };
                super::end_here(&format!("asked to quit (WM_CLOSE, {how})"));
                let _ = DestroyWindow(hwnd);
            }
            WM_QUERYENDSESSION => {
                super::helper_note(&format!("Windows asks whether it can end the session ({})", session(lparam)));
                return LRESULT(1);
            }
            WM_ENDSESSION if wparam.0 != 0 => {
                // The process ends without WM_DESTROY, so tidy the notifications now.
                crate::note::close_all();
                if lparam.0 as u32 & ENDSESSION_CLOSEAPP != 0 {
                    // Restart Manager asks programs to close so an installer can replace files they
                    // use; it ends those that don't. The minute check brings the helper back.
                    super::end_here(&format!("closed by Windows Restart Manager ({})", session(lparam)));
                    let _ = DestroyWindow(hwnd);
                } else {
                    super::end_here(&format!("Windows is ending the session ({})", session(lparam)));
                }
            }
            WM_ENDSESSION => super::helper_note("Windows didn't end the session after all"),
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
        }
        LRESULT(0)
    }

    /// What `WM_QUERYENDSESSION` and `WM_ENDSESSION` say about why.
    fn session(lparam: LPARAM) -> &'static str {
        let flags = lparam.0 as u32;
        if flags & ENDSESSION_CLOSEAPP != 0 {
            "an installer or update needs a file it uses"
        } else if flags & ENDSESSION_LOGOFF != 0 {
            "signing out"
        } else {
            "shutting down or restarting"
        }
    }

    /// Makes the hidden window, holds the keys (if any) and runs until told to quit. Keys it can't
    /// hold are written to `error_file` for Settings, and end it unless `keep`. `named`: the keys as
    /// Settings shows them, for the log.
    pub fn serve(tag: &str, keys: Option<(u32, u32)>, named: &str, keep: bool, error_file: &std::path::Path) {
        if let Err(e) = try_serve(tag, keys, named, keep, error_file) {
            super::end_here(&e);
            let _ = std::fs::write(error_file, e);
        }
    }

    fn try_serve(tag: &str, keys: Option<(u32, u32)>, named: &str, keep: bool, error_file: &std::path::Path) -> Result<(), String> {
        unsafe {
            let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let class = HSTRING::from(CLASS);
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class.as_ptr()),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            // A top-level window that's never shown, rather than a message-only one, so FindWindow
            // (Sketch, the installer) can find it.
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, &class, &HSTRING::from(tag), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance.into()), None)
                .map_err(|e| e.to_string())?;
            match keys {
                Some((mods, vk)) => {
                    if RegisterHotKey(Some(hwnd), 1, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk).is_ok() {
                        let _ = std::fs::remove_file(error_file);
                        super::helper_note(&format!("holding the capture keys {named}{}", if keep { ", and keeping Sketch up to date" } else { "" }));
                    } else {
                        let taken = "Another app took the capture keys, so they don't work right now. Pick other keys in Settings.";
                        if !keep {
                            let _ = DestroyWindow(hwnd);
                            // Stays ended until the next sign-in, Sketch start or new keys, as before the minute check,
                            // rather than starting and failing again every minute.
                            super::set_check(false);
                            return Err(taken.into());
                        }
                        super::helper_note(&format!("couldn't hold the capture keys {named}: another app has them; still keeping Sketch up to date"));
                        let _ = std::fs::write(error_file, taken);
                    }
                }
                None => super::helper_note("no capture keys; keeping Sketch up to date"),
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }

    /// The program a process runs.
    fn process_path(pid: u32) -> Option<std::path::PathBuf> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
            let _ = CloseHandle(p);
            ok.then(|| std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
        }
    }

    /// The program of the window in front.
    pub fn foreground_path() -> Option<std::path::PathBuf> {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid as *mut u32)) };
        process_path(pid)
    }

    /// The program of the running helper for this data folder.
    pub fn helper_path(tag: &str) -> Option<std::path::PathBuf> {
        let hwnd = find(tag)?;
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32)) };
        process_path(pid)
    }

    pub fn reg_set(key: &str, value: &str, data: &str) -> Result<(), String> {
        let wide: Vec<u16> = data.encode_utf16().chain(std::iter::once(0)).collect();
        let err = unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(value), REG_SZ.0, Some(wide.as_ptr() as *const _), (wide.len() * 2) as u32)
        };
        if err.is_ok() {
            Ok(())
        } else {
            Err(format!("Couldn't add Sketch's capture to Windows sign-in ({})", err.0))
        }
    }

    /// True when there was a value to delete.
    pub fn reg_delete(key: &str, value: &str) -> bool {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(value)).is_ok() }
    }

    pub fn reg_dword(key: &str, value: &str) -> Option<u32> {
        let mut data = 0u32;
        let mut size = 4u32;
        let err = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(value), RRF_RT_REG_DWORD, None, Some(&mut data as *mut u32 as *mut _), Some(&mut size))
        };
        err.is_ok().then_some(data)
    }

    pub fn reg_string_hklm(key: &str, value: &str) -> Option<String> {
        let mut buf = [0u16; 64];
        let mut size = (buf.len() * 2) as u32;
        let err = unsafe {
            RegGetValueW(HKEY_LOCAL_MACHINE, &HSTRING::from(key), &HSTRING::from(value), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size))
        };
        if err.is_err() {
            return None;
        }
        let n = (size as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_parse_in_either_order_and_take_print_screen() {
        assert_eq!(parse_keys("Ctrl+Alt+S"), Some((3, b'S' as u32)));
        assert_eq!(parse_keys("Alt+Ctrl+S"), Some((3, b'S' as u32)));
        assert_eq!(parse_keys("Ctrl+Shift+F12"), Some((6, 0x7b)));
        assert_eq!(parse_keys("PrintScreen"), Some((0, VK_SNAPSHOT)));
        assert_eq!(parse_keys("Ctrl+PrintScreen"), Some((2, VK_SNAPSHOT)));
        assert_eq!(parse_keys("Ctrl+Shift+F13"), None);
        assert_eq!(parse_keys("Ctrl+Win+S"), None);
    }

    #[test]
    fn a_saved_capture_reads_back_once() {
        let dir = std::env::temp_dir().join(format!("sketch-helper-test-{}", std::process::id()));
        let path = dir.join("shot.rgba");
        let shot = Shot { width: 3, height: 2, rgba: (0..24).collect() };
        write_shot(&path, &shot).unwrap();
        let back = take_shot(&path).unwrap();
        assert_eq!((back.width, back.height, back.rgba), (3, 2, shot.rgba));
        assert!(!path.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_settings_mean_no_keys() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, Settings { keys: None, after: After::Notify, hide: false, shift_open: true, updates: true });
    }

    #[test]
    fn an_old_file_with_the_background_switch_still_reads_and_updates() {
        let s: Settings = serde_json::from_str(r#"{"keys":"Alt+Shift+S","background":false,"after":"open"}"#).unwrap();
        assert_eq!(s, Settings { keys: Some("Alt+Shift+S".into()), after: After::Open, hide: false, shift_open: true, updates: true });
        let off: Settings = serde_json::from_str(r#"{"keys":null,"updates":false}"#).unwrap();
        assert!(!off.updates);
    }

    #[test]
    fn only_a_missing_or_empty_data_folder_is_new() {
        let dir = std::env::temp_dir().join(format!("sketch-helper-new-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(is_new(&dir));
        fs::create_dir_all(&dir).unwrap();
        assert!(is_new(&dir));
        fs::create_dir_all(dir.join("EBWebView")).unwrap();
        assert!(!is_new(&dir));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_default_keys_are_a_capture_key() {
        assert_eq!(parse_keys(DEFAULT_KEYS), Some((1 | 4, b'S' as u32)));
    }

    #[test]
    fn the_window_name_hash_matches_the_launchers() {
        // sketch-launcher.rs finds the helper's window with its own copy of this hash.
        assert_eq!(instance::key_hash(r"D:\Data\app.sketch.desktop"), "e563ba321e59869e");
    }

    #[test]
    fn the_minute_check_runs_the_launcher_and_escapes_paths() {
        let xml = check_task_xml(Path::new(r"C:\Apps\R&D Sketch"), Some(Path::new(r"D:\data")));
        assert!(xml.contains(r"<Command>C:\Apps\R&amp;D Sketch\sketch.exe</Command>"), "{xml}");
        assert!(xml.contains(r"<Arguments>--capture-helper --if-gone &quot;--data-dir=D:\data&quot;</Arguments>"), "{xml}");
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        let real = check_task_xml(Path::new(r"C:\Sketch"), None);
        assert!(real.contains("<Arguments>--capture-helper --if-gone</Arguments>"), "{real}");
    }

    #[test]
    fn hiding_while_capturing_is_off_unless_turned_on() {
        let old: Settings = serde_json::from_str(r#"{"keys":null,"after":"notify"}"#).unwrap();
        assert!(!old.hide);
        let on: Settings = serde_json::from_str(r#"{"keys":null,"after":"notify","hide":true}"#).unwrap();
        assert!(on.hide);
    }
}
