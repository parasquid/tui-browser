use blitz_traits::net::Url;
use crossterm::cursor::Show;
use crossterm::event::DisableMouseCapture;
use crossterm::execute;
use crossterm::terminal::{LeaveAlternateScreen, disable_raw_mode};
use std::backtrace::Backtrace;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::{self, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_MESSAGE_CHARS: usize = 512;
const MAX_BACKTRACE_CHARS: usize = 8192;

static CRASH_CONTEXT_URL: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

pub fn default_crash_log_path() -> PathBuf {
    if let Some(override_path) = env::var_os("BLITZ_TUI_CRASH_LOG").filter(|v| !v.is_empty()) {
        return PathBuf::from(override_path);
    }
    if let Some(state_home) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(state_home)
            .join("blitz-tui-browser")
            .join("crash.log");
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("blitz-tui-browser")
            .join("crash.log");
    }
    env::temp_dir().join("blitz-tui-browser-crash.log")
}

/// Strips credentials, query parameters, and fragments from a URL so crash logs keep
/// actionable host/path context without recording tokens or sensitive query payloads.
pub fn redact_url_for_log(raw: &str) -> String {
    if let Ok(mut parsed) = Url::parse(raw) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.into();
    }
    let trimmed = raw
        .split_once('?')
        .map_or(raw, |(head, _)| head)
        .split_once('#')
        .map_or_else(
            || raw.split_once('?').map_or(raw, |(head, _)| head),
            |(head, _)| head,
        );
    if let Some((scheme, rest)) = trimmed.split_once("://")
        && let Some((_, host_and_path)) = rest.split_once('@')
    {
        return format!("{scheme}://{host_and_path}");
    }
    trimmed.to_owned()
}

/// Redacts embedded URLs (stripping credentials/query strings) and bounds text length.
pub fn redact_and_bound_text(input: &str, max_chars: usize) -> String {
    let mut sanitized = String::with_capacity(input.len().min(max_chars));
    let mut first = true;
    for token in input.split_whitespace() {
        if !first {
            sanitized.push(' ');
        }
        first = false;
        let is_url = token.starts_with("http://")
            || token.starts_with("https://")
            || token.starts_with("ws://")
            || token.starts_with("wss://")
            || token.starts_with("file://");
        if is_url {
            sanitized.push_str(&redact_url_for_log(token));
        } else {
            sanitized.push_str(token);
        }
        if sanitized.chars().count() >= max_chars {
            break;
        }
    }
    truncate_chars(&sanitized, max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

pub fn set_crash_context_url(url: &str) {
    let redacted = redact_url_for_log(url);
    if let Ok(mut guard) = CRASH_CONTEXT_URL.lock() {
        *guard = Some(redacted);
    }
}

fn current_crash_context_url() -> Option<String> {
    CRASH_CONTEXT_URL.lock().ok().and_then(|guard| guard.clone())
}

pub fn format_crash_report(
    location: Option<&str>,
    message: &str,
    context_url: Option<&str>,
    backtrace: &str,
) -> String {
    let epoch_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let location_str = location.unwrap_or("unknown");
    let safe_url = context_url
        .map(redact_url_for_log)
        .unwrap_or_else(|| "none".to_owned());
    let safe_message = redact_and_bound_text(message, MAX_MESSAGE_CHARS);
    let safe_backtrace = truncate_chars(backtrace, MAX_BACKTRACE_CHARS);
    format!(
        "=== blitz-tui-browser crash (unix={epoch_secs}, version={}) ===\n\
         location: {location_str}\n\
         page: {safe_url}\n\
         message: {safe_message}\n\
         backtrace:\n{safe_backtrace}\n\n",
        env!("CARGO_PKG_VERSION"),
    )
}

pub fn write_crash_report(path: &Path, report: &str) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(report.as_bytes())?;
    file.flush()
}

pub fn restore_terminal_on_crash() {
    let mut stdout = io::stdout();
    let _ = execute!(stdout, Show);
    let _ = execute!(stdout, DisableMouseCapture);
    let _ = execute!(stdout, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

fn panic_payload_message(info: &PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Installs a global panic hook that restores terminal state, appends a redacted crash report
/// to `log_path`, and prints a concise summary with the log path to stderr.
pub fn install_panic_hook(log_path: PathBuf) {
    panic::set_hook(Box::new(move |info| {
        restore_terminal_on_crash();
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
        let message = panic_payload_message(info);
        let context_url = current_crash_context_url();
        let backtrace = Backtrace::force_capture().to_string();
        let report = format_crash_report(
            location.as_deref(),
            &message,
            context_url.as_deref(),
            &backtrace,
        );
        let write_result = write_crash_report(&log_path, &report);
        let mut stderr = io::stderr();
        let safe_msg = redact_and_bound_text(&message, MAX_MESSAGE_CHARS);
        let _ = writeln!(
            stderr,
            "blitz-tui-browser crashed at {}: {safe_msg}",
            location.as_deref().unwrap_or("unknown")
        );
        match write_result {
            Ok(()) => {
                let _ = writeln!(stderr, "Crash report written to: {}", log_path.display());
            }
            Err(err) => {
                let _ = writeln!(
                    stderr,
                    "Failed to write crash log ({}): {err}",
                    log_path.display()
                );
            }
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_url_strips_credentials_query_and_fragment() {
        assert_eq!(
            redact_url_for_log(
                "https://alice:s3cr3t@en.wikipedia.org/wiki/Philippines?token=xyz#History"
            ),
            "https://en.wikipedia.org/wiki/Philippines"
        );
        assert_eq!(
            redact_url_for_log("file:///tmp/demo/page.html?secret=1#top"),
            "file:///tmp/demo/page.html"
        );
        assert_eq!(redact_url_for_log("not-a-url?a=1"), "not-a-url");
    }

    #[test]
    fn format_and_write_crash_report_persists_redacted_bounded_entry() {
        let dir =
            std::env::temp_dir().join(format!("blitz-tui-crash-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log_path = dir.join("nested").join("crash.log");

        let huge_msg = format!(
            "failed fetching https://user:pw@example.com/api?key=secret123 {}",
            "x".repeat(1200)
        );
        let report = format_crash_report(
            Some("src/runtime/mod.rs:41:9"),
            &huge_msg,
            Some("https://bob:pass@en.wikipedia.org/wiki/Philippines?edit=1"),
            "0: demo_frame",
        );
        write_crash_report(&log_path, &report).unwrap();

        let saved = std::fs::read_to_string(&log_path).unwrap();
        assert!(saved.contains("src/runtime/mod.rs:41:9"));
        assert!(saved.contains("https://en.wikipedia.org/wiki/Philippines"));
        assert!(!saved.contains("s3cr3t"));
        assert!(!saved.contains("secret123"));
        assert!(!saved.contains("bob:pass"));
        assert!(!saved.contains("user:pw"));
        assert!(saved.contains("0: demo_frame"));
        assert!(saved.len() < 2000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_crash_log_path_returns_filename_crash_log() {
        let path = default_crash_log_path();
        assert!(
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.contains("crash") && name.ends_with(".log")),
            "unexpected crash log path: {path:?}"
        );
    }
}
