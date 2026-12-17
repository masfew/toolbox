//! The capture helper's log, `helper.log` in the data folder: when each helper started (its
//! version, who started it, whether it holds the keys) and why it ended, so a helper that goes away
//! leaves a reason behind. Sketch adds a line whenever it stops the helper, and the installer when it
//! does. A helper that ends without a word (ended from outside: Task Manager, `taskkill /F`, the
//! group of programs it was started in closing) can't write anything, so the next helper says so as
//! it starts (`silent_end`).
//!
//! Every line is `[local time] <who> <pid>: <what>`. The file stays small: past `LIMIT` it becomes
//! `helper.log.old` (replacing the one before) and a new one starts.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const FILE: &str = "helper.log";
const OLD: &str = "helper.log.old";
const LIMIT: u64 = 64 * 1024;
/// A helper writes this once it holds the data folder's helper mutex: from then on it's the helper.
pub const RUNNING: &str = "running";
/// The start of every line that says why a helper ended.
pub const END: &str = "end:";

pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// Adds a line. `who` is `helper`, `sketch` or the like; the process id goes after it.
pub fn write(dir: &Path, who: &str, text: &str) {
    let file = path(dir);
    if fs::metadata(&file).is_ok_and(|m| m.len() > LIMIT) {
        let _ = fs::rename(&file, dir.join(OLD));
    }
    let _ = fs::create_dir_all(dir);
    let line = format!("[{}] {who} {}: {text}\n", now(), std::process::id());
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&file) {
        // One write per line, so lines from Sketch and the helper never mix.
        let _ = f.write_all(line.as_bytes());
    }
}

/// The helper's own lines.
pub fn helper(dir: &Path, text: &str) {
    write(dir, "helper", text);
}

/// Both files, oldest first.
pub fn read(dir: &Path) -> String {
    let mut all = fs::read_to_string(dir.join(OLD)).unwrap_or_default();
    all.push_str(&fs::read_to_string(path(dir)).unwrap_or_default());
    all
}

/// The last helper that said it was running and never said why it ended, with the time of its last
/// line (when it was last heard from). A line `end: ...` from the helper itself, or `ended helper
/// <pid> ...` from whoever ended it (Sketch, when a helper didn't quit when asked), counts as a reason.
pub fn silent_end(log: &str) -> Option<(u32, String)> {
    // The pid, the time of its last line, and whether it gave a reason.
    let mut last: Option<(u32, String, bool)> = None;
    for line in log.lines() {
        let Some((time, rest)) = line.strip_prefix('[').and_then(|l| l.split_once("] ")) else { continue };
        let Some((who, text)) = rest.split_once(": ") else { continue };
        let Some((role, pid)) = who.split_once(' ') else { continue };
        let Ok(pid) = pid.parse::<u32>() else { continue };
        if role == "helper" && text == RUNNING {
            last = Some((pid, time.to_string(), false));
            continue;
        }
        let Some(l) = last.as_mut() else { continue };
        if role == "helper" && pid == l.0 {
            l.1 = time.to_string();
            l.2 |= text.starts_with(END);
        } else if text.strip_prefix("ended helper ").and_then(|t| t.split(|c: char| !c.is_ascii_digit()).next()).and_then(|p| p.parse::<u32>().ok()) == Some(l.0) {
            l.2 = true;
        }
    }
    last.filter(|l| !l.2).map(|l| (l.0, l.1))
}

/// Local time, as people read it: `2026-12-16 15:27:03`.
fn now() -> String {
    #[cfg(windows)]
    {
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        format!("{secs}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_that_ended_without_a_word_is_found() {
        let log = "\
[2026-12-16 15:00:00] helper 10: started, version 1.10.1
[2026-12-16 15:00:00] helper 10: running
[2026-12-16 15:00:01] helper 10: holding the capture keys
[2026-12-16 15:20:00] helper 22: started, version 1.10.1
[2026-12-16 15:20:00] helper 22: end: another helper already runs for this data folder
[2026-12-16 15:27:00] helper 10: fetched
";
        assert_eq!(silent_end(log), Some((10, "2026-12-16 15:27:00".into())));
    }

    #[test]
    fn a_helper_that_said_why_it_ended_is_not() {
        let quit = "[t1] helper 10: running\n[t2] helper 10: end: asked to quit (WM_CLOSE)\n";
        assert_eq!(silent_end(quit), None);
        let ended = "[t1] helper 10: running\n[t2] sketch 7: ended helper 10, which didn't quit when asked\n";
        assert_eq!(silent_end(ended), None);
        // Another helper's end says nothing about this one.
        let other = "[t1] helper 10: running\n[t2] sketch 7: ended helper 11, which didn't quit when asked\n";
        assert_eq!(silent_end(other), Some((10, "t1".into())));
        assert_eq!(silent_end(""), None);
    }

    #[test]
    fn the_log_rolls_over_and_reads_back_whole() {
        let dir = std::env::temp_dir().join(format!("sketch-helperlog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(path(&dir), vec![b'x'; LIMIT as usize + 1]).unwrap();
        helper(&dir, RUNNING);
        assert!(dir.join(OLD).exists());
        let text = fs::read_to_string(path(&dir)).unwrap();
        assert!(text.ends_with(&format!("helper {}: running\n", std::process::id())), "{text}");
        assert!(read(&dir).len() > LIMIT as usize);
        let _ = fs::remove_dir_all(dir);
    }
}
