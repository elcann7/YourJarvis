use std::mem::size_of;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

/// Known kernel/system anti-cheat process and driver names monitored by the auto-sleep guard.
pub const KNOWN_ANTICHEAT_PROCESSES: &[&str] = &[
    "vgc.exe",
    "vgtray.exe",
    "EasyAntiCheat.exe",
    "EasyAntiCheat_EOS.exe",
    "BEService.exe",
    "BEDaisy.sys",
    "faceitclient.exe",
    "FACEITService.exe",
    "vgk.sys",
    "PnkBstrA.exe",
];

struct SnapshotHandle(HANDLE);

impl Drop for SnapshotHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Checks whether a process name (or full executable path) matches any known anti-cheat binary,
/// performing an ASCII case-insensitive basename match.
pub fn match_anticheat_process(process_name: &str) -> Option<&'static str> {
    let trimmed = process_name.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    if trimmed.is_empty() {
        return None;
    }
    let basename = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    KNOWN_ANTICHEAT_PROCESSES
        .iter()
        .copied()
        .find(|known| basename.eq_ignore_ascii_case(known))
}

/// Scans currently running Windows processes via `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)`
/// and returns the canonical name of the first active known anti-cheat process, if any.
pub fn detect_active_anticheat() -> Option<String> {
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(h) if !h.is_invalid() => SnapshotHandle(h),
        _ => return None,
    };

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    if unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_err() {
        return None;
    }

    loop {
        let nul_pos = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);

        if let Some(matched) = match_anticheat_process(&exe_name) {
            tracing::info!(anticheat = matched, "Active anti-cheat detected");
            return Some(matched.to_string());
        }

        if unsafe { Process32NextW(snapshot.0, &mut entry) }.is_err() {
            break;
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_all_known_anticheat_names_case_insensitively() {
        for &name in KNOWN_ANTICHEAT_PROCESSES {
            assert_eq!(match_anticheat_process(name), Some(name));
            assert_eq!(
                match_anticheat_process(&name.to_ascii_lowercase()),
                Some(name)
            );
            assert_eq!(
                match_anticheat_process(&name.to_ascii_uppercase()),
                Some(name)
            );
        }

        // Full path extraction and whitespace/NUL trimming
        assert_eq!(
            match_anticheat_process(r"C:\Program Files\Riot Vanguard\vgc.exe"),
            Some("vgc.exe")
        );
        assert_eq!(
            match_anticheat_process("  EasyAntiCheat_EOS.exe\0"),
            Some("EasyAntiCheat_EOS.exe")
        );
    }

    #[test]
    fn ignores_benign_processes_and_partial_lookalikes() {
        assert_eq!(match_anticheat_process(""), None);
        assert_eq!(match_anticheat_process("chrome.exe"), None);
        assert_eq!(match_anticheat_process("Code.exe"), None);
        assert_eq!(match_anticheat_process("myvgc.exe"), None);
        assert_eq!(match_anticheat_process("vgc.exe.bak"), None);
        assert_eq!(match_anticheat_process("EasyAntiCheat_helper.exe"), None);
    }

    #[test]
    fn live_snapshot_scan_does_not_panic() {
        // Whether an anti-cheat is running or not on the test machine, the scan must succeed cleanly.
        let _ = detect_active_anticheat();
    }
}
