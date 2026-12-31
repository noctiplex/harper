//! Applies a suggestion by selecting the flagged words and typing over them.
//!
//! Windows' accessibility text pattern is read-only, and replacing a field's whole value is
//! unsupported or destructive in many editors. Typing works wherever a person could type, and the
//! edit lands in the app's own undo history, so Ctrl+Z reverts it.
//!
//! Keystrokes go to whichever window has focus. Nothing is typed until the source window is in
//! front and the app itself reports that exactly the flagged words are selected.
//!
//! The approach follows the `harper-win` fork
//! (<https://github.com/1-underestimate/harper-win>, Apache-2.0).

use std::ffi::c_void;
use std::thread::sleep;
use std::time::{Duration, Instant};

use harper_core::{Span, linting::Suggestion};
use uiautomation::UIElement;
use uiautomation::patterns::UITextPattern;
use uiautomation::types::SupportedTextSelection;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, SendInput, VIRTUAL_KEY, VK_BACK,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow};

use super::text_range::SpanLocator;

const FOCUS_TIMEOUT: Duration = Duration::from_millis(600);
const SELECTION_TIMEOUT: Duration = Duration::from_millis(400);
const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// What to do once the flagged words are selected.
#[derive(Debug, PartialEq, Eq)]
enum Edit {
    Type(String),
    Delete,
}

/// Selects `span` in `element` and types `suggestion` over it.
///
/// An error means that nothing was typed, so the caller may safely try another method.
pub fn type_suggestion(
    window: isize,
    element: &UIElement,
    text: &str,
    span: Span<char>,
    suggestion: &Suggestion,
) -> Result<(), &'static str> {
    let pattern: UITextPattern = element
        .get_pattern()
        .map_err(|_| "the element has no text pattern")?;
    if !matches!(
        pattern.get_supported_text_selection(),
        Ok(SupportedTextSelection::Single | SupportedTextSelection::Multiple)
    ) {
        return Err("the element does not support selecting text");
    }

    let mut locator = SpanLocator::new(&pattern, text);
    let flagged = locator.span_text(span).ok_or("the span is empty")?;
    let edit = edit_for(&flagged, suggestion).ok_or("the suggestion cannot be typed")?;
    let range = locator
        .locate(span)
        .ok_or("the flagged text could not be located")?;

    // Clicking the popup put Harper's overlay in front.
    let target = HWND(window as *mut c_void);
    if !is_foreground(target) {
        let _ = unsafe { SetForegroundWindow(target) };
    }
    if !element.has_keyboard_focus().unwrap_or(false) {
        let _ = element.set_focus();
    }
    if !wait_until(FOCUS_TIMEOUT, || is_foreground(target)) {
        return Err("the source window could not be brought to the front");
    }

    range
        .select()
        .map_err(|_| "the flagged text could not be selected")?;
    if !wait_until(SELECTION_TIMEOUT, || selection_reads_as(&pattern, &flagged)) {
        return Err("the app did not confirm the selection");
    }
    if !is_foreground(target) {
        return Err("the source window lost focus");
    }

    send(&inputs_for(&edit));
    Ok(())
}

/// Plans the edit for an exact selection of `flagged`.
///
/// Insertions retype the flagged words along with the new text. That way every edit starts from a
/// selection that can be verified. Control characters are refused, since a typed line break would
/// send a message in chat apps.
fn edit_for(flagged: &str, suggestion: &Suggestion) -> Option<Edit> {
    let replacement: String = match suggestion {
        Suggestion::ReplaceWith(chars) => chars.iter().collect(),
        Suggestion::InsertAfter(chars) => flagged.chars().chain(chars.iter().copied()).collect(),
        Suggestion::Remove => String::new(),
    };

    if replacement.chars().any(char::is_control) {
        return None;
    }

    Some(if replacement.is_empty() {
        Edit::Delete
    } else {
        Edit::Type(replacement)
    })
}

fn selection_reads_as(pattern: &UITextPattern, expected: &str) -> bool {
    pattern
        .get_selection()
        .is_ok_and(|ranges| match ranges.as_slice() {
            [range] => range.get_text(-1).is_ok_and(|text| text == expected),
            _ => false,
        })
}

fn is_foreground(window: HWND) -> bool {
    unsafe { GetForegroundWindow() == window }
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(POLL_INTERVAL);
    }
}

fn inputs_for(edit: &Edit) -> Vec<INPUT> {
    match edit {
        Edit::Delete => vec![
            key_input(VK_BACK, 0, KEYBD_EVENT_FLAGS(0)),
            key_input(VK_BACK, 0, KEYEVENTF_KEYUP),
        ],
        Edit::Type(text) => text
            .encode_utf16()
            .flat_map(|unit| {
                [
                    key_input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE),
                    key_input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                ]
            })
            .collect(),
    }
}

fn key_input(key: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send(inputs: &[INPUT]) {
    // One batch, so the person's own keystrokes cannot land in the middle.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        eprintln!(
            "Windows accepted {sent} of {} key events for a suggestion",
            inputs.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    #[test]
    fn edits_cover_every_kind_of_suggestion() {
        assert_eq!(
            edit_for("an", &Suggestion::ReplaceWith(chars("a"))),
            Some(Edit::Type("a".into()))
        );
        assert_eq!(
            edit_for("however", &Suggestion::InsertAfter(chars(","))),
            Some(Edit::Type("however,".into()))
        );
        assert_eq!(edit_for("the", &Suggestion::Remove), Some(Edit::Delete));
        assert_eq!(
            edit_for("the", &Suggestion::ReplaceWith(Vec::new())),
            Some(Edit::Delete)
        );
    }

    #[test]
    fn line_breaks_are_never_typed() {
        assert_eq!(edit_for("a", &Suggestion::ReplaceWith(chars("a\nb"))), None);
        assert_eq!(edit_for("a\nb", &Suggestion::InsertAfter(chars("c"))), None);
    }

    #[test]
    fn typing_sends_a_press_and_release_per_utf16_unit() {
        assert_eq!(inputs_for(&Edit::Delete).len(), 2);
        assert_eq!(inputs_for(&Edit::Type("cat".into())).len(), 6);
        assert_eq!(inputs_for(&Edit::Type("😸".into())).len(), 4);
    }
}
