use std::process::Stdio;
use std::time::Duration;

const SHELL_TIMEOUT_SECS: u64 = 12;

/// Prepended to every hidden PowerShell call so Azerbaijani/Turkish Unicode (`ə, ı, ş, ö, ü, ğ`, `°C`)
/// is ALWAYS written and read cleanly as UTF-8 instead of Windows-1254/ANSI `?` corruption!
const PS_UTF8_PREAMBLE: &str = "\
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
$OutputEncoding = [System.Text.Encoding]::UTF8; \
$PSDefaultParameterValues['Set-Content:Encoding'] = 'utf8'; \
$PSDefaultParameterValues['Add-Content:Encoding'] = 'utf8'; \
$PSDefaultParameterValues['Out-File:Encoding'] = 'utf8'; ";

/// Detects bare blocking GUI app launches (like `notepad.exe` or `opera.exe` without `Start-Process`)
/// that would otherwise freeze the 12-second hidden shell until timeout.
pub fn detect_blocking_gui_launch(command: &str) -> Option<&'static str> {
    let trimmed = command.trim().trim_matches('"').trim_matches('\'');
    let first = trimmed.split_whitespace().next()?.to_ascii_lowercase();
    let base = first.rsplit(['\\', '/']).next().unwrap_or(&first);
    match base {
        "notepad" | "notepad.exe" => Some("Notepad"),
        "mspaint" | "mspaint.exe" => Some("Paint"),
        "calc" | "calc.exe" => Some("Calculator"),
        "opera" | "opera.exe" => Some("Opera"),
        "chrome" | "chrome.exe" => Some("Chrome"),
        "msedge" | "msedge.exe" => Some("Edge"),
        "code" | "code.exe" => Some("VS Code"),
        "explorer" | "explorer.exe" if trimmed.split_whitespace().count() == 1 => Some("Explorer"),
        _ => None,
    }
}

/// Wraps a user/model PowerShell command with the UTF-8 encoding preamble.
pub fn wrap_powershell_utf8(command: &str) -> String {
    format!("{PS_UTF8_PREAMBLE}{command}")
}

/// Executes a hidden PowerShell command with UTF-8 encoding, blocking-GUI guard, bounded 12-second
/// timeout, AND guaranteed OS process-tree termination (`taskkill /PID <pid> /T /F`) on timeout
/// so timed-out Python/child scripts NEVER stay alive as background zombies!
pub async fn run_hidden_powershell(command: &str) -> String {
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let clean = command.trim();
    if clean.is_empty() {
        return "error: empty PowerShell command".into();
    }
    if let Some(gui_app) = detect_blocking_gui_launch(clean) {
        return format!(
            "error: `{clean}` launches a GUI app and would block the shell. Call `open_app(\"{gui_app}\")` instead!"
        );
    }

    let wrapped = wrap_powershell_utf8(clean);
    let mut cmd = tokio::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &wrapped])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return format!("error: failed to launch powershell ({e})"),
    };
    let child_pid = child.id();

    match tokio::time::timeout(Duration::from_secs(SHELL_TIMEOUT_SECS), child.wait_with_output())
        .await
    {
        Ok(Ok(out)) => {
            let code = out.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let mut body = String::new();
            if !stdout.is_empty() {
                body.push_str(&truncate_chars(&stdout, 1400));
            }
            if !stderr.is_empty() {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str("stderr: ");
                body.push_str(&truncate_chars(&stderr, 400));
            }
            if body.is_empty() {
                format!("ok: exit={code} (no output)")
            } else {
                format!("ok: exit={code}\n{body}")
            }
        }
        Ok(Err(e)) => format!("error: powershell wait failed ({e})"),
        Err(_) => {
            // Kill the ENTIRE process tree (powershell + any child python.exe / sub-scripts!)
            // so nothing lingers as a zombie typing into other windows!
            if let Some(pid) = child_pid {
                kill_process_tree(pid).await;
            }
            format!(
                "error: command timed out after {SHELL_TIMEOUT_SECS}s and its entire process tree was terminated cleanly (use `delegate_deep_task` for long-running scripts)."
            )
        }
    }
}

async fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut killer = tokio::process::Command::new("taskkill.exe");
        killer
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = tokio::time::timeout(Duration::from_secs(3), killer.status()).await;
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_blocking_gui_launches_but_allows_start_process_and_normal_cmds() {
        assert_eq!(detect_blocking_gui_launch("notepad.exe"), Some("Notepad"));
        assert_eq!(detect_blocking_gui_launch("notepad"), Some("Notepad"));
        assert_eq!(detect_blocking_gui_launch("mspaint.exe"), Some("Paint"));
        assert_eq!(
            detect_blocking_gui_launch("Start-Process \"C:\\Users\\elcan\\OneDrive\\Desktop\\sabah_plan.txt\""),
            None
        );
        assert_eq!(
            detect_blocking_gui_launch("Get-ChildItem \"$env:USERPROFILE\\Downloads\""),
            None
        );
    }

    #[test]
    fn wraps_powershell_with_utf8_encoding_defaults() {
        let wrapped = wrap_powershell_utf8("Set-Content -Path a.txt -Value 'Bakıda +11°C'");
        assert!(wrapped.contains("Set-Content:Encoding"));
        assert!(wrapped.contains("UTF8"));
        assert!(wrapped.contains("Bakıda +11°C"));
    }
}
