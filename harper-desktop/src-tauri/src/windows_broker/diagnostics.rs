//! A small local log of what the Windows integration managed to do in each app.
//!
//! It records app names, counts and outcomes, never the text being checked. It exists so that "it
//! does nothing in this app" can be traced to a cause without a debugger.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use super::get_window_path;
use crate::config::Config;

const MAX_LOG_BYTES: u64 = 512 * 1024;

/// The last message per app and kind, so an unchanged state is only written once.
static LAST_MESSAGES: LazyLock<Mutex<HashMap<(String, &'static str), String>>> =
    LazyLock::new(Mutex::default);

/// Records `message` for the app that owns `window`, if it differs from the previous one.
pub fn note(window: isize, kind: &'static str, message: &str) {
    let app = get_window_path(window)
        .ok()
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "unknown app".to_owned());

    let Ok(mut last) = LAST_MESSAGES.lock() else {
        return;
    };
    // Every attempt to apply a suggestion is worth a line. Repeated readings are not.
    let previous = last.insert((app.clone(), kind), message.to_owned());
    if kind != "apply" && previous.as_deref() == Some(message) {
        return;
    }

    write_line(&format!("{app} | {kind} | {message}"));
}

pub fn note_event(kind: &'static str, message: &str) {
    write_line(&format!("overlay | {kind} | {message}"));
}

pub fn record_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if let Some(place) = panic.location() {
            note_event("panic", &format!("{}:{}", place.file(), place.line()));
        }
        previous(panic);
    }));
}

fn write_line(line: &str) {
    let Some(folder) = Config::folder_path() else {
        return;
    };
    let path = folder.join("diagnostics.log");

    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() > MAX_LOG_BYTES) {
        let _ = fs::remove_file(&path);
    }

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let clock = format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    );

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{clock} | {line}");
    }
}
