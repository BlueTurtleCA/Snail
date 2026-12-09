//! Turn-end notifications: the emitter behind `[ui] notify_on_turn`.
//!
//! `bell` and `osc` write control bytes to stdout between frames — they are
//! invisible to the rendered UI, and a terminal that doesn't understand the
//! sequence simply ignores it. `toast` spawns the platform's notification
//! helper as an isolated subprocess (null stdio, so it never touches the TUI)
//! for delivery that doesn't depend on terminal support.
//!
//! The helper handles are kept in [`TurnNotifier::reap`] so finished ones are
//! collected each event-loop iteration (no zombies on Unix, no leaked handles
//! on Windows).

use std::io::{self, Write};
use std::process::{Child, Command, Stdio};

use crate::config::NotifyMode;

/// Notification title shown by the `osc` and `toast` modes.
const TITLE: &str = "Snail";
/// Notification body shown by the `osc` and `toast` modes.
const BODY: &str = "Turn complete";

/// Emits a notification when a turn ends, per the configured [`NotifyMode`].
pub struct TurnNotifier {
    mode: NotifyMode,
    /// Spawned `toast` helpers that have not been reaped yet.
    pending: Vec<Child>,
}

impl TurnNotifier {
    pub fn new(mode: NotifyMode) -> Self {
        Self {
            mode,
            pending: Vec::new(),
        }
    }

    /// Notify that a turn completed normally. No-op for [`NotifyMode::Off`].
    pub fn notify_turn_done(&mut self) {
        match self.mode {
            NotifyMode::Off => {}
            NotifyMode::Bell => write_stdout(b"\x07"),
            NotifyMode::Osc => {
                // OSC 777 (structured title + body) and OSC 9 (ConEmu-style),
                // both BEL-terminated. Terminals that don't know them ignore
                // the bytes.
                let mut bytes =
                    format!("\x1b]777;notify;{};{}\x07", sanitize(TITLE), sanitize(BODY))
                        .into_bytes();
                bytes.extend_from_slice(format!("\x1b]9;{}\x07", sanitize(BODY)).as_bytes());
                write_stdout(&bytes);
            }
            NotifyMode::Toast => self.spawn_toast(),
        }
    }

    /// Collect finished `toast` helper processes. Call once per event-loop
    /// iteration so the pending list doesn't grow without bound.
    pub fn reap(&mut self) {
        self.pending
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }

    /// Spawns the platform notification helper, isolated from the terminal.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn spawn_toast(&mut self) {
        let mut cmd = toast_command();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Best-effort: a missing helper (e.g. no notify-send) just means no
        // notification, never a failure.
        if let Ok(child) = cmd.spawn() {
            self.pending.push(child);
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    fn spawn_toast(&mut self) {
        // No notification helper for this platform.
    }
}

/// Writes raw bytes to stdout and flushes. Best-effort: a closed or broken
/// stdout is not an error worth surfacing from the event loop.
fn write_stdout(bytes: &[u8]) {
    let mut stdout = io::stdout();
    let _ = stdout.write_all(bytes).and_then(|()| stdout.flush());
}

/// Strips characters that could break out of an OSC payload (control bytes and
/// the `;` delimiter). The payloads are fixed constants today; this keeps them
/// safe if they ever become dynamic.
fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && *c != ';')
        .collect()
}

#[cfg(target_os = "macos")]
fn toast_command() -> Command {
    let mut cmd = Command::new("osascript");
    cmd.arg("-e").arg(format!(
        "display notification \"{BODY}\" with title \"{TITLE}\""
    ));
    cmd
}

#[cfg(target_os = "linux")]
fn toast_command() -> Command {
    let mut cmd = Command::new("notify-send");
    cmd.args([TITLE, BODY]);
    cmd
}

#[cfg(target_os = "windows")]
fn toast_command() -> Command {
    use std::os::windows::process::CommandExt;
    /// `CREATE_NO_WINDOW`: don't flash a console window for the helper.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // WinRT toast via Windows PowerShell (present on every supported Windows).
    // The explicit AppUserModelID is what lets an unpackaged desktop process
    // show a toast at all; the try/catch keeps every failure silent.
    let script = format!(
        r#"
try {{
  $null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
  $null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]
  Add-Type -Namespace Win32 -Name Shell32 -MemberDefinition '[DllImport("shell32.dll")] public static extern int Shell_SetCurrentProcessExplicitAppUserModelID([MarshalAs(UnmanagedType.LPWStr)] string appID);'
  $null = [Win32.Shell32]::Shell_SetCurrentProcessExplicitAppUserModelID('Snail.TurnNotify')
  $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
  $xml.LoadXml('<toast><visual><binding template="ToastText02"><text id="1">{title}</text><text id="2">{body}</text></binding></visual></toast>')
  $toast = New-Object Windows.UI.Notifications.ToastNotification, $xml
  $null = [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Snail.TurnNotify').Show($toast)
}} catch {{}}
"#,
        title = TITLE,
        body = BODY,
    );
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-Command",
        script.as_str(),
    ]);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn sanitize_passes_through_plain_text() {
        assert_eq!(sanitize("Snail"), "Snail");
        assert_eq!(sanitize("Turn complete"), "Turn complete");
    }

    #[test]
    fn sanitize_strips_control_bytes_and_osc_delimiters() {
        assert_eq!(sanitize("a\u{7}b\u{1b}c;d"), "abcd");
    }

    #[test]
    fn off_mode_never_spawns_a_helper() {
        let mut notifier = TurnNotifier::new(NotifyMode::Off);
        notifier.notify_turn_done();
        assert!(notifier.pending.is_empty());
    }

    #[test]
    fn reap_keeps_an_empty_pending_list_empty() {
        let mut notifier = TurnNotifier::new(NotifyMode::Toast);
        notifier.reap();
        assert!(notifier.pending.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn toast_command_runs_osascript_with_a_display_notification() {
        let cmd = toast_command();
        assert_eq!(cmd.get_program(), "osascript");
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], OsStr::new("-e"));
        let script = args[1].to_str().expect("utf-8 script");
        assert!(script.contains("display notification"));
        assert!(script.contains(TITLE));
        assert!(script.contains(BODY));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn toast_command_runs_notify_send_with_title_and_body() {
        let cmd = toast_command();
        assert_eq!(cmd.get_program(), "notify-send");
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args, [OsStr::new(TITLE), OsStr::new(BODY)]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn toast_command_runs_a_hidden_powershell_toast_script() {
        let cmd = toast_command();
        assert_eq!(cmd.get_program(), "powershell");
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert!(args.contains(&OsStr::new("-NoProfile")));
        let script = args
            .last()
            .expect("script argument")
            .to_str()
            .expect("utf-8 script");
        assert!(script.contains("<toast>"));
        assert!(script.contains(TITLE));
        assert!(script.contains(BODY));
    }
}
