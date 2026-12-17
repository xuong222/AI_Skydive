//! Process identity on Linux: a pid plus its start time from /proc, so a
//! reused pid never passes as the bound target.

use freefall_client_core::privacy::ProcessProbe;

/// The file name of an executable path. A kernel ` (deleted)` suffix, left
/// when the binary was replaced, is not part of the name a user types.
pub fn file_name(path: &str) -> &str {
    let tail = path.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(path);
    tail.strip_suffix(" (deleted)").unwrap_or(tail)
}

/// The name a user types for a pid: the file name of `/proc/<pid>/exe`, or
/// `/proc/<pid>/comm` when the executable path cannot be read. None off Linux,
/// and none when the process is gone.
#[cfg(target_os = "linux")]
pub fn process_name(pid: u32) -> Option<String> {
    if let Some(name) = std::fs::read_link(format!("/proc/{pid}/exe")).ok().and_then(|path| {
        let text = path.to_string_lossy();
        let name = file_name(&text);
        (!name.is_empty()).then(|| name.to_string())
    }) {
        return Some(name);
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim();
    (!comm.is_empty()).then(|| comm.to_string())
}

#[cfg(not(target_os = "linux"))]
pub fn process_name(pid: u32) -> Option<String> {
    let _ = pid;
    None
}

/// Field 22 (starttime, clock ticks since boot) of /proc/<pid>/stat. The
/// command name (field 2) is in parentheses and may hold spaces or ')', so
/// parse after the last ')'.
pub fn start_time_from_stat(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // rest starts at field 3 (state); starttime is field 22, so index 19 here.
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Reads /proc on Linux; on other systems it knows no process.
pub struct ProcProbe;

impl ProcessProbe for ProcProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        if cfg!(target_os = "linux") {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().as_deref().and_then(start_time_from_stat)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_start_time_even_with_odd_command_names() {
        let stat = "4242 (my app) (x)) S 1 4242 4242 0 -1 4194560 1000 0 0 0 12 3 0 0 20 0 4 0 987654 123456789 2000";
        assert_eq!(start_time_from_stat(stat), Some(987654));
        assert_eq!(start_time_from_stat("garbage"), None);
        assert_eq!(start_time_from_stat("1 (x) S 1 2"), None);
    }

    #[test]
    fn file_name_is_the_executable_without_a_deleted_suffix() {
        assert_eq!(file_name("/usr/lib/firefox/firefox"), "firefox");
        assert_eq!(file_name("/usr/bin/firefox (deleted)"), "firefox");
        assert_eq!(file_name("firefox (deleted)"), "firefox");
        assert_eq!(file_name(r"C:\Program Files\app\App.exe"), "App.exe");
    }
}
